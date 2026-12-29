//! Verifies the Sigstore provenance npm publishes for an `npm:` tool's own
//! package, inside the embedded aube install.
//!
//! aube's `trustPolicy` checks the shape of a release's attestation metadata
//! but never the signed bundle. aube hands each registry package to the
//! [`InstallProvenanceVerifier`] before it downloads the tarball, with the
//! integrity it pins for it; aube then checks the tarball against that
//! integrity itself, so an attestation whose subject digest equals it covers
//! the bytes that get installed.
//!
//! Only the tool's own package is checked. A package that publishes no
//! provenance, and one from a registry other than npmjs.org or a mirror
//! `npm.provenance_mirrors` lists, install as they do with verification off,
//! unless `mise.lock` pins the package to a source repository: then the
//! provenance must show that repository, whichever registry serves it, and a
//! package that no longer publishes any is refused.

use std::sync::{Arc, Mutex};

use aube::embed::{InstallProvenanceFuture, InstallProvenanceSubject, InstallProvenanceVerifier};
use base64::Engine as _;
use miette::miette;

use crate::backend::npm_registry;
use crate::config::{Config, Settings};
use crate::github::sigstore::{Attestation, verify_forge_attestation_sources_for_sha512};
use crate::http::HTTP;

pub(crate) struct NpmProvenanceVerifier {
    /// The config the install runs under, whose `[env]` picks the registry.
    config: Arc<Config>,
    package: String,
    /// The repository `mise.lock` pins the package to, if it does.
    pinned: Option<String>,
    verified: Mutex<Option<String>>,
}

impl NpmProvenanceVerifier {
    pub(crate) fn new(config: &Arc<Config>, package: &str, pinned: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            config: config.clone(),
            package: package.to_string(),
            pinned: pinned.map(str::to_string),
            verified: Mutex::new(None),
        })
    }

    /// The repository the package's provenance showed, once an install
    /// verified it. `None` when the package publishes no provenance.
    pub(crate) fn verified_repository(&self) -> Option<String> {
        self.verified.lock().ok()?.clone()
    }
}

impl InstallProvenanceVerifier for NpmProvenanceVerifier {
    fn verify(&self, packages: Vec<InstallProvenanceSubject>) -> InstallProvenanceFuture<'_> {
        Box::pin(async move {
            for subject in packages.iter().filter(|s| s.name == self.package) {
                let repository = verify_package(
                    &self.config,
                    &subject.name,
                    &subject.version,
                    subject.integrity.as_deref(),
                    self.pinned.as_deref(),
                )
                .await
                .map_err(|e| miette!("{e:#}"))?;
                if let (Some(repository), Ok(mut verified)) = (repository, self.verified.lock()) {
                    *verified = Some(repository);
                }
            }
            Ok(())
        })
    }
}

#[derive(serde::Deserialize)]
struct AttestationsResponse {
    attestations: Vec<NpmAttestation>,
}

/// One entry of npm's response: the registry's own `predicateType` label beside
/// the signed bundle.
#[derive(serde::Deserialize)]
struct NpmAttestation {
    #[serde(rename = "predicateType")]
    predicate_type: Option<String>,
    #[serde(flatten)]
    attestation: Attestation,
}

impl NpmAttestation {
    /// Whether npm labels this entry as SLSA provenance. The label is not
    /// signed, so it only decides what to distrust, never what to accept.
    fn labelled_provenance(&self) -> bool {
        self.predicate_type
            .as_deref()
            .is_some_and(|t| t.starts_with("https://slsa.dev/provenance/"))
    }
}

