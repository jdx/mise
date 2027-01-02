use super::*;

/// Return the X.509 Issuer's `O` (organizationName) attribute, if present.
///
/// Used to dispatch verification policy: certs issued by GitHub's internal
/// Fulcio (`O=GitHub, Inc.`) need a separate trust root and a relaxed policy.
/// Parses the cert with x509-cert rather than byte-searching the DER, so we
/// only match the actual issuer organization field — not arbitrary substrings
/// elsewhere in the certificate.
/// Fulcio's Source Repository URI: the repository whose workflow run was
/// signed, even when a reusable workflow from another repository signed it
/// (that one is the certificate's SAN). A DER UTF8String.
pub(crate) const FULCIO_SOURCE_REPOSITORY_URI_OID: &str = "1.3.6.1.4.1.57264.1.12";
/// Fulcio's deprecated GitHub Workflow Repository (`owner/repo`), found on
/// certificates issued before the one above existed. Raw bytes, not DER.
pub(crate) const FULCIO_GITHUB_WORKFLOW_REPOSITORY_OID: &str = "1.3.6.1.4.1.57264.1.5";
/// Fulcio's OIDC issuer: raw UTF-8 on older certificates.
const FULCIO_OIDC_ISSUER_OID: &str = "1.3.6.1.4.1.57264.1.1";
/// Fulcio's OIDC issuer as a DER UTF8String, on newer certificates.
const FULCIO_OIDC_ISSUER_V2_OID: &str = "1.3.6.1.4.1.57264.1.8";
/// Fulcio's Source Repository Ref: the git ref the signed workflow run
/// built, such as `refs/tags/v1.2.3`. A DER UTF8String.
pub(crate) const FULCIO_SOURCE_REPOSITORY_REF_OID: &str = "1.3.6.1.4.1.57264.1.14";
/// Fulcio's deprecated GitHub Workflow Ref, found on certificates issued
/// before the one above existed. Raw bytes, not DER.
pub(crate) const FULCIO_GITHUB_WORKFLOW_REF_OID: &str = "1.3.6.1.4.1.57264.1.6";
/// The identity GitHub signs its own release attestations with.
/// The deployment environment the signing job ran in; absent when it ran in
/// none.
const FULCIO_DEPLOYMENT_ENVIRONMENT_OID: &str = "1.3.6.1.4.1.57264.1.23";
pub(crate) const GITHUB_RELEASE_ATTESTER_IDENTITY: &str = "https://dotcom.releases.github.com";
pub(crate) const IN_TOTO_RELEASE_PREDICATE_PREFIX: &str = "https://in-toto.io/attestation/release/";

/// The repository, as `owner/repo`, that a bundle's signature vouches for.
/// Only meaningful for a bundle that already verified, so its certificate is
/// trusted.
///
/// - GitHub Actions certificates name it in a Fulcio extension.
/// - GitHub's release attestations (made for every immutable release) are
///   signed by GitHub itself, and name it in the signed statement. The
///   statement is only trusted when GitHub's release attester signed it:
///   any workflow can sign a statement that claims to be a release.
pub(crate) fn bundle_source_repository(bundle: &Bundle) -> Option<String> {
    use x509_cert::Certificate;
    use x509_cert::der::Decode;
    let cert = Certificate::from_der(bundle.signing_certificate()?.as_bytes()).ok()?;
    if let Some(repository) = certificate_source_repository(&cert) {
        return Some(repository);
    }
    // The release attester is GitHub's own signer, so its certificate must
    // come from GitHub's CA, not the public Sigstore one.
    if !is_github_internal_certificate(bundle)
        || !certificate_uri_sans(&cert)
            .iter()
            .any(|uri| uri == GITHUB_RELEASE_ATTESTER_IDENTITY)
    {
        return None;
    }
    let sigstore_verify::types::SignatureContent::DsseEnvelope(envelope) = &bundle.content else {
        return None;
    };
    release_statement_repository(envelope.payload.as_bytes())
}

