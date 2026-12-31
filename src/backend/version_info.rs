//! Metadata about a single remote version.

use std::fmt::Debug;
use std::sync::atomic::{AtomicBool, Ordering};

use jiff::Timestamp;

use crate::duration::parse_into_timestamp;

static STRICT_METADATA: AtomicBool = AtomicBool::new(false);

pub fn set_strict_metadata(strict: bool) {
    STRICT_METADATA.store(strict, Ordering::Relaxed);
}

pub(crate) fn strict_metadata() -> bool {
    STRICT_METADATA.load(Ordering::Relaxed)
}

/// Information about a GitHub/GitLab release for platform-specific tools
#[derive(Debug, Clone)]
pub struct GitHubReleaseInfo {
    pub asset_pattern: Option<String>,
    pub api_url: Option<String>,
}

/// Information about a tool version including optional metadata like creation time
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct VersionInfo {
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub created_at: Option<String>,
    /// URL to the release page (e.g., GitHub/GitLab release page)
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub release_url: Option<String>,
    /// If true, this is a rolling release (like "nightly") that should always
    /// be considered potentially outdated for `mise up` purposes
    #[serde(default, skip_serializing_if = "is_false")]
    pub rolling: bool,
    /// Checksum of the release asset, used to detect changes in rolling releases
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub checksum: Option<String>,
    /// Whether this is a pre-release. `Some(true)`/`Some(false)` come from
    /// sources that can actually tell (e.g. GitHub releases' `prerelease`
    /// flag, or semver/PEP 440 detection where the version grammar is total).
    /// `None` means the source has no pre-release signal at all, so consumers
    /// can distinguish "confirmed stable" from "unknown". Metadata-free
    /// listing backends can opt in to stamping `Some(true)` from mise's
    /// legacy pre-release pattern before caching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prerelease: Option<bool>,
}

fn is_false(v: &bool) -> bool {
    !v
}

impl VersionInfo {
    pub fn created_at_timestamp(&self) -> Option<Timestamp> {
        match &self.created_at {
            Some(ts) => {
                let created = parse_into_timestamp(ts);
                if created.is_err() {
                    trace!("Failed to parse timestamp: {}", ts);
                }
                created.ok()
            }
            None => None,
        }
    }

    pub(crate) fn hidden_by_date(&self, before: Timestamp) -> bool {
        self.created_at_timestamp()
            .is_some_and(|created| created >= before)
    }

    pub fn count_hidden_by_date(versions: &[Self], before: Timestamp) -> usize {
        versions.iter().filter(|v| v.hidden_by_date(before)).count()
    }

    /// Filter versions to only include those released before the given timestamp.
    /// Versions without a created_at timestamp are included by default.
    pub fn filter_by_date(versions: Vec<Self>, before: Timestamp) -> Vec<Self> {
        versions
            .into_iter()
            .filter(|v| v.passes_cutoff(before))
            .collect()
    }

    /// Whether the version was created before `before`, or has no date.
    pub(crate) fn passes_cutoff(&self, before: Timestamp) -> bool {
        self.created_at_timestamp()
            .is_none_or(|created| created < before)
    }
}

/// Security feature information for a tool
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SecurityFeature {
    Checksum {
        #[serde(skip_serializing_if = "Option::is_none")]
        algorithm: Option<String>,
    },
    GithubAttestations {
        #[serde(skip_serializing_if = "Option::is_none")]
        signer_workflow: Option<String>,
    },
    Slsa {
        #[serde(skip_serializing_if = "Option::is_none")]
        level: Option<u8>,
    },
    Cosign,
    /// A packslip: the vendor's signed release manifest, verified against
    /// the identity or key the project name pins.
    Packslip,
    Minisign {
        #[serde(skip_serializing_if = "Option::is_none")]
        public_key: Option<String>,
    },
    Gpg,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version_info_prerelease_json_three_states() {
        // `ls-remote --json` consumers (e.g. mise-versions) rely on the
        // distinction: explicit true/false when the source can tell, key
        // absent when it cannot. A backend without a pre-release signal must
        // not serialize `prerelease: false` as if the version were confirmed
        // stable.
        let known_stable = VersionInfo {
            version: "1.0.0".into(),
            prerelease: Some(false),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&known_stable).unwrap(),
            r#"{"version":"1.0.0","prerelease":false}"#
        );

        let known_prerelease = VersionInfo {
            version: "1.1.0-rc1".into(),
            prerelease: Some(true),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&known_prerelease).unwrap(),
            r#"{"version":"1.1.0-rc1","prerelease":true}"#
        );

        let unknown = VersionInfo {
            version: "2.0.0".into(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&unknown).unwrap(),
            r#"{"version":"2.0.0"}"#
        );
    }
}