/// The entries whose signed payload is SLSA provenance. An entry npm labels as
/// provenance whose payload is not (or cannot be read) is an error rather than
/// being skipped, so a mislabelled bundle cannot stand in for provenance or
/// hide it.
fn select_provenance(entries: Vec<NpmAttestation>) -> jdx_err::Result<Vec<Attestation>> {
    let mut provenance = Vec::new();
    for entry in entries {
        let payload = entry.attestation.matches_predicate_type("provenance");
        if entry.labelled_provenance() && !payload {
            jdx_err::bail!(
                "an attestation labelled as SLSA provenance does not carry SLSA provenance"
            );
        }
        if payload {
            provenance.push(entry.attestation);
        }
    }
    Ok(provenance)
}

/// The outcome for a package with no provenance to verify: it installs as it
/// does with this off, unless the lockfile pins its source repository.
fn unverified(
    pinned: Option<&str>,
    name: &str,
    version: &str,
    why: &str,
) -> jdx_err::Result<Option<String>> {
    match pinned {
        Some(repository) => jdx_err::bail!(
            "npm:{name}@{version} {why}, but mise.lock pins its provenance to {repository}"
        ),
        None => {
            debug!("npm:{name}@{version} {why}, skipping provenance");
            Ok(None)
        }
    }
}

/// Verifies the provenance of `name@version`, a registry package whose
/// tarball is pinned by `integrity`, and returns the repository it was built
/// from, or `None` when there is none to verify and nothing pins one.
///
/// An install verifies the package aube hands it; `mise lock` verifies the
/// tool's package against the integrity of the graph it records, which an
/// install of that graph then holds the tarball to.
pub(crate) async fn verify_package(
    config: &Arc<Config>,
    name: &str,
    version: &str,
    integrity: Option<&str>,
    pinned: Option<&str>,
) -> jdx_err::Result<Option<String>> {
    let registry = npm_registry::package_registry(config, name).await?;
    let public = npm_registry::is_public_registry(&registry);
    // Another registry is asked only when it is listed as a mirror of the
    // public one, or when the lockfile pins a repository: that install fails
    // without attestations, and the ones a registry serves are checked against
    // the integrity aube pins, so asking it cannot let anything through.
    if !public && pinned.is_none() && !npm_registry::is_provenance_mirror(&registry) {
        return unverified(
            pinned,
            name,
            version,
            &format!(
                "comes from {registry}, which is neither the public registry nor listed in npm.provenance_mirrors"
            ),
        );
    }

    let url = attestations_url(&registry, name, version);
    // The public registry needs no credentials. Any other gets the TLS, proxy
    // and credentials `.npmrc` gives it, as for its metadata and tarballs.
    let fetched = if public {
        HTTP.get_text(&url).await
    } else {
        npm_registry::get_text_for_package(config, name, &url).await
    };
    let body = match fetched {
        Ok(body) => body,
        Err(err) if is_not_found(&err) => {
            let why = if public {
                "publishes no attestations".to_string()
            } else {
                format!("has no attestations on {registry}")
            };
            return unverified(pinned, name, version, &why);
        }
        // A registry that answered with more than can be read answered, so
        // this is refused like a malformed body, not a failed lookup.
        Err(err) if mise_util::http::BodyTooLarge::is_cause_of(&err) => {
            return Err(err.wrap_err(format!(
                "npm attestations for {name}@{version} are malformed"
            )));
        }
        Err(err) => {
            // As for the other provenance lookups, an unreachable API is
            // `provenance_api_failures_fatal`'s to say, unless the lockfile
            // pins a repository, which only a lookup can satisfy.
            if pinned.is_some() || Settings::get().provenance_api_failures_fatal {
                let from = if public {
                    String::new()
                } else {
                    format!(" from {registry}")
                };
                return Err(err.wrap_err(format!(
                    "failed to fetch npm attestations for {name}@{version}{from}"
                )));
            }
            warn!(
                "failed to fetch npm attestations for {name}@{version}, installing without verifying its provenance: {err:#}"
            );
            return Ok(None);
        }
    };
    // An answer that arrived but cannot be read is never a lookup failure:
    // it is refused whatever `provenance_api_failures_fatal` says. The one
    // exception is a body that does not parse as JSON, such as the `OK` npm has
    // served for some releases whose metadata advertises attestations: that
    // is the registry serving none, as a 404 is, and whoever could forge it
    // could forge the 404 too. A body too large to read is refused first, so
    // it never reaches that exception.
    mise_util::http::ensure_json_values_bounded(body.as_bytes())
        .map_err(|e| jdx_err::err!("npm attestations for {name}@{version} are malformed: {e:#}"))?;
    let response: AttestationsResponse = match mise_util::http::parse_json(body.as_bytes()) {
        Ok(response) => response,
        Err(_) if is_not_json(body.as_bytes()) => {
            if pinned.is_none() {
                warn!(
                    "npm:{name}@{version} advertises attestations, but the registry served no readable attestations; installing without verifying its provenance"
                );
            }
            return unverified(pinned, name, version, "serves no readable attestations");
        }
        Err(err) => {
            jdx_err::bail!("npm attestations for {name}@{version} are malformed: {err:#}")
        }
    };
    // npm also returns its own publish attestation, which names no repository
    // and is not provenance; a package with only that has none to verify.
    let provenance = select_provenance(response.attestations)
        .map_err(|e| e.wrap_err(format!("npm attestations for {name}@{version}")))?;
    if provenance.is_empty() {
        return unverified(pinned, name, version, "publishes no provenance");
    }

    // Only a package that publishes provenance needs a digest to check it
    // against; an older release pinned by sha1 and one with no attestations
    // install as they do with this off.
    let integrity = integrity.ok_or_else(|| {
        jdx_err::err!("npm:{name}@{version} has no pinned integrity to verify provenance against")
    })?;
    let sha512 = sha512_from_integrity(integrity).ok_or_else(|| {
        jdx_err::err!(
            "npm:{name}@{version} publishes provenance but is pinned by {integrity}, and verifying it needs a sha512 integrity"
        )
    })?;

    let mut sources = verify_forge_attestation_sources_for_sha512(&sha512, &provenance)
        .await
        .map_err(|e| jdx_err::err!("npm provenance for {name}@{version} did not verify: {e}"))?;
    sources.sort();
    sources.dedup();
    debug!(
        "npm:{name}@{version} provenance verified, built from {}",
        sources.join(", ")
    );
    match pinned {
        Some(pinned) if sources.iter().any(|source| source == pinned) => {
            Ok(Some(pinned.to_string()))
        }
        Some(pinned) => jdx_err::bail!(
            "npm:{name}@{version} was built from {}, but mise.lock pins its provenance to {pinned}",
            sources.join(", ")
        ),
        None => Ok(sources.into_iter().next()),
    }
}