/// The release tag a bundle's signature names: the tag a GitHub Actions run
/// was started for, or the tag of the release GitHub attested. `None` when it
/// names none (a run on a branch, say). Like [`bundle_source_repository`],
/// only meaningful for a bundle that already verified, and only for one that
/// function returns a repository for: any other is rejected for naming none.
pub(crate) fn bundle_source_tag(bundle: &Bundle) -> Option<String> {
    use x509_cert::Certificate;
    use x509_cert::der::Decode;
    let cert = Certificate::from_der(bundle.signing_certificate()?.as_bytes()).ok()?;
    if certificate_source_repository(&cert).is_some() {
        return certificate_source_ref(&cert)?
            .strip_prefix("refs/tags/")
            .map(str::to_string);
    }
    let sigstore_verify::types::SignatureContent::DsseEnvelope(envelope) = &bundle.content else {
        return None;
    };
    let statement: serde_json::Value = serde_json::from_slice(envelope.payload.as_bytes()).ok()?;
    let tag = statement.get("predicate")?.get("tag")?.as_str()?;
    Some(tag.to_string())
}

/// Why a verified bundle does not count for a release tagged one of `tags`
/// (`v1.2.3`, not `refs/tags/v1.2.3`): it names another tag. Every release of
/// a repository is attested under the same repository name, so without this
/// an older release's genuine attestation and artifact would pass as a newer
/// version's. A bundle that names no tag counts, and no `tags` skips the
/// check.
pub(crate) fn bundle_tag_mismatch(bundle: &Bundle, tags: &[String]) -> Option<String> {
    if tags.is_empty() {
        return None;
    }
    let named = bundle_source_tag(bundle).filter(|named| !tags.contains(named))?;
    Some(format!(
        "attestation was made for tag {}, not {}",
        shown_tag(&named),
        tags.join(" or ")
    ))
}

/// A tag read from an attestation, for a message: the payload is not yet
/// trusted when the tag is checked, so line breaks and control characters
/// are escaped and a long tag is cut short.
fn shown_tag(tag: &str) -> String {
    const MAX_CHARS: usize = 128;
    let shown: String = tag
        .chars()
        .take(MAX_CHARS)
        .flat_map(char::escape_default)
        .collect();
    if tag.chars().count() > MAX_CHARS {
        format!("{shown}...")
    } else {
        shown
    }
}

/// The deployment environment of the CI job that signed a keyless bundle, such
/// as the GitHub `environment:` of a release job, or `None` when the job ran in
/// no environment.
///
/// This only reads the certificate. It means something for a bundle whose
/// signature and certificate have already been verified.
pub fn bundle_deployment_environment(bundle_json: &str) -> Result<Option<String>> {
    let bundle = Bundle::from_json(bundle_json)
        .map_err(|e| AttestationError::Sigstore(format!("failed to parse bundle: {e}")))?;
    let cert = bundle
        .signing_certificate()
        .ok_or_else(|| AttestationError::Verification("bundle has no certificate".into()))?;
    certificate_deployment_environment(cert.as_bytes())
}

fn certificate_deployment_environment(cert_der: &[u8]) -> Result<Option<String>> {
    use x509_cert::der::{self, Decode, asn1::Utf8StringRef};

    let invalid = |e: der::Error| {
        AttestationError::Verification(format!("unreadable deployment environment: {e}"))
    };
    let cert = x509_cert::Certificate::from_der(cert_der).map_err(invalid)?;
    certificate_extension(&cert, FULCIO_DEPLOYMENT_ENVIRONMENT_OID)
        .map(|value| Utf8StringRef::from_der(value).map(|value| value.as_str().to_string()))
        .transpose()
        .map_err(invalid)
}

fn certificate_extension<'c>(cert: &'c x509_cert::Certificate, oid: &str) -> Option<&'c [u8]> {
    cert.tbs_certificate()
        .extensions()?
        .iter()
        .find(|ext| ext.extn_id.to_string() == oid)
        .map(|ext| ext.extn_value.as_bytes())
}

pub(crate) fn certificate_source_repository(cert: &x509_cert::Certificate) -> Option<String> {
    use x509_cert::der::Decode;
    use x509_cert::der::asn1::Utf8StringRef;
    if let Some(value) = certificate_extension(cert, FULCIO_SOURCE_REPOSITORY_URI_OID) {
        let uri = Utf8StringRef::from_der(value).ok()?;
        return github_repository_from_uri(uri.as_str());
    }
    let value = certificate_extension(cert, FULCIO_GITHUB_WORKFLOW_REPOSITORY_OID)?;
    let repository = std::str::from_utf8(value).ok()?;
    valid_github_repository(repository).then(|| repository.to_string())
}

