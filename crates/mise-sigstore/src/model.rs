use super::*;

#[derive(Debug, Error)]
pub enum AttestationError {
    #[error("API error: {0}")]
    Api(String),
    #[error("Verification failed: {0}")]
    Verification(String),
    #[error("Workflow verification failed: {0}")]
    WorkflowMismatch(String),
    /// Attestations verified, but other repositories (`owner/repo`) made them.
    #[error(
        "Repository verification failed: expected an attestation made by {expected}, found {}",
        .found.join(", ")
    )]
    RepositoryMismatch {
        expected: String,
        found: Vec<String>,
    },
    #[error("SLSA subject mismatch: {0}")]
    SubjectMismatch(String),
    #[error("Unsupported attestation format: {0}")]
    UnsupportedFormat(String),
    #[error("No attestations found")]
    NoAttestations,
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Sigstore error: {0}")]
    Sigstore(String),
    /// A Sigstore or GitHub TUF trust root could not be loaded, so the bundle
    /// could not be checked against it. Usually the TUF repository was
    /// unreachable, but invalid or expired TUF metadata (from a mirror, say)
    /// lands here too. Distinct from a bundle that failed to verify.
    #[error("Trust root error: {0}")]
    TrustRoot(String),
}

/// Render an error with its causes, as `outer: cause: root cause`.
///
/// sigstore-rust keeps the detail of an error (the URL that failed, the
/// HTTP status, the certificate field that did not match) in its source
/// chain, so `to_string()` alone shows only a summary such as "TUF
/// repository load failed". A cause whose text the message already ends
/// with (a `{0}`-style variant) is not repeated.
pub(crate) fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut message = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let cause_message = cause.to_string();
        if !cause_message.is_empty() && !message.ends_with(&cause_message) {
            message.push_str(": ");
            message.push_str(&cause_message);
        }
        source = cause.source();
    }
    message
}

impl From<sigstore_verify::Error> for AttestationError {
    fn from(err: sigstore_verify::Error) -> Self {
        AttestationError::Sigstore(error_chain(&err))
    }
}

impl From<sigstore_verify::types::Error> for AttestationError {
    fn from(err: sigstore_verify::types::Error) -> Self {
        AttestationError::Sigstore(error_chain(&err))
    }
}

impl From<sigstore_verify::trust_root::Error> for AttestationError {
    fn from(err: sigstore_verify::trust_root::Error) -> Self {
        AttestationError::Sigstore(error_chain(&err))
    }
}

impl AttestationError {
    /// Return a safe, bounded summary for diagnostic logs.
    ///
    /// Verification errors can be built from configured mirror responses, so
    /// logging their free-form contents risks leaking credentials or query
    /// tokens. Preserve only a useful category; keep the original error intact
    /// for callers that need to return it.
    pub fn diagnostic_summary(&self) -> &'static str {
        match self {
            Self::Api(_) => "GitHub attestation API request failed",
            Self::Verification(_) | Self::Sigstore(_) => {
                "attestation signature verification failed"
            }
            Self::WorkflowMismatch(_) => "signer workflow mismatch",
            Self::RepositoryMismatch { .. } => "source repository mismatch",
            Self::SubjectMismatch(_) => "artifact subject mismatch",
            Self::UnsupportedFormat(_) => "unsupported attestation format",
            Self::NoAttestations => "no attestations found",
            Self::Io(_) => "artifact I/O failed",
            Self::Http(_) => "network request failed",
            Self::TrustRoot(_) => {
                "could not load the TUF trust root needed to verify the signature"
            }
            Self::Json(_) => "invalid attestation JSON",
        }
    }
}

pub type Result<T> = std::result::Result<T, AttestationError>;

#[derive(Debug, Clone)]
pub struct SlsaArtifact {
    pub name: String,
    pub sha256: String,
}

/// Expected signer of an SLSA provenance statement.
///
/// Both values must match the Fulcio certificate exactly. The identity is the
/// certificate's URI subject alternative name, including its workflow ref.
///
/// When the identity is a GitHub Actions workflow, the certificate's source
/// repository (the repository whose workflow run was signed) must also be the
/// repository that holds that workflow, or `source_repository`. A reusable
/// workflow such as slsa-github-generator signs with the same identity for
/// every repository that calls it, so a tool built with one passes its own
/// repository here.
///
/// That identity names the generator's ref, not the release's, so one
/// genuine provenance would pass for every version of the tool. When
/// `source_tag` is set, the certificate's source ref must be that tag.
#[derive(Debug, Clone, Copy)]
pub struct SlsaSignerIdentity<'a> {
    pub identity: &'a str,
    pub issuer: &'a str,
    /// The tool's repository: `owner/repo`, `github.com/owner/repo` or
    /// `https://github.com/owner/repo`.
    pub source_repository: Option<&'a str>,
    /// The git tag the release being verified was built from, as the backend
    /// resolved it for this version (`v1.2.3`, not `refs/tags/v1.2.3`).
    /// `None` skips the check.
    pub source_tag: Option<&'a str>,
}

impl SlsaArtifact {
    pub fn from_bytes(name: String, bytes: &[u8]) -> Self {
        Self {
            name,
            sha256: hex::encode(Sha256::digest(bytes)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ArtifactRef {
    pub(crate) digest: String,
}

impl ArtifactRef {
    pub fn from_digest(digest: &str) -> Self {
        if digest.contains(':') {
            Self {
                digest: digest.to_string(),
            }
        } else {
            Self {
                digest: format!("sha256:{digest}"),
            }
        }
    }
}

#[async_trait]
pub trait AttestationSource {
    async fn fetch_attestations(&self, artifact: &ArtifactRef) -> Result<Vec<Attestation>>;
}