/// Whether an attestations answer that did not parse is not JSON at all,
/// rather than JSON of the wrong shape or too large to read. The whole body is
/// checked, since a body such as `200 OK` or `"OK"` starts with a valid token
/// and only fails the typed parse with a data error.
fn is_not_json(body: &[u8]) -> bool {
    serde_json::from_slice::<serde::de::IgnoredAny>(body)
        .is_err_and(|e| e.is_syntax() || e.is_eof())
}

fn is_not_found(err: &jdx_err::Report) -> bool {
    err.downcast_ref::<reqwest::Error>()
        .and_then(|e| e.status())
        .is_some_and(|s| s == reqwest::StatusCode::NOT_FOUND)
}

/// The raw digest behind the `sha512-<base64>` entry of an SRI string, which
/// may list several space-separated hashes.
fn sha512_from_integrity(integrity: &str) -> Option<Vec<u8>> {
    let encoded = integrity
        .split_whitespace()
        .find_map(|hash| hash.strip_prefix("sha512-"))?;
    let digest = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    (digest.len() == 64).then_some(digest)
}

/// npm's attestations endpoint; a scoped name keeps its `/` as `%2f`.
fn attestations_url(registry: &str, name: &str, version: &str) -> String {
    format!(
        "{}/-/npm/v1/attestations/{}@{version}",
        registry.trim_end_matches('/'),
        name.replace('/', "%2f")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha512_comes_only_from_a_sha512_sri_string() {
        let integrity = "sha512-Mm1E3/CmDDCz3nDhFKTuYdB47EdRFRQMOE/EAbiG1MJW77/w1b3P7Qx7JSrVJs8PfwOLOVcKQCHErIwCTyPbag==";
        assert_eq!(sha512_from_integrity(integrity).unwrap().len(), 64);
        let multi = format!("sha1-abc= {integrity}");
        assert_eq!(sha512_from_integrity(&multi).unwrap().len(), 64);
        assert_eq!(sha512_from_integrity("sha1-abc="), None);
        assert_eq!(sha512_from_integrity("sha512-abc="), None);
        assert_eq!(sha512_from_integrity("sha512-not base64"), None);
    }

    #[test]
    fn only_the_slsa_attestation_counts_as_provenance() {
        // `@sigstore/bundle@3.1.0`: npm's publish attestation beside the SLSA one.
        let response: AttestationsResponse = serde_json::from_str(include_str!(
            "../../crates/mise-sigstore/tests/fixtures/npm_attestations_sigstore_bundle_3_1_0.json"
        ))
        .unwrap();
        assert_eq!(response.attestations.len(), 2);
        assert_eq!(select_provenance(response.attestations).unwrap().len(), 1);
    }

    #[test]
    fn an_slsa_label_without_an_slsa_payload_is_refused() {
        let entry = |predicate_type: &str| -> NpmAttestation {
            serde_json::from_value(serde_json::json!({
                "predicateType": predicate_type,
                "bundle": {"not": "a sigstore bundle"},
            }))
            .unwrap()
        };
        // npm labels it SLSA provenance, but the payload cannot be read.
        assert!(select_provenance(vec![entry("https://slsa.dev/provenance/v1")]).is_err());
        // An unreadable entry npm does not label as provenance is not provenance.
        assert!(
            select_provenance(vec![entry(
                "https://github.com/npm/attestation/tree/main/specs/publish/v0.1"
            )])
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn a_package_without_provenance_installs_unless_the_lockfile_pins_one() {
        let unpinned = unverified(None, "wrangler", "4.156.0", "publishes no provenance");
        assert_eq!(unpinned.unwrap(), None);

        let pinned = unverified(
            Some("github.com/cloudflare/workers-sdk"),
            "wrangler",
            "4.156.0",
            "publishes no provenance",
        )
        .unwrap_err()
        .to_string();
        assert!(pinned.contains("pins its provenance to github.com/cloudflare/workers-sdk"));
    }

    #[test]
    fn only_a_body_that_is_not_json_counts_as_no_attestations() {
        // `oxlint@1.95.0`: npm answered 200 with a plain-text `OK`.
        for body in ["OK", "", "200 OK", "null OK", "{\"attestations\":"] {
            assert!(is_not_json(body.as_bytes()), "{body:?}");
        }
        // JSON of the wrong shape is still refused.
        for body in [r#"{"attestations":"OK"}"#, "{}", "true", "null", r#""OK""#] {
            assert!(!is_not_json(body.as_bytes()), "{body:?}");
            assert!(mise_util::http::parse_json::<AttestationsResponse>(body.as_bytes()).is_err());
        }
    }

    #[test]
    fn attestations_url_encodes_a_scoped_name() {
        assert_eq!(
            attestations_url("https://registry.npmjs.org/", "@sigstore/bundle", "3.1.0"),
            "https://registry.npmjs.org/-/npm/v1/attestations/@sigstore%2fbundle@3.1.0"
        );
        assert_eq!(
            attestations_url("https://registry.npmjs.org", "wrangler", "4.156.0"),
            "https://registry.npmjs.org/-/npm/v1/attestations/wrangler@4.156.0"
        );
    }
}