/// Fulcio's OIDC issuer for a GitHub Actions workflow run.
const GITHUB_ACTIONS_ISSUER: &str = "https://token.actions.githubusercontent.com";
/// Fulcio's OIDC issuer for a gitlab.com CI job.
const GITLAB_ISSUER: &str = "https://gitlab.com";

/// The repository a bundle's certificate vouches for, qualified by its forge:
/// `github.com/owner/repo` or `gitlab.com/group/project`. Only meaningful for a
/// bundle that already verified.
///
/// The certificate's OIDC issuer decides the forge and the Source Repository
/// URI must be on that forge's host, so a job on one forge cannot claim a
/// repository on the other. Any other issuer names no repository.
pub(crate) fn bundle_forge_source_repository(bundle: &Bundle) -> Option<String> {
    use x509_cert::Certificate;
    use x509_cert::der::Decode;
    use x509_cert::der::asn1::Utf8StringRef;
    let cert = Certificate::from_der(bundle.signing_certificate()?.as_bytes()).ok()?;
    let issuer = crate::cosign_identity::fulcio_string(
        &cert,
        FULCIO_OIDC_ISSUER_OID,
        Some(FULCIO_OIDC_ISSUER_V2_OID),
    )?;
    match issuer.as_str() {
        GITHUB_ACTIONS_ISSUER => certificate_source_repository(&cert)
            .map(|repository| format!("github.com/{repository}")),
        GITLAB_ISSUER => {
            let value = certificate_extension(&cert, FULCIO_SOURCE_REPOSITORY_URI_OID)?;
            let uri = Utf8StringRef::from_der(value).ok()?;
            gitlab_project_from_uri(uri.as_str()).map(|project| format!("gitlab.com/{project}"))
        }
        _ => None,
    }
}

/// `group/project` (with any subgroups) from a `https://gitlab.com/...` URI.
pub(crate) fn gitlab_project_from_uri(uri: &str) -> Option<String> {
    let project = uri.strip_prefix("https://gitlab.com/")?;
    valid_gitlab_project(project).then(|| project.to_string())
}

fn valid_gitlab_project(project: &str) -> bool {
    let mut segments = 0;
    for segment in project.split('/') {
        let valid = !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !valid {
            return false;
        }
        segments += 1;
    }
    segments >= 2
}

/// The git ref, such as `refs/tags/v1.2.3`, that a certificate's workflow
/// run built.
pub(crate) fn certificate_source_ref(cert: &x509_cert::Certificate) -> Option<String> {
    use x509_cert::der::Decode;
    use x509_cert::der::asn1::Utf8StringRef;
    if let Some(value) = certificate_extension(cert, FULCIO_SOURCE_REPOSITORY_REF_OID) {
        return Some(Utf8StringRef::from_der(value).ok()?.as_str().to_string());
    }
    let value = certificate_extension(cert, FULCIO_GITHUB_WORKFLOW_REF_OID)?;
    std::str::from_utf8(value).ok().map(str::to_string)
}

pub(crate) fn certificate_uri_sans(cert: &x509_cert::Certificate) -> Vec<String> {
    use x509_cert::ext::pkix::SubjectAltName;
    use x509_cert::ext::pkix::name::GeneralName;
    let Ok(Some(san)) = cert.tbs_certificate().get_extension::<SubjectAltName>() else {
        return Vec::new();
    };
    san.1
        .0
        .iter()
        .filter_map(|name| match name {
            GeneralName::UniformResourceIdentifier(uri) => Some(uri.to_string()),
            _ => None,
        })
        .collect()
}

/// Check the signer named by a verified Fulcio certificate. Chain and
/// signature validation must run before this policy check.
pub(crate) fn verify_slsa_signer_certificate(
    cert_der: &[u8],
    expected: SlsaSignerIdentity<'_>,
) -> Result<()> {
    use x509_cert::Certificate;
    use x509_cert::der::Decode;

    let cert = Certificate::from_der(cert_der).map_err(|e| {
        AttestationError::Verification(format!("failed to parse SLSA signer certificate: {e}"))
    })?;
    verify_slsa_signer_identity(&cert, expected)?;

    // A reusable workflow has the same identity and issuer in every
    // repository that calls it; only the source repository extension says
    // whose workflow run was signed. Accept the repository that holds the
    // signing workflow, or the one the caller expects.
    if let Some(workflow_repository) = github_workflow_repository(expected.identity) {
        let source = certificate_source_repository(&cert);
        if !source
            .as_deref()
            .is_some_and(|source| slsa_source_accepted(source, workflow_repository, expected))
        {
            let expected = match expected
                .source_repository
                .and_then(normalize_github_repository)
            {
                Some(expected) if !expected.eq_ignore_ascii_case(workflow_repository) => {
                    format!("{expected} or {workflow_repository}")
                }
                _ => workflow_repository.to_string(),
            };
            return Err(AttestationError::WorkflowMismatch(format!(
                "SLSA provenance was built in {}, expected {expected}",
                source.as_deref().unwrap_or("an unknown repository"),
            )));
        }
    }

    // Each release of a tool built with a reusable workflow carries that
    // workflow's identity, so without this an older release's genuine
    // provenance and artifact would pass as a newer version's.
    if let Some(tag) = expected.source_tag {
        let expected_ref = format!("refs/tags/{tag}");
        let source_ref = certificate_source_ref(&cert);
        if source_ref.as_deref() != Some(expected_ref.as_str()) {
            return Err(AttestationError::WorkflowMismatch(format!(
                "SLSA provenance was built from {}, expected {expected_ref}",
                source_ref.as_deref().unwrap_or("an unknown ref"),
            )));
        }
    }
    Ok(())
}

/// The repository a certificate says its workflow run belonged to, when the
/// certificate names `expected`'s identity and issuer but that repository is
/// not one `expected` accepts. The certificate is not verified here, so this
/// is only a lead (to a renamed or transferred repository, say); provenance
/// must be verified again in full before it is trusted.
pub(crate) fn unaccepted_slsa_source_repository(
    cert_der: &[u8],
    expected: SlsaSignerIdentity<'_>,
) -> Option<String> {
    use x509_cert::Certificate;
    use x509_cert::der::Decode;

    let cert = Certificate::from_der(cert_der).ok()?;
    verify_slsa_signer_identity(&cert, expected).ok()?;
    let workflow_repository = github_workflow_repository(expected.identity)?;
    let source = certificate_source_repository(&cert)?;
    (!slsa_source_accepted(&source, workflow_repository, expected)).then_some(source)
}

fn slsa_source_accepted(
    source: &str,
    workflow_repository: &str,
    expected: SlsaSignerIdentity<'_>,
) -> bool {
    source.eq_ignore_ascii_case(workflow_repository)
        || expected
            .source_repository
            .and_then(normalize_github_repository)
            .is_some_and(|expected| source.eq_ignore_ascii_case(expected))
}

/// The certificate's URI SAN and OIDC issuer must be `expected`'s exactly.
fn verify_slsa_signer_identity(
    cert: &x509_cert::Certificate,
    expected: SlsaSignerIdentity<'_>,
) -> Result<()> {
    if !certificate_uri_sans(cert)
        .iter()
        .any(|identity| identity == expected.identity)
    {
        return Err(AttestationError::WorkflowMismatch(format!(
            "SLSA signer identity does not match {:?}",
            expected.identity
        )));
    }

    // Fulcio's OIDC issuer extension is a raw UTF-8 URL in older and current
    // GitHub Actions certificates.
    const FULCIO_OIDC_ISSUER_OID: &str = "1.3.6.1.4.1.57264.1.1";
    let issuer = cert
        .tbs_certificate()
        .extensions()
        .and_then(|extensions| {
            extensions
                .iter()
                .find(|ext| ext.extn_id.to_string() == FULCIO_OIDC_ISSUER_OID)
        })
        .and_then(|ext| std::str::from_utf8(ext.extn_value.as_bytes()).ok());
    if issuer != Some(expected.issuer) {
        return Err(AttestationError::WorkflowMismatch(format!(
            "SLSA OIDC issuer does not match {:?}",
            expected.issuer
        )));
    }
    Ok(())
}

/// The `owner/repo` that holds the workflow a GitHub Actions signer identity
/// (a certificate's URI SAN) names, or `None` for any other identity.
pub(crate) fn github_workflow_repository(identity: &str) -> Option<&str> {
    let (repository, _) = identity
        .strip_prefix("https://github.com/")?
        .split_once("/.github/workflows/")?;
    valid_github_repository(repository).then_some(repository)
}

/// `owner/repo` from `owner/repo`, `github.com/owner/repo` or
/// `https://github.com/owner/repo`.
pub fn normalize_github_repository(repository: &str) -> Option<&str> {
    let repository = repository.trim_end_matches('/');
    let repository = repository.strip_prefix("https://").unwrap_or(repository);
    let repository = repository.strip_prefix("github.com/").unwrap_or(repository);
    let repository = repository.strip_suffix(".git").unwrap_or(repository);
    valid_github_repository(repository).then_some(repository)
}

pub(crate) fn release_statement_repository(payload: &[u8]) -> Option<String> {
    let statement: serde_json::Value = serde_json::from_slice(payload).ok()?;
    if !statement
        .get("predicateType")?
        .as_str()?
        .starts_with(IN_TOTO_RELEASE_PREDICATE_PREFIX)
    {
        return None;
    }
    let repository = statement.get("predicate")?.get("repository")?.as_str()?;
    valid_github_repository(repository).then(|| repository.to_string())
}

pub(crate) fn github_repository_from_uri(uri: &str) -> Option<String> {
    let repository = uri.strip_prefix("https://github.com/")?;
    valid_github_repository(repository).then(|| repository.to_string())
}

pub(crate) fn valid_github_repository(repository: &str) -> bool {
    let mut parts = repository.split('/');
    let valid_part = |part: Option<&str>| {
        part.is_some_and(|p| {
            !p.is_empty()
                && p != "."
                && p != ".."
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
    };
    valid_part(parts.next()) && valid_part(parts.next()) && parts.next().is_none()
}

pub(crate) fn cert_issuer_organization(cert_der: &[u8]) -> Option<String> {
    use x509_cert::Certificate;
    use x509_cert::der::Decode;
    let cert = Certificate::from_der(cert_der).ok()?;
    for rdn in cert.tbs_certificate().issuer().iter_rdn() {
        for atv in rdn.iter() {
            // 2.5.4.10 = id-at-organizationName
            if atv.oid.to_string() == "2.5.4.10" {
                if let Ok(s) = atv.value.decode_as::<String>() {
                    return Some(s);
                }
                if let Ok(s) = atv
                    .value
                    .decode_as::<x509_cert::der::asn1::PrintableStringRef>()
                {
                    return Some(s.as_str().to_string());
                }
                if let Ok(s) = atv.value.decode_as::<x509_cert::der::asn1::Utf8StringRef>() {
                    return Some(s.as_str().to_string());
                }
            }
        }
    }
    None
}

/// Extract the SubjectPublicKeyInfo bytes (DER) from an X.509 certificate.
pub(crate) fn extract_spki_der(cert_der: &[u8]) -> Result<Vec<u8>> {
    use x509_cert::Certificate;
    use x509_cert::der::{Decode, Encode};
    let cert = Certificate::from_der(cert_der)
        .map_err(|e| AttestationError::Verification(format!("failed to parse certificate: {e}")))?;
    cert.tbs_certificate()
        .subject_public_key_info()
        .to_der()
        .map_err(|e| {
            AttestationError::Verification(format!("failed to encode SubjectPublicKeyInfo: {e}"))
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_a_tag_from_an_attestation_is_escaped_and_cut_short() {
        assert_eq!(super::shown_tag("v1.2.3"), "v1.2.3");
        assert_eq!(super::shown_tag("v1\n\u{1b}[2J"), "v1\\n\\u{1b}[2J");
        let long = super::shown_tag(&"x".repeat(1000));
        assert_eq!(long, format!("{}...", "x".repeat(128)));
    }
}
