use crate::args::{BackendArg, ToolVersionType};
use crate::backend::VersionInfo;
use crate::backend::asset_matcher::{self, Asset, AssetPicker, ChecksumFetcher};
use crate::backend::backend_type::BackendType;
use crate::backend::options::{BackendOptions, VersionOrder};
use crate::backend::platform_target::PlatformTarget;
use crate::backend::static_helpers::{
    ArchiveLayout, VerifiableError, ensure_plain_asset_name, forget_locked_login,
    get_filename_from_url, install_artifact, is_weak_checksum, lock_url, lookup_platform_key,
    lookup_value_with_fallback, lookup_with_fallback, pin_download_with_login, pinned_checksum,
    platform_download, render_bin_path, tag_candidates, template_string, try_allowed_release_tags,
    verify_artifact, with_login_of,
};
use crate::backend::{MISE_BINS_DIR, SecurityFeature, runtime_path_for_install_path};
use crate::config::{Config, Settings, SettingsExt};
use crate::file;
use crate::http::HTTP;
use crate::install_context::InstallContext;
use crate::lockfile::{ArtifactInfo, ChecksumSource, PlatformInfo, ProvenanceType};
use crate::toolset::{
    ToolRequest, ToolSource, ToolVersion, ToolVersionOptions, scalar_value_to_string,
};
use crate::{backend::Backend, forgejo, github, gitlab};
use async_trait::async_trait;
use jdx_err::{Result, WrapErr, bail};
use jiff::Timestamp;
use regex::Regex;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use xx::regex;

pub(crate) mod workflow;

#[derive(Debug)]
pub(crate) struct UnifiedGitBackend {
    ba: Arc<BackendArg>,
}

#[derive(Debug, Clone)]
struct ReleaseAsset {
    name: String,
    url: String,
    url_api: String,
    digest: Option<String>,
    /// The GitHub release tag the asset was picked from, so provenance is
    /// looked up on that same release. `None` when it came from elsewhere (a
    /// lockfile URL, a direct `url`, GitLab or Forgejo).
    release_tag: Option<String>,
}

/// A candidate tag whose release is newer than the release-age cutoff its
/// version was chosen under.
#[derive(Debug, Clone, thiserror::Error)]
#[error("release {tag} was published {published}, after the minimum_release_age cutoff {before}")]
struct HiddenByCutoff {
    tag: String,
    published: String,
    before: jiff::Timestamp,
}

/// Why a candidate tag gave no asset. A release the cutoff hides counts as a
/// tag that is not there, so the version's other spellings are tried.
struct TagError(jdx_err::Report);

impl From<jdx_err::Report> for TagError {
    fn from(err: jdx_err::Report) -> Self {
        Self(err)
    }
}

impl VerifiableError for TagError {
    fn is_not_found(&self) -> bool {
        self.0.is::<HiddenByCutoff>() || self.0.is_not_found()
    }

    fn into_eyre(self) -> jdx_err::Report {
        self.0
    }
}

/// The release-age cutoff that chose `tv`'s version, if one did. A lockfile
/// entry and a request naming the version exactly are installed whatever
/// their age, as `minimum_release_age` documents.
fn selection_cutoff(tv: &ToolVersion) -> Option<jiff::Timestamp> {
    let chosen = tv.resolved_from_lockfile() || tv.request_pinned_this_version();
    tv.before_date.filter(|_| !chosen)
}

#[derive(Debug, Clone, Copy)]
struct AssetVerification {
    explicit_pattern: bool,
    additional_overlay: bool,
    /// The lockfile already vouches for the download, and nothing requires provenance.
    pinned: bool,
}

impl AssetVerification {
    const fn primary(explicit_pattern: bool) -> Self {
        Self {
            explicit_pattern,
            additional_overlay: false,
            pinned: false,
        }
    }

    const ADDITIONAL: Self = Self {
        explicit_pattern: true,
        additional_overlay: true,
        pinned: false,
    };

    const fn with_pinned(self, pinned: bool) -> Self {
        Self { pinned, ..self }
    }

    /// Whether an install fails when the attestations could not be looked up. For a pinned
    /// download the lookup is an extra check, which must not keep it from installing offline.
    fn lookup_failure_is_fatal(&self, expected: Option<&ProvenanceType>, setting: bool) -> bool {
        expected.is_some() || (setting && !self.pinned)
    }
}

pub(crate) const ADDITIONAL_ASSETS_STATE_FILENAME: &str = ".mise-additional-assets.toml";

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct AdditionalAssetsInstallState {
    patterns: Vec<String>,
}

pub(crate) const INSTALL_OPTIONS_FILENAME: &str = ".mise-install-options.toml";

/// The options an install was made with (see [`GitBackendOptions::install_options`]), so that
/// changing one of them installs the version again. An install without this record, from an
/// older mise or a tool stub, is used whatever its options were.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct InstallOptionsRecord {
    options: BTreeMap<String, String>,
}

const DEFAULT_GITHUB_API_BASE_URL: &str = "https://api.github.com";
const DEFAULT_GITLAB_API_BASE_URL: &str = "https://gitlab.com/api/v4";
const DEFAULT_FORGEJO_API_BASE_URL: &str = "https://codeberg.org/api/v1";

#[derive(Debug, Clone, Copy)]
struct GitBackendOptions<'a> {
    values: BackendOptions<'a>,
    default_api_url: &'static str,
}

impl<'a> GitBackendOptions<'a> {
    fn new(raw: &'a ToolVersionOptions, default_api_url: &'static str) -> Self {
        Self {
            values: BackendOptions::new(raw),
            default_api_url,
        }
    }

    /// The per-tool `libc` option, normalized to `gnu` or `musl`.
    fn libc(&self) -> Result<Option<&'static str>> {
        let backend = match self.default_api_url {
            DEFAULT_GITLAB_API_BASE_URL => "gitlab",
            DEFAULT_FORGEJO_API_BASE_URL => "forgejo",
            _ => "github",
        };
        self.values.libc(backend)
    }

    fn raw(&self) -> &'a ToolVersionOptions {
        self.values.raw()
    }

    /// An option mise uses as written and never renders, with the escapes config load put in
    /// substituted text undone (see [`ToolVersionOptions::literal`]).
    fn plain_str(&self, key: &str) -> Option<Cow<'a, str>> {
        self.values
            .str(key)
            .map(crate::tera::unescape_template_syntax)
    }

    fn api_url(&self) -> String {
        self.plain_str("api_url")
            .map(Cow::into_owned)
            .unwrap_or_else(|| self.default_api_url.to_string())
    }

    fn github_attestations(&self) -> bool {
        self.values.bool_with_default("github_attestations", true)
    }

    /// The per-tool `attestations_since` option: the first version that must
    /// carry GitHub attestations. A value mise can't read is an error rather
    /// than a requirement silently dropped.
    fn attestations_since(&self) -> Result<Option<semver::Version>> {
        let Some(value) = self.values.raw().opts.get("attestations_since") else {
            return Ok(None);
        };
        value
            .as_str()
            .and_then(|since| {
                semver::Version::parse(&crate::tera::unescape_template_syntax(since)).ok()
            })
            .map(Some)
            .ok_or_else(|| {
                jdx_err::err!(
                    "invalid attestations_since {value}: expected a complete semantic version \
                     in quotes, such as \"1.2.0\""
                )
            })
    }

    fn slsa_signer(&self) -> Option<crate::github::sigstore::SlsaSignerIdentity<'a>> {
        let identity = self
            .values
            .str("slsa_signer_identity")
            .filter(|s| !s.is_empty())?;
        let issuer = self
            .values
            .str("slsa_signer_issuer")
            .filter(|s| !s.is_empty())?;
        Some(crate::github::sigstore::SlsaSignerIdentity {
            identity,
            issuer,
            source_repository: None,
            source_tag: None,
        })
    }

    fn slsa_signer_for(&self, tv: &ToolVersion) -> Option<(String, String)> {
        let signer = self.slsa_signer()?;
        Some((
            template_string(signer.identity, tv),
            template_string(signer.issuer, tv),
        ))
    }

    fn version_prefix(&self) -> Option<Cow<'a, str>> {
        self.plain_str("version_prefix")
    }

    /// The GitHub Actions workflow whose artifacts are installed instead of release assets.
    fn workflow(&self) -> Option<Cow<'a, str>> {
        self.plain_str("workflow")
    }

    /// Whether what is downloaded for `target` is a workflow artifact, which may have a zip
    /// around it. A direct `url` is downloaded instead of one.
    fn installs_workflow_artifact(&self, target: &PlatformTarget) -> bool {
        self.workflow().is_some() && self.direct_url_for_target(target).is_none()
    }

    /// Whether `asset`, the main download or an additional one, is an artifact of the workflow.
    fn is_workflow_artifact(&self, asset: &ReleaseAsset) -> bool {
        self.workflow().is_some() && workflow::is_artifact_url(&asset.url)
    }

    /// How the main download is unpacked when it is a workflow artifact.
    fn artifact_unwrap(&self) -> workflow::Unwrap {
        let format = lookup_with_fallback(&self.raw().literal(), "format");
        workflow::Unwrap {
            // An unknown one is installed as the file it is, as for a release asset.
            format: format.map(|format| {
                file::ExtractionFormat::from_ext(&format).unwrap_or(file::ExtractionFormat::Raw)
            }),
            archives_only: false,
        }
    }

    /// The release tags this tool lists. An invalid `version_regex` is an
    /// error rather than a filter that lists nothing.
    fn tag_filter(&self) -> Result<TagFilter<'a>> {
        let regex = self
            .plain_str("version_regex")
            .map(|pattern| {
                Regex::new(&pattern)
                    .map_err(|e| jdx_err::err!("invalid version_regex {pattern:?}: {e}"))
            })
            .transpose()?;
        Ok(TagFilter {
            prefix: self.version_prefix(),
            regex,
        })
    }

    fn bin_path(&self) -> Option<String> {
        self.values.platform_string("bin_path")
    }

    fn asset_pattern_for_target(&self, target: &PlatformTarget) -> Option<String> {
        self.values
            .platform_string_for_target("asset_pattern", target)
    }

    fn additional_asset_patterns_for_target(&self, target: &PlatformTarget) -> Vec<String> {
        let Some(value) = self
            .values
            .platform_value_for_target("additional_asset_patterns", target)
        else {
            return Vec::new();
        };
        let values: Vec<String> = match value {
            toml::Value::String(value) => value
                .split(',')
                .map(str::trim)
                .map(str::to_string)
                .collect(),
            toml::Value::Array(values) => values
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::trim)
                .map(str::to_string)
                .collect(),
            _ => {
                warn!(
                    "invalid value for `additional_asset_patterns`: expected a string or array of strings"
                );
                return Vec::new();
            }
        };
        values
            .into_iter()
            .filter(|value| !value.is_empty())
            .collect()
    }

    /// Whether a platform-scoped direct download URL is configured for *any*
    /// platform.
    ///
    /// `url` short-circuits asset selection entirely in
    /// `resolve_asset_for_target`, so a release with no uploaded assets still
    /// installs. Version listing has to keep those releases, and the question
    /// has to be answered without a target because the listing is shared
    /// across platforms.
    ///
    /// Only the platform-scoped spellings count, because only those are read at
    /// install time: [`Self::direct_url_for_target`] goes through
    /// `platform_string_for_target_without_base`, which resolves
    /// `platforms.<os>-<arch>.url` and `platform_<os>_<arch>_url` and never
    /// falls back to a bare top-level `url`. Treating a base-level `url` as an
    /// exemption would keep asset-less releases listed for a tool that still
    /// runs asset selection and still fails.
    ///
    /// The `<os>-<arch>` half of that is load-bearing, which is why this checks
    /// the shape rather than just the prefix and suffix.
    /// `lookup_platform_value_for_aliases` builds every key it reads as
    /// `{platform|platforms}.{os}-{arch}.url` or
    /// `{platform|platforms}_{os}_{arch}_url`, so an option named
    /// `platforms.url` or `platform_linux_url` is never read at all. Counting
    /// one of those as an exemption is the same failure as counting a base-level
    /// `url`: the release stays listed and the install still ends in "No
    /// matching asset found".
    ///
    /// A `url` covering only some platforms exempts the tool everywhere, so an
    /// asset-less release stays listed on a platform the `url` misses and fails
    /// to install there. Narrowing that would mean deciding the version list
    /// per target, which is the thing this filter is written to avoid; the
    /// uncovered platform is no worse off than it was before any filtering
    /// existed.
    ///
    /// Whether a *value* counts is not decided here: the two lookups the install
    /// path uses answer that, so a value they reject cannot be read as an
    /// exemption and one they accept cannot be missed. They take any TOML scalar
    /// — `url = false` resolves to the string `"false"` and short-circuits asset
    /// selection just as a real URL would, badly but definitely — and reject
    /// tables and arrays.
    fn has_direct_url(&self) -> bool {
        let raw = self.values.raw();
        let opts = raw.opts.as_map();
        opts.iter().any(|(key, value)| {
            (key == "platforms" || key == "platform")
                && value.as_table().is_some_and(|table| {
                    table.keys().any(|platform| {
                        platform.contains('-')
                            && raw
                                .get_nested_string(&format!("{key}.{platform}.url"))
                                .is_some()
                    })
                })
        }) || opts
            .keys()
            .any(|key| is_flat_platform_url_key(key) && raw.get_string(key).is_some())
    }

    fn direct_url_for_target(&self, target: &PlatformTarget) -> Option<String> {
        self.values
            .platform_string_for_target_without_base("url", target)
    }

    fn no_app_for_target(&self, target: &PlatformTarget) -> bool {
        self.values.platform_bool_for_target("no_app", target)
    }

    fn filter_bins(&self) -> Option<Vec<String>> {
        let bins = self
            .parse_filter_bins(self.values.platform_value_without_base("filter_bins"))
            .or_else(|| self.parse_filter_bins(self.values.raw().opts.get("filter_bins")))?;
        Some(
            bins.iter()
                .map(|bin| crate::tera::unescape_template_syntax(bin).into_owned())
                .collect(),
        )
    }

    fn parse_filter_bins(&self, value: Option<&toml::Value>) -> Option<Vec<String>> {
        let bins: Vec<String> = match value? {
            toml::Value::String(filter_bins) => filter_bins
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            toml::Value::Array(values) => values
                .iter()
                .filter_map(|value| value.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect(),
            _ => return None,
        };
        if bins.is_empty() { None } else { Some(bins) }
    }

    /// Substring an asset name must contain to remain a candidate, applied as a
    /// pre-filter before platform autodetection.
    fn matching(&self) -> Option<Cow<'a, str>> {
        self.plain_str("matching")
    }

    /// Regex an asset name must match to remain a candidate, applied as a
    /// pre-filter before platform autodetection.
    fn matching_regex(&self) -> Option<Cow<'a, str>> {
        self.plain_str("matching_regex")
    }

    /// `matching`/`matching_regex` for *provenance* selection, suppressed when
    /// `asset_pattern` is set for this target.
    ///
    /// `asset_pattern` replaces autodetection and selects the binary directly,
    /// ignoring the matching pre-filter (see the asset-selection call sites). Its
    /// provenance must therefore align with that asset by platform alone:
    /// re-applying `matching` here could narrow provenance to a *different* binary
    /// than `asset_pattern` picked. Suppressing it also keeps an invalid
    /// `matching_regex` — which is never validated on the asset_pattern path,
    /// since that path skips `match_by_auto_detection` — from reaching the
    /// provenance picker and silently returning no provenance (a verification
    /// downgrade). When `asset_pattern` is unset this is just `matching`/
    /// `matching_regex` unchanged.
    fn matching_for_provenance(
        &self,
        target: &PlatformTarget,
        explicit_pattern: bool,
    ) -> (Option<Cow<'a, str>>, Option<Cow<'a, str>>) {
        if explicit_pattern || self.asset_pattern_for_target(target).is_some() {
            (None, None)
        } else {
            (self.matching(), self.matching_regex())
        }
    }

    /// The libc a provenance picker matches for `target`, so the provenance follows
    /// the archive that was picked. A Linux archive that names its libc decides, however
    /// it was chosen. Otherwise the `libc` option applies, unless `asset_pattern`, a
    /// direct `url` or an explicit URL chose the archive without it.
    fn libc_for_provenance(
        &self,
        target: &PlatformTarget,
        explicit_pattern: bool,
        asset_name: &str,
        tool_name: &str,
    ) -> Result<Option<String>> {
        let tool_libc = self.libc()?;
        if target.os_name() == "linux"
            && let Some(libc) = asset_matcher::linux_libc_named_by(asset_name, tool_name)
        {
            return Ok(Some(libc.to_string()));
        }
        let picked_without_option = explicit_pattern
            || self.asset_pattern_for_target(target).is_some()
            || self.direct_url_for_target(target).is_some();
        let tool_libc = if picked_without_option {
            None
        } else {
            tool_libc
        };
        Ok(asset_matcher::tool_target_libc(target, tool_libc).0)
    }

    fn lockfile_options(&self, target: &PlatformTarget) -> BTreeMap<String, String> {
        let mut result = BTreeMap::new();
        if self.api_url() != self.default_api_url {
            result.insert("api_url".to_string(), self.api_url());
        }
        if let Some(value) = self.version_prefix() {
            result.insert("version_prefix".to_string(), value.to_string());
        }
        if let Some(value) = self.plain_str("version_regex") {
            result.insert("version_regex".to_string(), value.into_owned());
        }
        for key in WORKFLOW_OPTIONS {
            if let Some(value) = self.plain_str(key) {
                result.insert(key.to_string(), value.into_owned());
            }
        }
        if let Some(value) = self.asset_pattern_for_target(target) {
            result.insert("asset_pattern".to_string(), value);
        }
        let additional_asset_patterns = self.additional_asset_patterns_for_target(target);
        if !additional_asset_patterns.is_empty() {
            result.insert(
                "additional_asset_patterns".to_string(),
                additional_asset_patterns.join(","),
            );
        }
        if let Some(value) = self.direct_url_for_target(target) {
            result.insert("url".to_string(), value);
        }
        if self.no_app_for_target(target) {
            result.insert("no_app".to_string(), "true".to_string());
        }
        if let Some(value) = self.matching() {
            result.insert("matching".to_string(), value.to_string());
        }
        if let Some(value) = self.matching_regex() {
            result.insert("matching_regex".to_string(), value.to_string());
        }
        // `resolve_lockfile_options` rejects an invalid value before this runs.
        if let Ok(Some(libc)) = self.libc() {
            result.insert("libc".to_string(), libc.to_string());
        }
        result
    }

    /// The options that mise does not read when it installs for `target`, because of the others.
    fn ignored_install_options(&self, target: &PlatformTarget) -> Vec<&'static str> {
        let direct_url = self.direct_url_for_target(target).is_some();
        let mut ignored = vec![];
        // A `url` is downloaded whatever the options that pick an asset say, and an
        // `asset_pattern` replaces autodetection and its options.
        if direct_url {
            ignored.push("asset_pattern");
        }
        if direct_url || self.asset_pattern_for_target(target).is_some() {
            ignored.extend(["matching", "matching_regex", "libc", "no_app"]);
        }
        // Additional assets still come from the release or workflow run beside a `url`.
        let only_url = direct_url && self.additional_asset_patterns_for_target(target).is_empty();
        let workflow = self.workflow().is_some();
        if only_url {
            ignored.push("api_url");
        }
        // These choose a release by its tag, and a workflow run has none.
        if only_url || workflow {
            ignored.extend(["version_prefix", "version_regex"]);
        }
        // These choose a run of the `workflow`.
        if only_url || !workflow {
            ignored.extend(WORKFLOW_OPTIONS);
        }
        ignored
    }

    /// Whether these options, the part of `effective` that someone chose, ask for an install of
    /// their own. One that `effective` makes mise ignore does not.
    fn ask_for_install(&self, effective: &GitBackendOptions<'_>) -> bool {
        let target = PlatformTarget::from_current();
        let ignored = effective.ignored_install_options(&target);
        let counts = |key: &str| !ignored.contains(&key);
        let scoped = |key: &str| {
            self.values
                .platform_value_for_target(key, &target)
                .is_some()
        };
        // Set to its default, such as `no_app = false`, one of these is not in the record.
        let set_to_default = [
            // Not read from a platform's table.
            ("api_url", self.plain_str("api_url").is_some()),
            ("filter_bins", scoped("filter_bins")),
            ("no_app", scoped("no_app")),
        ];
        self.install_options().keys().any(|key| counts(key))
            || set_to_default
                .into_iter()
                .any(|(key, set)| set && counts(key))
    }

    /// The options that decide which files an install on this machine has and what they are
    /// called: those that pick the download, and those [`install_artifact`] and `filter_bins`
    /// lay it out by. Each has one spelling here, so writing an option another way (a string
    /// for an array, or under this platform's key) is not a change.
    fn install_options(&self) -> BTreeMap<String, String> {
        let target = PlatformTarget::from_current();
        let mut result = self.lockfile_options(&target);
        // Has a record of its own: `AdditionalAssetsInstallState`.
        result.remove("additional_asset_patterns");
        for key in self.ignored_install_options(&target) {
            result.remove(key);
        }
        let literal = self.raw().literal();
        for key in ["strip_components", "format", "rename_exe"] {
            if let Some(value) = lookup_value_with_fallback(&literal, key) {
                let value = scalar_value_to_string(value).unwrap_or_else(|| value.to_string());
                result.insert(key.to_string(), value);
            }
        }
        if let Some(bin) = platform_download(&literal).bin {
            result.insert("bin".to_string(), bin);
        }
        if let Some(bin_path) = self.bin_path() {
            result.insert("bin_path".to_string(), bin_path);
        }
        if let Some(bins) = self.filter_bins() {
            // As JSON, since a name can hold a comma.
            result.insert(
                "filter_bins".to_string(),
                serde_json::json!(bins).to_string(),
            );
        }
        // A `url` can hold a login or a token, which is not to be written into the install.
        result
            .into_iter()
            .map(|(key, value)| {
                let value = mise_util::redactions::strip_credentials_in_value(&value).into_owned();
                (key, value)
            })
            // The default with a login is still the default.
            .filter(|(key, value)| key != "api_url" || value != self.default_api_url)
            .collect()
    }
}

/// GitHub artifact attestations are only served by https://api.github.com. GHE
/// Server doesn't implement the attestations endpoint, so any verification
/// attempt against a custom api_url will fail. Callers gate on this so users
/// don't have to disable `MISE_GITHUB_ATTESTATIONS` globally for GHE tools.
/// The provenance an install must verify: the registry's requirement when
/// there is one, since a lockfile may have been written without it (after a
/// wrong "no attestations", or recording SLSA instead); otherwise the
/// lockfile's.
fn expected_install_provenance(
    locked: Option<ProvenanceType>,
    required: Option<ProvenanceType>,
) -> Option<ProvenanceType> {
    required.or(locked)
}

/// Whether a lockfile's recorded provenance lets an install skip
/// verification: only when it is what is required, if anything.
fn locked_provenance_satisfies(
    locked: Option<&ProvenanceType>,
    required: Option<&ProvenanceType>,
) -> bool {
    required.is_none_or(|required| locked == Some(required))
}

/// Whether an entry `mise lock` wrote without provenance means that `asset` has none. The build of
/// a workflow artifact can attest the file inside it, whose digest `mise lock` does not know
/// without downloading it, so the install looks for that itself.
fn lock_looks_for_provenance(opts: &GitBackendOptions<'_>, asset: &ReleaseAsset) -> bool {
    !opts.is_workflow_artifact(asset)
}

/// Fail `mise lock` when verification settled on anything other than the
/// required provenance (SLSA, or nothing at all).
fn ensure_required_provenance(
    tv: &ToolVersion,
    required: Option<&ProvenanceType>,
    verified: Option<&ProvenanceType>,
) -> Result<()> {
    match required {
        Some(required) if verified != Some(required) => Err(jdx_err::err!(
            "mise registry or attestations_since requires {required} provenance for {tv} but {}. \
             This may indicate a downgrade attack.",
            verified.map_or_else(
                || "none was verified".to_string(),
                |verified| format!("only {verified} was verified")
            )
        )),
        _ => Ok(()),
    }
}

/// Where to download a release asset from: its browser URL on the public
/// forges, which isn't API-rate-limited (60 requests an hour without a token
/// on GitHub), with the API endpoint only when the browser URL can't serve it
/// (a private repository). A custom API (GitHub Enterprise, a self-hosted
/// GitLab or Forgejo) is used directly.
async fn asset_download_url(asset: &ReleaseAsset) -> String {
    release_file_url(&asset.url, &asset.url_api, None).await
}

/// The request that downloads `asset`: the URL [`asset_download_url`] picks,
/// with the headers `headers_for` gives that URL (the forge token). The
/// install and every download `mise lock` hashes send this request.
async fn asset_download(
    asset: &ReleaseAsset,
    headers_for: impl Fn(&str) -> Result<reqwest::header::HeaderMap>,
) -> Result<(String, reqwest::header::HeaderMap)> {
    let url = asset_download_url(asset).await;
    let headers = headers_for(&url)?;
    Ok((url, headers))
}

/// `err`, a failed download of `asset`, with the reason when only workflow artifacts have it.
fn explain_download_error(
    err: jdx_err::Report,
    asset: &ReleaseAsset,
    opts: &GitBackendOptions<'_>,
) -> jdx_err::Report {
    if workflow::is_artifact_url(&asset.url) {
        workflow::explain_download_error(err, &asset.name, &opts.api_url())
    } else {
        err
    }
}

/// Downloads a release's checksum files from where the install download would get
/// them, with the same forge token. A private repository serves a checksum file
/// only from its API endpoint, as it does the asset itself.
struct ForgeChecksumSource<'a> {
    backend: &'a UnifiedGitBackend,
    api_url: String,
}

impl asset_matcher::ChecksumSource for ForgeChecksumSource<'_> {
    async fn fetch_text(&self, file: &Asset) -> Result<String> {
        // Before the headers: finding a forge token can refresh it over the
        // network, and the download would be refused offline anyway.
        jdx_err::ensure!(!Settings::get().offline(), "offline mode is enabled");
        let forge_headers = |url: &str| {
            if self.backend.is_gitlab() {
                gitlab::get_headers(url, &self.api_url)
            } else if self.backend.is_forgejo() {
                forgejo::get_headers(url, &self.api_url)
            } else {
                github::get_headers(url, &self.api_url)
            }
        };
        // The probe that picks between the browser and API URLs carries the
        // same forge headers as the request, and nothing added by host.
        let url = release_file_url(&file.url, &file.url_api, Some(&forge_headers)).await;
        let headers = forge_headers(&url)?;
        // The release chooses this URL, and a GitLab or Forgejo release link can
        // point anywhere. The response is recorded as the asset's checksum (in
        // `mise.lock`, or a mismatch error), so the request carries only the
        // forge headers above: the GitHub token the shared client adds by host
        // would read a private GitHub file for the release's author. A netrc
        // login follows the tool's scope, as for the release's assets.
        HTTP.get_text_request(url)
            .without_host_auth()
            .headers(&headers)
            .send()
            .await
    }
}

/// Builds the forge headers for a request to a URL.
type ForgeHeaders<'a> = dyn Fn(&str) -> Result<reqwest::header::HeaderMap> + Sync + 'a;

/// [`asset_download_url`] for any file in a release, such as a checksum file.
/// With `probe_headers`, the probe of the browser URL carries only the headers
/// it builds for that URL, not the credentials the HTTP client adds by host
/// alone.
async fn release_file_url(
    url: &str,
    url_api: &str,
    probe_headers: Option<&ForgeHeaders<'_>>,
) -> String {
    if let Some(url_api) = custom_api_download_url(url_api) {
        debug!(
            "Since the tool resides on a custom GitHub/GitLab API ({:?}), the asset download will be performed using the given API instead of browser URL download",
            url_api
        );
        url_api.to_string()
    } else if url_api.is_empty() {
        url.to_string()
    } else {
        match probe_headers {
            Some(headers) => github::pick_reachable_release_link_url(url, url_api, headers).await,
            None => github::pick_reachable_asset_url(url, url_api).await,
        }
    }
}

/// `url_api` when a release file is downloaded from it alone: an API URL on a
/// custom API (GitHub Enterprise, a self-hosted GitLab or Forgejo). The public
/// forges serve the browser URL first (#14465).
pub(crate) fn custom_api_download_url(url_api: &str) -> Option<&str> {
    (!url_api.is_empty() && !is_public_forge_api_url(url_api)).then_some(url_api)
}

/// How `mise lock` marks `asset`'s digest in the lockfile: one from a release
/// mise-versions served, not checked against a download at lock time, is only
/// compared after a real download and never reuses a kept one.
fn locked_digest_source(asset: &ReleaseAsset, downloaded: bool) -> Option<ChecksumSource> {
    (asset.digest.is_some()
        && !downloaded
        && crate::versions_host::is_mirrored_asset_api_url(&asset.url_api))
    .then_some(ChecksumSource::VersionsHost)
}

/// Record `asset` in its lockfile entry, its digest as the checksum when the
/// entry has none, and return the checksum that may pick a kept download with
/// no request: `pinned` (the tool's or the lockfile's, read before this) or else
/// the asset's digest. A digest mise-versions supplied is not used that way, or
/// it could choose which kept file is installed; it is only compared with the
/// file after the download.
fn record_release_asset(
    platform_info: &mut PlatformInfo,
    asset: &ReleaseAsset,
    pinned: Option<String>,
) -> Option<String> {
    platform_info.url = Some(lock_url(&asset.url));
    platform_info.url_api = lock_url_api(&asset.url_api);
    if let Some(digest) = &asset.digest
        && platform_info.checksum.is_none()
    {
        debug!("using GitHub API digest for checksum verification");
        platform_info.checksum = Some(digest.clone());
    }
    pinned.or_else(|| {
        crate::versions_host::digest_download_pin(asset.digest.as_deref(), Some(&asset.url_api))
    })
}

/// An asset's `url_api` as `mise.lock` records it, without a login. A Forgejo
/// attachment URL is built from `api_url`, and a direct `url` option is the
/// user's own, so either can hold one (`https://user:token@host/api/v1`).
fn lock_url_api(url_api: &str) -> Option<String> {
    (!url_api.is_empty()).then(|| lock_url(url_api))
}

/// An entry's `download_url`, `download_url_api` and `download_headers`, as
/// [`UnifiedGitBackend::lock_download`] gives them.
type LockDownload = (
    Option<crate::lockfile::LoginUrl>,
    Option<crate::lockfile::LoginUrl>,
    Option<crate::lockfile::DownloadHeaders>,
);

/// The URLs `mise lock` downloads `locked` from to complete its checksum or
/// check a replaced md5 or sha1 pin: the lock entry's `download_url` and
/// `download_url_api`. `locked` is the asset a locked install downloads, as
/// [`ConfiguredLogins::locked_primary`] or
/// [`ConfiguredLogins::locked_additional`] builds it from the entry, so these
/// name the file [`asset_download_url`] gives that install, with the login it
/// sends. On a custom API that is the API URL alone, so neither check can hash
/// the browser URL instead. On a public forge the browser URL stays first, as
/// the install prefers it (#14465), and only the logins the recorded URLs
/// leave out are added.
fn lock_download_urls(
    locked: &ReleaseAsset,
) -> (
    Option<crate::lockfile::LoginUrl>,
    Option<crate::lockfile::LoginUrl>,
) {
    if let Some(api) = custom_api_download_url(&locked.url_api) {
        let api = crate::lockfile::LoginUrl::new(api);
        return (Some(api.clone()), Some(api));
    }
    (
        crate::lockfile::LoginUrl::of(&locked.url),
        crate::lockfile::LoginUrl::of(&locked.url_api),
    )
}

/// The `url`, `url_api` and checksum `mise lock` records for `asset`, the
/// asset a locked install downloads (see [`locked_lock_asset`]). With no
/// checksum, or an md5 or sha1 one, an asset whose URLs hold a login is hashed
/// now, downloaded as the install downloads it ([`asset_download`]), and
/// checked against the weak checksum. The recorded URLs, without the login,
/// would be refused later. This happens in either `lockfile_mode`: a
/// merge-mode lock would otherwise hash the recorded URLs, and nothing else
/// keeps a login that only `url_api` or an additional artifact holds.
async fn lock_urls_of(
    asset: &ReleaseAsset,
    headers_for: impl Fn(&str) -> Result<reqwest::header::HeaderMap>,
) -> Result<(String, Option<String>, Option<String>)> {
    let has_login = |url: &str| lock_url(url) != url;
    let mut checksum = asset.digest.clone();
    if checksum.as_deref().is_none_or(is_weak_checksum)
        && (has_login(&asset.url) || has_login(&asset.url_api))
    {
        let (url, headers) = asset_download(asset, headers_for).await?;
        checksum = Some(checksum_of_download(&url, &headers, checksum.as_deref()).await?);
    }
    Ok((lock_url(&asset.url), lock_url_api(&asset.url_api), checksum))
}

/// `asset`, as the release gave it to `mise lock`, replaced by the asset a
/// locked install of the entry downloads: at the URLs the entry records, with
/// only the logins `logins` puts back from the configuration
/// ([`ConfiguredLogins::locked_primary`], or
/// [`ConfiguredLogins::locked_additional`] when `primary` is false).
/// Everything `mise lock` downloads to hash or verify the asset then sends
/// the request that install sends.
///
/// The release can give a URL with a login of its own, such as a GitLab
/// release link. `mise.lock` does not record it, and nothing puts it back, so
/// the install downloads that URL without it. The asset is downloaded so now,
/// with `headers_for`: a server that needs the login fails `mise lock` here,
/// before the entry is written, and otherwise the bytes it served are what the
/// checksum pins. Returns whether it was downloaded.
async fn locked_lock_asset(
    asset: ReleaseAsset,
    logins: &ConfiguredLogins,
    primary: bool,
    headers_for: impl Fn(&str) -> Result<reqwest::header::HeaderMap>,
) -> Result<(ReleaseAsset, bool)> {
    let mut locked = locked_asset_of(&asset, logins, primary);
    if !loses_login(&asset, &locked) {
        return Ok((locked, false));
    }
    let (download_url, headers) = asset_download(&locked, headers_for).await?;
    let checksum = checksum_of_download(&download_url, &headers, locked.digest.as_deref())
        .await
        .wrap_err_with(|| lost_login_error(&asset.name, &download_url))?;
    locked.digest = Some(checksum);
    Ok((locked, true))
}

/// The asset a locked install downloads for the entry that records `asset`:
/// its URLs without a login, with only the logins `logins` puts back
/// ([`ConfiguredLogins::locked_primary`], or
/// [`ConfiguredLogins::locked_additional`] when `primary` is false). The
/// name, release tag and digest are `asset`'s.
fn locked_asset_of(asset: &ReleaseAsset, logins: &ConfiguredLogins, primary: bool) -> ReleaseAsset {
    let (url, url_api) = (
        lock_url(&asset.url),
        lock_url_api(&asset.url_api).unwrap_or_default(),
    );
    let mut locked = if primary {
        logins.locked_primary(&url, &url_api)
    } else {
        logins.locked_additional(&url, &url_api)
    };
    locked.name = asset.name.clone();
    locked.release_tag = asset.release_tag.clone();
    locked.digest = asset.digest.clone();
    locked
}

/// Whether a URL of `asset` holds a login that `locked`, the asset a locked
/// install downloads for it ([`locked_asset_of`]), does not get back.
fn loses_login(asset: &ReleaseAsset, locked: &ReleaseAsset) -> bool {
    let lost = |given: &str, kept: &str| lock_url(given) != given && !same_url(given, kept);
    lost(&asset.url, &locked.url) || lost(&asset.url_api, &locked.url_api)
}

/// Why a download of `name` from `download_url` without the release's login
/// failed, for `mise lock` and for the lockfile update after an install.
pub(crate) fn lost_login_error(name: &str, download_url: &str) -> String {
    format!(
        "{name}: the release gives a URL with a login, which mise.lock does not record. \
         A locked install downloads {} with only the logins of the `api_url` and \
         `url` options, and that download failed. Put the login in one of those \
         options, or give the server a token mise sends.",
        lock_url(download_url)
    )
}

/// What a locked install downloads for `asset`, when a URL of `asset` holds a
/// login nothing in the configuration puts back, such as a GitLab release
/// link's: the asset a locked install of the entry downloads
/// ([`locked_asset_of`]), from the `forge` whose token `api_url` selects. The
/// install downloads the release's URL as it is and marks its entry with this
/// ([`crate::lockfile::PlatformInfo::locked_download`]). Nothing is requested
/// here: the entry is recorded without the login, so the lockfile update, when
/// it writes the entry, makes the download ([`locked_download_request`]) and
/// leaves the entry out when a locked install could not fetch it
/// ([`crate::lockfile::check_locked_downloads`]).
fn locked_download_of(
    asset: &ReleaseAsset,
    logins: &ConfiguredLogins,
    primary: bool,
    forge: &BackendType,
    api_url: &str,
) -> Option<crate::lockfile::LockedDownload> {
    let locked = locked_asset_of(asset, logins, primary);
    loses_login(asset, &locked).then(|| crate::lockfile::LockedDownload {
        name: asset.name.clone(),
        url: crate::lockfile::LoginUrl::new(&locked.url),
        url_api: crate::lockfile::LoginUrl::new(&locked.url_api),
        api_url: crate::lockfile::LoginUrl::new(api_url),
        forge: forge.clone(),
    })
}

/// The request a locked install sends for `download`, as [`asset_download`]
/// builds it: the URL it picks, which can mean asking the public forge which
/// URL serves the asset, and the forge token for that URL.
pub(crate) async fn locked_download_request(
    download: &crate::lockfile::LockedDownload,
) -> Result<(String, reqwest::header::HeaderMap)> {
    let asset = ReleaseAsset {
        name: download.name.clone(),
        url: download.url.as_str().to_string(),
        url_api: download.url_api.as_str().to_string(),
        digest: None,
        release_tag: None,
    };
    asset_download(&asset, |url| {
        forge_headers(&download.forge, url, download.api_url.as_str())
    })
    .await
}

/// The headers a download from `url` sends to `forge`: the forge token
/// configured for the server of `api_url`, when `url` is on it.
fn forge_headers(
    forge: &BackendType,
    url: &str,
    api_url: &str,
) -> Result<reqwest::header::HeaderMap> {
    match forge {
        BackendType::Gitlab => gitlab::get_headers(url, api_url),
        BackendType::Forgejo => forgejo::get_headers(url, api_url),
        _ => github::get_headers(url, api_url),
    }
}

/// Whether `a` and `b` name the same URL, login included, however each is
/// spelled (`https://host:443/a` is `https://host/a`).
fn same_url(a: &str, b: &str) -> bool {
    a == b
        || matches!(
            (url::Url::parse(a), url::Url::parse(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// The sha256 of the file at `url`, downloaded with `headers` and checked
/// against `expected` (`algorithm:hash`) first.
async fn checksum_of_download(
    url: &str,
    headers: &reqwest::header::HeaderMap,
    expected: Option<&str>,
) -> Result<String> {
    let dir = super::lock_scratch::download_dir()?;
    let path = dir.path().join("artifact");
    HTTP.download_file_with_headers(url, &path, headers, None)
        .await?;
    if let Some((algorithm, hash)) = expected.and_then(|c| c.split_once(':')) {
        crate::hash::ensure_checksum(&path, hash, None, algorithm)?;
    }
    Ok(format!(
        "sha256:{}",
        crate::hash::file_hash_sha256(&path, None)?
    ))
}

/// The configured URLs whose login goes back on a URL read from `mise.lock`,
/// one for each role: the direct `url` option for the asset it names, and
/// `api_url` for the API URLs of release assets. A URL gets only the login of
/// its own role's URL, and only on that URL's server (same scheme, host and
/// port), so two logins on one server stay apart.
#[derive(Debug, Default)]
struct ConfiguredLogins {
    direct: Option<url::Url>,
    api: Option<url::Url>,
}

impl ConfiguredLogins {
    fn new(opts: &GitBackendOptions<'_>, tv: &ToolVersion, target: &PlatformTarget) -> Self {
        let with_login = |url: String| {
            url::Url::parse(&url)
                .ok()
                .filter(|url| !url.username().is_empty() || url.password().is_some())
        };
        Self {
            direct: opts
                .direct_url_for_target(target)
                .and_then(|url| with_login(template_string_for_target(&url, tv, target))),
            api: with_login(opts.api_url()),
        }
    }

    /// The `url` and `url_api` of the primary asset. A direct `url` asset
    /// records that URL as both.
    fn primary(&self, url: &str, url_api: &str) -> (String, String) {
        let api = if self.direct.is_some() && url_api == url {
            self.direct.as_ref()
        } else {
            self.api.as_ref()
        };
        // A workflow artifact has only an API URL.
        let web = if workflow::is_artifact_url(url) && self.direct.is_none() {
            self.api.as_ref()
        } else {
            self.direct.as_ref()
        };
        (
            with_configured_login(url, web),
            with_configured_login(url_api, api),
        )
    }

    /// The `url_api` of an additional artifact, which is never a direct `url`.
    fn additional_api(&self, url_api: &str) -> String {
        with_configured_login(url_api, self.api.as_ref())
    }

    /// The primary asset a locked install downloads, for the entry that
    /// records it at `url` and `url_api`. `mise lock` builds the URLs it checks
    /// the asset at from this too (see [`lock_download_urls`]), so the two
    /// send the same login to the same server.
    fn locked_primary(&self, url: &str, url_api: &str) -> ReleaseAsset {
        let (with_login, with_login_api) = self.primary(url, url_api);
        ReleaseAsset {
            name: get_filename_from_url(url),
            url: with_login,
            url_api: with_login_api,
            digest: None, // Don't use old digest from lockfile, will be fetched fresh if needed
            release_tag: None,
        }
    }

    /// [`Self::locked_primary`] for an additional artifact.
    fn locked_additional(&self, url: &str, url_api: &str) -> ReleaseAsset {
        ReleaseAsset {
            name: get_filename_from_url(url),
            url: if workflow::is_artifact_url(url) {
                self.additional_api(url)
            } else {
                url.to_string()
            },
            url_api: self.additional_api(url_api),
            digest: None,
            release_tag: None,
        }
    }
}

/// `url` with the login of `base` put back when it is on that server. Any
/// other URL is returned as it is.
fn with_configured_login(url: &str, base: Option<&url::Url>) -> String {
    let (Some(base), Ok(parsed)) = (base, url::Url::parse(url)) else {
        return url.to_string();
    };
    let restored = with_login_of(parsed.clone(), base);
    if restored == parsed {
        url.to_string()
    } else {
        restored.to_string()
    }
}

/// Whether the tool's options or lockfile pin the checksum of the asset being
/// resolved for `target`. The primary asset (`asset_pattern` is None) is pinned
/// by the tool's checksum; an additional artifact by the checksum mise.lock
/// keeps at its pattern's position, which is all an untrusted lockfile keeps
/// of it (see `Lockfile::drop_what_needs_trust`). Download verification then
/// checks the asset against that checksum.
fn pins_asset(
    tv: &ToolVersion,
    opts: &GitBackendOptions<'_>,
    target: &PlatformTarget,
    asset_pattern: Option<&str>,
) -> bool {
    let platform_key = target.to_key();
    let Some(asset_pattern) = asset_pattern else {
        return pinned_checksum(tv, &platform_key, opts.raw()).is_some();
    };
    let patterns = opts.additional_asset_patterns_for_target(target);
    let Some(artifacts) = tv
        .lock_platforms
        .get(&platform_key)
        .map(|platform| &platform.additional_artifacts)
        .filter(|artifacts| artifacts.len() == patterns.len())
    else {
        return false;
    };
    patterns
        .iter()
        .zip(artifacts)
        .find(|(pattern, _)| *pattern == asset_pattern)
        .is_some_and(|(_, artifact)| {
            artifact.checksum.is_some() && artifact.checksum_source.is_none()
        })
}

/// Whether `url` is under one of the public forges' API base URLs. Compared on
/// the parsed URL, because the parser also accepts other spellings of the same
/// host (`HTTPS://`, a leading space, userinfo) that a prefix test would take
/// for a custom API, downloading the URL as given and skipping the browser URL
/// and the asset-ID check.
fn is_public_forge_api_url(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    [
        DEFAULT_GITHUB_API_BASE_URL,
        DEFAULT_GITLAB_API_BASE_URL,
        DEFAULT_FORGEJO_API_BASE_URL,
    ]
    .iter()
    .filter_map(|base| url::Url::parse(base).ok())
    .any(|base| base.origin() == url.origin() && url.path().starts_with(base.path()))
}

fn attestations_supported(api_url: &str) -> bool {
    api_url.trim_end_matches('/') == DEFAULT_GITHUB_API_BASE_URL
}

/// The files whose GitHub attestation vouches for the download at `path`: the download itself, and
/// for a workflow artifact with a zip around it, the file inside, which is what a build attests.
fn attested_files(
    path: &Path,
    opts: &GitBackendOptions<'_>,
    asset: &ReleaseAsset,
) -> Result<AttestedFiles> {
    let mut files = vec![path.to_path_buf()];
    let mut scratch = None;
    if opts.is_workflow_artifact(asset) {
        let dir = workflow::scratch_dir(path)?;
        files.extend(workflow::file_inside(path, dir.path())?);
        scratch = Some(dir);
    }
    Ok(AttestedFiles {
        files,
        _scratch: scratch,
    })
}

struct AttestedFiles {
    files: Vec<PathBuf>,
    /// Holds the file taken out of a workflow artifact.
    _scratch: Option<tempfile::TempDir>,
}

fn github_attestations_disabled_for_tool_error(tv: &ToolVersion) -> jdx_err::Report {
    jdx_err::err!(
        "Lockfile requires github-attestations provenance for {tv} but \
         github_attestations is disabled for this tool. Re-run `mise lock` \
         to refresh the lockfile, or remove github_attestations = false."
    )
}

fn slsa_signer_missing_error(tv: &ToolVersion) -> jdx_err::Report {
    jdx_err::err!(
        "Lockfile requires SLSA provenance for {tv}, but this tool has no expected signer. \
         Set slsa_signer_identity and slsa_signer_issuer in the tool options, \
         or refresh the lockfile after choosing another verification method."
    )
}

/// The name a GitLab or Forgejo asset is downloaded as. `mise lock` names each
/// locked artifact after the last part of its URL, and a locked install already
/// does the same (`locked_primary`). Using that name on a first install too
/// means the install, `mise lock` and a later locked install unpack the same
/// files. Assets are still matched by the release's own name.
fn forge_download_name(url: &str) -> String {
    get_filename_from_url(url)
}

/// A tool that names its SLSA signer has asked for that check, so a release
/// without provenance it can verify is refused rather than installed unchecked:
/// replacing the binary and deleting (or emptying) its provenance is exactly
/// what the signer is there to catch.
fn slsa_provenance_missing_error(tv: &ToolVersion, asset_name: &str) -> jdx_err::Report {
    jdx_err::err!(
        "slsa_signer_identity is set for {tv} but the release has no verifiable SLSA \
         provenance for {asset_name}. Remove the slsa_signer options if the tool does \
         not publish SLSA provenance."
    )
}

/// Status returned from verification attempts
enum VerificationStatus {
    /// No attestations or provenance found (not an error, tool may not have them)
    NoAttestations,
    /// A remote API or download failed while checking provenance.
    ApiError(String),
    /// An error occurred during verification
    Error(String),
}

/// Check if an SLSA verification error indicates a format/parsing issue rather than
/// an actual verification failure. Some provenance files (e.g., BuildKit raw provenance)
/// exist but aren't in a sigstore-verifiable format.
///
/// `Sigstore(msg)` covers errors that originated in `sigstore-verify` itself
/// (e.g. `missing field 'verificationMaterial'` when the file is a legacy
/// cosign v1 bundle that the modern bundle deserializer rejects). Those are
/// format mismatches, not signature failures, so we let the caller fall
/// back to alternate verification paths.
fn is_slsa_format_issue(e: &crate::github::sigstore::AttestationError) -> bool {
    match e {
        crate::github::sigstore::AttestationError::NoAttestations => true,
        crate::github::sigstore::AttestationError::UnsupportedFormat(_) => true,
        crate::github::sigstore::AttestationError::Verification(msg)
        | crate::github::sigstore::AttestationError::Sigstore(msg) => {
            msg.contains("does not contain valid attestations")
                || msg.contains("No certificate found")
                || msg.contains("neither DSSE envelope nor message signature")
                || msg.contains("missing field")
                || msg.contains("not a sigstore or cosign bundle")
                || msg.contains("not a JSON DSSE envelope")
        }
        _ => false,
    }
}

/// The options that choose which workflow run is installed, for the github backend only.
pub(crate) const WORKFLOW_OPTIONS: [&str; 3] = ["workflow", "branch", "artifact_version_regex"];

/// Returns install-time-only option keys for GitHub/GitLab backend.
pub(crate) fn install_time_option_keys() -> Vec<String> {
    vec![
        "asset_pattern".into(),
        "additional_asset_patterns".into(),
        "url".into(),
        "version_prefix".into(),
        "version_regex".into(),
        "no_app".into(),
        "matching".into(),
        "matching_regex".into(),
        "bin".into(),
        "rename_exe".into(),
        "bin_path".into(),
        "libc".into(),
    ]
}

/// Whether a flat option name is one the install path reads as a
/// platform-scoped `url`: `platform_<os>_<arch>_url` or the `platforms_` spelling.
///
/// The arch half is required. `platform_linux_url` looks like one of these and
/// is never read, so treating it as an exemption would list releases that
/// cannot be installed. Split on the *first* underscore only, so an arch that
/// contains one — `platform_linux_x86_64_url` — still resolves.
fn is_flat_platform_url_key(key: &str) -> bool {
    key.strip_prefix("platforms_")
        .or_else(|| key.strip_prefix("platform_"))
        .and_then(|rest| rest.strip_suffix("_url"))
        .and_then(|platform| platform.split_once('_'))
        .is_some_and(|(os, arch)| !os.is_empty() && !arch.is_empty())
}

/// Partition the remote-version cache only when this tool's direct-URL
/// exemption is not the one the registry hands everybody.
///
/// The exemption changes the shape of the version list, so a tool that has it
/// cannot share a cache entry with one that does not. But a registry entry that
/// declares platform URLs gives *every* client the same exemption, and
/// mise-versions is built from that same canonical configuration — so isolating
/// there would only cost the shared listing for no difference in content. The
/// context therefore appears when a local config, alias, or inline option moves
/// the exemption away from the registry default, in either direction.
///
/// This mirrors what `has_local_version_listing_option_override` already does
/// for `api_url` and `version_prefix` in `backend/mod.rs`: a registry-supplied
/// value is identical for everyone, so it keeps the versions host available.
///
/// Only the effective boolean is hashed. The URL itself is install-only and may
/// carry a token.
fn direct_url_cache_context(effective: bool, registry_default: bool) -> Option<String> {
    (effective != registry_default).then(|| crate::hash::hash_to_str(&effective))
}

/// Which release tags a tool lists: those that start with `version_prefix`
/// and match `version_regex`, when they are set.
///
/// The regex only filters. A listed tag still becomes a version by the usual
/// prefix stripping, so the install path finds the tag again the same way.
struct TagFilter<'a> {
    prefix: Option<Cow<'a, str>>,
    regex: Option<Regex>,
}

impl TagFilter<'_> {
    fn lists(&self, tag: &str) -> bool {
        self.prefix.as_deref().is_none_or(|p| tag.starts_with(p)) && self.allows(tag)
    }

    /// Whether a tag may be installed from. Installing still tries the tag
    /// spellings without `version_prefix`, for tags written out by hand, but
    /// never one `version_regex` leaves out: a repository with both `1.2.3`
    /// and `v1.2.3` would otherwise install the release the listing excluded.
    fn allows(&self, tag: &str) -> bool {
        self.regex.as_ref().is_none_or(|re| re.is_match(tag))
    }
}

/// The tag of the release of `repo` that `query`, `latest` or a version or
/// version prefix, selects, as for a `github:` tool. A release needs no assets,
/// since what is taken from it is the source. `cutoff` holds back newer
/// releases, but never moves back past `in_use`, the tag in use, while that
/// release is still listed: a withdrawn one holds nothing back.
pub(crate) async fn resolve_release_tag(
    api_url: &str,
    repo: &str,
    query: &str,
    cutoff: Option<Timestamp>,
    in_use: Option<&str>,
) -> Result<String> {
    let backend = UnifiedGitBackend::from_arg(BackendArg::from(format!("github:{repo}")));
    // every release, since a version may name an old one, and a newer match
    // must not hide it
    let listing = github::list_complete_release_versions(api_url, repo).await?;
    let mut releases = listing.releases;
    for tag in unlisted_tags(repo, &releases, listing.cut_short, query, in_use) {
        if let Some(release) = find_release(api_url, repo, &tag).await? {
            list_release(&mut releases, release.into());
        }
    }
    // the release the repository marks as latest, which is not always the one
    // published last
    let marked = if query == "latest" {
        find_release(api_url, repo, "latest").await?
    } else {
        None
    };
    let marked = marked.map(|release| {
        let tag = release.tag_name.clone();
        list_release(&mut releases, release.into());
        tag
    });
    backend.select_release_tag(&releases, query, cutoff, in_use, marked.as_deref())
}

/// The release `repo` has for `tag`, or with `latest` the one it marks so.
/// `None` only where there is none: any other failure is an error, as choosing
/// without the release could pick a different one.
async fn find_release(
    api_url: &str,
    repo: &str,
    tag: &str,
) -> Result<Option<github::GithubRelease>> {
    match github::get_release_for_url_with_versions_host(api_url, repo, tag, true).await {
        // listings drop drafts, so one found by its tag counts no more
        Ok(release) => Ok(Some(release).filter(|r| !r.draft)),
        Err(err) if crate::versions_host::is_not_found(&err) => {
            debug!("no release {tag} of {repo}: {err:#}");
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// `query` without the `v` a version may be written with, which tags are read
/// without too.
fn bare_query(query: &str) -> &str {
    query
        .strip_prefix('v')
        .filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(query)
}

/// Tags to ask for one by one because the listing lacks them: the release in
/// use, and where the listing was cut short, each tag that would be `query` in
/// full. One of those being listed does not stop the others being asked for:
/// another may be newer than a cached list.
fn unlisted_tags(
    repo: &str,
    releases: &[github::ReleaseVersion],
    cut_short: bool,
    query: &str,
    in_use: Option<&str>,
) -> Vec<String> {
    let listed = |tag: &str| releases.iter().any(|r| r.tag_name == tag);
    let mut tags = Vec::new();
    if cut_short && query != "latest" {
        let name = repo.rsplit('/').next().unwrap_or(repo);
        let query = bare_query(query);
        let full = [
            query.to_string(),
            format!("v{query}"),
            format!("{name}@{query}"),
            format!("{repo}@{query}"),
        ];
        tags.extend(full.into_iter().filter(|tag| !listed(tag)));
    }
    if let Some(tag) = in_use
        && !listed(tag)
        && !tags.iter().any(|t| t == tag)
    {
        tags.push(tag.to_string());
    }
    tags
}

/// Add `release` to `releases`, listed newest first, if it is not there: one
/// older than the list reaches, or published since the list was cached. Its
/// date says where it goes.
fn list_release(releases: &mut Vec<github::ReleaseVersion>, release: github::ReleaseVersion) {
    if releases.iter().any(|r| r.tag_name == release.tag_name) {
        return;
    }
    let published = |r: &github::ReleaseVersion| {
        r.released_at
            .as_deref()
            .and_then(|date| date.parse::<Timestamp>().ok())
    };
    let at = match published(&release) {
        Some(date) => releases
            .iter()
            .position(|r| published(r).is_some_and(|other| other < date)),
        None => None,
    };
    releases.insert(at.unwrap_or(releases.len()), release);
}

/// Whether a release has anything mise could install from.
///
/// A release with nothing attached has no source at all: mise never falls back
/// to the forge's auto-generated source archives, so every asset-selection path
/// ends in "No matching asset found". Listing such a release advertises a
/// version that cannot be installed -- `mise install <tool>@<version>` fails
/// with that error rather than doing anything useful.
///
/// Deliberately *not* "has an asset for the current platform". That would make
/// the version list platform-dependent, which cross-platform lockfiles rely on
/// it not being. Emptiness gives the same answer on every host.
fn github_release_has_assets(release: &github::GithubRelease) -> bool {
    !release.assets.is_empty()
}

/// GitLab counterpart of [`github_release_has_assets`], keyed on `links`.
///
/// `assets.sources` is GitLab's auto-generated zip/tar.gz of the tag and is
/// always populated, so testing the whole `assets` struct would never exclude
/// anything. The install path reads `assets.links` exclusively.
fn gitlab_release_has_assets(release: &gitlab::GitlabRelease) -> bool {
    !release.assets.links.is_empty()
}

/// Forgejo counterpart of [`github_release_has_assets`].
fn forgejo_release_has_assets(release: &forgejo::ForgejoRelease) -> bool {
    !release.assets.is_empty()
}

#[async_trait]
impl Backend for UnifiedGitBackend {
    /// A release from another host, such as GitHub Enterprise, is not the
    /// public repository of the same name, so it is not looked up.
    async fn advisory_queries(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Vec<crate::audit::AdvisoryQuery> {
        let raw_opts = tv.request.options();
        let opts = self.options(&raw_opts);
        // A workflow run's version is not a released one.
        if opts.api_url() != self.default_api_url() || opts.workflow().is_some() {
            return vec![];
        }
        crate::audit::queries_for(&self.get_type(), &self.tool_name(), &tv.version)
    }

    async fn installed_advisory_queries(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
        options: &BTreeMap<String, String>,
    ) -> Vec<crate::audit::AdvisoryQuery> {
        let public = options
            .get("api_url")
            .is_none_or(|url| url == self.default_api_url());
        if !public || options.contains_key("workflow") {
            return vec![];
        }
        crate::audit::queries_for(&self.get_type(), &self.tool_name(), &tv.version)
    }

    fn version_order(&self, opts: &ToolVersionOptions) -> Result<VersionOrder> {
        VersionOrder::from_dated_options_or(
            opts,
            self.ba.registry_version_order().unwrap_or_default(),
        )
    }

    fn option_spec(&self) -> Option<crate::backend::OptionSpec> {
        Some(crate::backend::OptionSpec::with_platforms(
            if self.is_gitlab() {
                &["tool_gitlab_options", "tool_forge_options"]
            } else if self.is_forgejo() {
                &["tool_forgejo_options", "tool_forge_options"]
            } else {
                &["tool_github_options", "tool_forge_options"]
            },
            &["tool_forge_platforms"],
        ))
    }

    fn resolves_locked_url_from_checksum(&self) -> bool {
        true
    }

    fn locked_artifacts_error(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
        locked_platform: Option<&PlatformInfo>,
    ) -> Option<jdx_err::Report> {
        let patterns = self
            .options(&tv.request.options())
            .additional_asset_patterns_for_target(target);
        self.locked_additional_artifacts_incomplete(tv, target, &patterns, locked_platform)
            .then(|| {
                jdx_err::err!(
                    "No matching complete lockfile artifact list found for {} on platform {} (--locked mode)",
                    tv.style(),
                    target.to_key()
                )
            })
    }

    fn get_type(&self) -> BackendType {
        if self.is_gitlab() {
            BackendType::Gitlab
        } else if self.is_forgejo() {
            BackendType::Forgejo
        } else {
            BackendType::Github
        }
    }

    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    async fn is_install_satisfied(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        check_symlink: bool,
    ) -> Result<bool> {
        if !self.is_version_installed(config, tv, check_symlink) {
            return Ok(false);
        }
        let raw_opts = tv.request.options();
        let patterns = self
            .options(&raw_opts)
            .additional_asset_patterns_for_target(&PlatformTarget::from_current());
        Ok(self.additional_assets_install_state_matches(tv, &patterns)
            && self.recorded_install_options_match(tv))
    }

    async fn install_operation_count(&self, tv: &ToolVersion, _ctx: &InstallContext) -> usize {
        let raw_opts = tv.request.options();
        let opts = self.options(&raw_opts);
        3 + opts
            .additional_asset_patterns_for_target(&PlatformTarget::from_current())
            .len()
            * 3
    }

    async fn security_info(&self) -> Vec<SecurityFeature> {
        // Only report security features for GitHub (not GitLab yet)
        if self.is_gitlab() || self.is_forgejo() {
            return vec![];
        }

        let mut features = vec![];

        // Get the latest release to check for security assets
        let repo = self.ba.tool_name();
        let raw_opts = self.ba.opts();
        let opts = self.options(&raw_opts);
        // What releases publish says nothing about workflow artifacts.
        if opts.workflow().is_some() {
            return vec![];
        }
        let api_url = opts.api_url();

        // Same `require_assets` this backend's own listing asks for, so the two
        // share a cache entry instead of fetching the repository's releases
        // twice under different keys. `list_releases_from_url` would hardcode
        // `false` and split them. The flag comes from the backend arg rather
        // than the config, which is all this trait method is handed; a `url`
        // set only in config would still split, as it did before.
        let releases = github::list_releases_including_prereleases_from_url(
            api_url.as_str(),
            &repo,
            !opts.has_direct_url(),
        )
        .await
        .unwrap_or_default();

        // What `list_releases_from_url` used to answer: the newest release that
        // is not a prerelease.
        let latest_release = releases.iter().find(|r| !r.prerelease);

        // Check for checksum files in assets
        if let Some(release) = latest_release {
            let has_checksum = release.assets.iter().any(|a| {
                let name = a.name.to_lowercase();
                name.contains("sha256")
                    || name.contains("checksum")
                    || name.ends_with(".sha256")
                    || name.ends_with(".sha512")
            });
            if has_checksum {
                features.push(SecurityFeature::Checksum {
                    algorithm: Some("sha256".to_string()),
                });
            }
        }

        // Check for GitHub artifact Attestations (assets with .sigstore.json or .sigstore extension)
        if let Some(release) = latest_release {
            let has_attestations = release.assets.iter().any(|a| {
                let name = a.name.to_lowercase();
                name.ends_with(".sigstore.json") || name.ends_with(".sigstore")
            });
            if has_attestations {
                features.push(SecurityFeature::GithubAttestations {
                    signer_workflow: None,
                });
            }
        }

        // Check for SLSA provenance (intoto.jsonl files)
        if let Some(release) = latest_release {
            let has_slsa = release.assets.iter().any(|a| {
                let name = a.name.to_lowercase();
                name.contains(".intoto.jsonl")
                    || name.contains("provenance")
                    || name.ends_with(".attestation")
            });
            if has_slsa {
                features.push(SecurityFeature::Slsa { level: None });
            }
        }

        features
    }

    fn remote_version_listing_tool_option_keys(&self) -> &'static [&'static str] {
        &[
            "api_url",
            "version_prefix",
            "version_regex",
            "workflow",
            "branch",
            "artifact_version_regex",
        ]
    }

    /// The registry baseline is read straight off the registry entry, not
    /// reconstructed from the effective options' provenance.
    ///
    /// `options_from_sources` attributes whole *top-level* keys, so a local
    /// `[platforms]` table replaces the registry's table and takes the
    /// attribution with it: the registry's `platforms.<os>-<arch>.url` becomes
    /// unrecoverable. Paired with a local `platforms` table carrying no `url`,
    /// both sides would read `false`, no context would be produced, and a
    /// configuration that *must* filter asset-less releases would read the
    /// canonical unfiltered listing -- advertising versions whose install then
    /// fails, which is the failure this whole change exists to remove.
    ///
    /// [`BackendArg::registry_opts`] is the very layer `resolve_opts_with_layers`
    /// applies as [`crate::toolset::ToolOptionSource::Registry`], so it cannot
    /// lose the key. It also settles the mirror case: a local
    /// `platforms.<b>.url` replacing the registry's `platforms.<a>.url` matches
    /// the baseline and keeps the shared partition instead of being isolated
    /// for nothing.
    async fn remote_version_cache_context(&self, config: &Arc<Config>) -> Result<Option<String>> {
        let effective = config.get_tool_opts_with_overrides(&self.ba).await?;
        let registry_default = self.ba.registry_opts();
        Ok(direct_url_cache_context(
            self.options(&effective).has_direct_url(),
            self.options(&registry_default).has_direct_url(),
        ))
    }

    async fn _list_remote_versions(&self, config: &Arc<Config>) -> Result<Vec<VersionInfo>> {
        let repo = self.ba.tool_name();
        let id = self.ba.to_string();
        let raw_opts = config.get_tool_opts_with_overrides(&self.ba).await?;
        let opts = self.options(&raw_opts);
        let api_url = opts.api_url();
        let tags = opts.tag_filter()?;

        // A tool with a `url` option never selects an asset, so its releases
        // must not be judged on having one.
        let skip_asset_check = opts.has_direct_url();

        let web_url_base = self.web_url_base(&api_url, &repo);

        // Get releases with full metadata from GitHub, GitLab, or Forgejo
        let raw_versions: Vec<VersionInfo> = if let Some(source) = self.workflow_source(&opts)? {
            source.list_versions().await?
        } else if self.is_gitlab() {
            gitlab::list_releases_from_url(api_url.as_str(), &repo)
                .await?
                .into_iter()
                .filter(|r| tags.lists(&r.tag_name))
                .filter(|r| skip_asset_check || gitlab_release_has_assets(r))
                .map(|r| VersionInfo {
                    version: self.strip_version_prefix(&r.tag_name, &opts),
                    created_at: r.published_at().map(str::to_string),
                    release_url: Some(format!("{}/-/releases/{}", web_url_base, r.tag_name)),
                    ..Default::default()
                })
                .collect()
        } else if self.is_forgejo() {
            forgejo::list_releases_including_prereleases_from_url(
                api_url.as_str(),
                &repo,
                !skip_asset_check,
            )
            .await?
            .into_iter()
            .filter(|r| tags.lists(&r.tag_name))
            .filter(|r| skip_asset_check || forgejo_release_has_assets(r))
            .map(|r| VersionInfo {
                version: self.strip_version_prefix(&r.tag_name, &opts),
                created_at: Some(r.created_at),
                release_url: Some(format!("{}/releases/tag/{}", web_url_base, r.tag_name)),
                prerelease: Some(r.prerelease),
                ..Default::default()
            })
            .collect()
        } else {
            // Always fetch the pre-release superset and stamp `prerelease` on
            // each entry. The shared remote-versions cache stores the superset
            // so flipping the `prerelease` tool option (e.g. via a project
            // override) is correct without invalidating the cache; the read
            // path filters on `prerelease` according to the current opts.
            // Version-level data only: from mise-versions' whole list, one
            // request however many releases the repository has.
            github::list_release_versions(api_url.as_str(), &repo, !skip_asset_check)
                .await?
                .into_iter()
                .filter(|r| tags.lists(&r.tag_name))
                .filter(|r| skip_asset_check || r.has_assets)
                .map(|r| {
                    let created_at = r.released_at.clone();
                    VersionInfo {
                        version: self.strip_version_prefix(&r.tag_name, &opts),
                        created_at,
                        release_url: Some(format!("{}/releases/tag/{}", web_url_base, r.tag_name)),
                        prerelease: Some(r.prerelease),
                        ..Default::default()
                    }
                })
                .collect()
        };

        // Apply common validation and reverse order
        let versions = raw_versions
            .into_iter()
            .filter(|v| match v.version.parse::<ToolVersionType>() {
                Ok(ToolVersionType::Version(_)) => true,
                _ => {
                    warn!("Invalid version: {id}@{}", v.version);
                    false
                }
            })
            .rev()
            .collect();

        Ok(versions)
    }

    async fn latest_stable_version_info(
        &self,
        config: &Arc<Config>,
    ) -> jdx_err::Result<Option<VersionInfo>> {
        if Settings::get().offline() {
            trace!("Skipping latest stable version due to offline mode");
            return Ok(None);
        }

        let repo = self.ba.tool_name();
        let raw_opts = config.get_tool_opts_with_overrides(&self.ba).await?;
        let opts = self.options(&raw_opts);
        let api_url = opts.api_url();
        let tags = opts.tag_filter()?;

        // A workflow's runs have no shortcut: the newest one listed is the latest.
        if opts.workflow().is_some() {
            return Ok(None);
        }

        // When `prerelease = true`, skip the `/releases/latest` shortcut
        // (which returns whichever release the repo owner marked as "Latest",
        // defaulting to the newest non-prerelease). Returning `None` lets the
        // trait's `latest_version` fall through to `latest_version_for_query`,
        // which resolves against the full list — now including pre-releases.
        if self.include_prereleases(opts.raw()) {
            return Ok(None);
        }

        // The `/releases/latest` shortcut has to reject an asset-less release for
        // the same reason the full listing does, or `latest` would resolve to a
        // version the listing no longer offers and the install would fail with
        // "No matching asset found". Returning `None` falls through to
        // `latest_version_for_query`, which picks the newest listed version.
        let skip_asset_check = opts.has_direct_url();

        let latest_release = if self.is_gitlab() {
            // GitLab doesn't have a "latest" endpoint
            return Ok(None);
        } else if self.is_forgejo() {
            match forgejo::get_release_for_url(&api_url, &repo, "latest").await {
                Ok(r) if !skip_asset_check && !forgejo_release_has_assets(&r) => {
                    debug!("Latest Forgejo release for {repo} has no assets; using the listing");
                    return Ok(None);
                }
                Ok(r) => Some((r.tag_name, r.created_at, r.prerelease)),
                Err(e) => {
                    debug!("Failed to fetch latest Forgejo release for {repo}: {e}");
                    None
                }
            }
        } else {
            match self
                .get_github_release_for_url(&api_url, &repo, "latest")
                .await
            {
                Ok(r) if !skip_asset_check && !github_release_has_assets(&r) => {
                    debug!("Latest GitHub release for {repo} has no assets; using the listing");
                    return Ok(None);
                }
                Ok(r) => {
                    let released_at = r.released_at().to_string();
                    Some((r.tag_name, released_at, r.prerelease))
                }
                Err(e) => {
                    debug!("Failed to fetch latest GitHub release for {repo}: {e}");
                    None
                }
            }
        };

        let web_url_base = self.web_url_base(&api_url, &repo);
        Ok(latest_release.filter(|(tag, _, _)| tags.lists(tag)).map(
            |(tag, created_at, prerelease)| VersionInfo {
                version: self.strip_version_prefix(&tag, &opts),
                created_at: Some(created_at),
                prerelease: Some(prerelease),
                // Same URL the listing would give for this release. Without it
                // the shortcut answers about the newest release while knowing
                // less about it than the slower path does, and a caller reading
                // `release_url` gets nothing for exactly the release it is most
                // likely to be asked about. GitLab has already returned above,
                // so this is the GitHub/Forgejo tag form.
                release_url: Some(format!("{web_url_base}/releases/tag/{tag}")),
                ..Default::default()
            },
        ))
    }

    async fn resolve_exact_version(
        &self,
        config: &Arc<Config>,
        version: &str,
    ) -> jdx_err::Result<Option<String>> {
        if Settings::get().offline() || self.is_gitlab() || self.is_forgejo() {
            return Ok(None);
        }

        let repo = self.repo();
        let raw_opts = config.get_tool_opts_with_overrides(&self.ba).await?;
        let opts = self.options(&raw_opts);
        if opts.workflow().is_some() {
            return Ok(None);
        }
        let api_url = opts.api_url();
        let version_prefix = opts.version_prefix();
        let tags = opts.tag_filter()?;
        let listed_tag = self.listed_release_tag(&opts, version).await;

        match try_allowed_release_tags(
            version,
            version_prefix.as_deref(),
            Some(&repo),
            Some(&api_url),
            listed_tag.as_deref(),
            |tag| tags.allows(tag),
            |candidate| {
                let api_url = api_url.clone();
                let repo = repo.clone();
                async move {
                    github::get_release_for_url_with_versions_host(
                        &api_url, &repo, &candidate, true,
                    )
                    .await
                }
            },
        )
        .await
        {
            Ok(release) => Ok(Some(self.strip_version_prefix(&release.tag_name, &opts))),
            Err(e) => {
                debug!("Failed to resolve exact GitHub release for {repo}@{version}: {e}");
                Ok(None)
            }
        }
    }

    async fn install_version_(
        &self,
        ctx: &InstallContext,
        mut tv: ToolVersion,
    ) -> Result<ToolVersion> {
        let repo = self.repo();
        // the version's own request options: the config's are the first
        // entry's, which a later entry of the same tool must not inherit
        let raw_opts = tv.request.options();
        let opts = self.options(&raw_opts);
        let current_target = PlatformTarget::from_current();
        let additional_patterns = opts.additional_asset_patterns_for_target(&current_target);

        // Validate `matching_regex` up front, before the cached-URL branch below.
        // Reusing a cached lockfile URL skips binary selection (the path that
        // normally hard-errors on a bad pattern), so without this an invalid
        // regex would reach the provenance picker, return `None`, and silently
        // skip SLSA verification rather than failing closed.
        //
        // Skip this when `asset_pattern` is set: it supersedes `matching`/
        // `matching_regex` for both binary selection and provenance (see
        // `matching_for_provenance` and `resolve_*_asset_url_for_target`), so the
        // regex is never consulted and an invalid one is irrelevant. mise doesn't
        // hard-fail on options it won't act on — `url` short-circuits before
        // `asset_pattern` is ever templated (resolve_asset_url_for_target), an
        // ignored hook `shell` is dropped with a warning (src/hooks.rs), and
        // unknown tool-option keys are silently ignored. Validating here would be
        // the lone exception that rejects a superseded option.
        if opts
            .asset_pattern_for_target(&PlatformTarget::from_current())
            .is_none()
        {
            asset_matcher::validate_matching_regex(opts.matching_regex().as_deref())?;
        }
        // A locked URL below skips asset selection, where an invalid `libc` would fail.
        opts.libc()?;
        self.workflow_source(&opts)?;

        // Check if URL already exists in lockfile platforms first
        let platform_key = self.get_platform_key();
        // The lockfile records URLs without the login the configuration holds.
        let logins = ConfiguredLogins::new(&opts, &tv, &current_target);
        let asset = if let Some(existing_platform) = tv.lock_platforms.get(&platform_key)
            && existing_platform.url.is_some()
        {
            debug!(
                "Using existing URL from lockfile for platform {}: {}",
                platform_key,
                existing_platform.url.clone().unwrap_or_default()
            );
            logins.locked_primary(
                existing_platform.url.as_deref().unwrap_or_default(),
                existing_platform.url_api.as_deref().unwrap_or_default(),
            )
        } else {
            // Find the asset URL for this specific version
            self.resolve_asset_url(&tv, &opts, &repo).await?
        };

        let additional_assets = match tv.lock_platforms.get(&platform_key) {
            Some(platform)
                if self.additional_artifacts_match_patterns(
                    &tv,
                    &current_target,
                    &additional_patterns,
                    &platform.additional_artifacts,
                ) =>
            {
                platform
                    .additional_artifacts
                    .iter()
                    .map(|artifact| {
                        logins.locked_additional(
                            &artifact.url,
                            artifact.url_api.as_deref().unwrap_or_default(),
                        )
                    })
                    .collect()
            }
            locked_platform
                if ctx.locked
                    && self.locked_additional_artifacts_incomplete(
                        &tv,
                        &current_target,
                        &additional_patterns,
                        locked_platform,
                    ) =>
            {
                jdx_err::bail!(
                    "No matching complete lockfile artifact list found for {} on platform {} (--locked mode)",
                    tv.style(),
                    platform_key
                )
            }
            _ => {
                let mut assets = Vec::new();
                for pattern in &additional_patterns {
                    assets.push(
                        self.resolve_asset_url_for_target_with_pattern(
                            &tv,
                            &opts,
                            &repo,
                            &current_target,
                            Some(pattern),
                        )
                        .await?,
                    );
                }
                assets
            }
        };

        // Download and install
        self.download_and_install(ctx, &mut tv, &asset, &opts)
            .await?;
        for (index, asset) in additional_assets.iter().enumerate() {
            self.download_verify_and_install_additional_asset(ctx, &mut tv, asset, &opts, index)
                .await?;
        }
        if let Some(platform) = tv.lock_platforms.get_mut(&platform_key) {
            platform
                .additional_artifacts
                .truncate(additional_assets.len());
        }
        self.write_additional_assets_install_state(&tv, &additional_patterns)?;
        self.record_install_options(&tv)?;

        Ok(tv)
    }

    async fn list_bin_paths(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Result<Vec<std::path::PathBuf>> {
        let mise_bins_dir = tv.install_path().join(MISE_BINS_DIR);
        // An install made before `filter_bins` was set has no `.mise-bins`; it keeps its
        // normal bin paths until it is reinstalled, rather than losing the tool from PATH.
        if mise_bins_dir.is_dir() {
            return Ok(vec![tv.runtime_path().join(MISE_BINS_DIR)]);
        }

        Ok(self
            .discover_bin_paths(tv)?
            .into_iter()
            .map(|path| runtime_path_for_install_path(tv, path))
            .collect())
    }

    /// GitHub, GitLab and Forgejo: an install names each download after the
    /// last part of the URL mise.lock records, so `mise lock` can name it the
    /// same and unpack it the same.
    fn records_install_tree(&self, _tv: &ToolVersion) -> bool {
        true
    }

    fn unpack_artifacts(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
        artifacts: &[PathBuf],
        dest: &Path,
    ) -> Result<()> {
        let Some((main, additional)) = artifacts.split_first() else {
            bail!("mise.lock records no artifact");
        };
        let raw_opts = tv.request.options();
        let opts = self.options(&raw_opts);
        let mut tv = tv.clone();
        tv.install_path = Some(dest.to_path_buf());
        // The steps `download_and_install` and
        // `download_verify_and_install_additional_asset` take after their
        // downloads, in the same order.
        crate::backend::static_helpers::for_target(target, || {
            self.install_primary_artifact(&tv, main, &opts, target, None)?;
            if let Some(bins) = opts.filter_bins() {
                self.create_symlink_bin_dir(&tv, bins)?;
            }
            for artifact in additional {
                self.install_additional_artifact(dest, artifact, &opts, None)?;
                if let Some(bins) = opts.filter_bins() {
                    self.create_symlink_bin_dir(&tv, bins)?;
                }
            }
            jdx_err::Ok(())
        })
    }

    fn artifact_formats(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
        artifacts: &[PathBuf],
    ) -> Vec<file::ExtractionFormat> {
        let raw_opts = tv.request.options();
        let opts = self.options(&raw_opts);
        let opts = opts.raw().literal();
        crate::backend::static_helpers::for_target(target, || {
            artifacts
                .iter()
                .enumerate()
                .map(|(index, path)| match index {
                    // The main artifact, as `install_artifact` reads it.
                    0 => crate::backend::static_helpers::artifact_format(&opts, path),
                    // As `install_additional_archive` reads them.
                    _ => file::ExtractionFormat::from_file_name(
                        &path.file_name().unwrap_or_default().to_string_lossy(),
                    ),
                })
                .collect()
        })
    }

    fn resolve_lockfile_options(
        &self,
        request: &ToolRequest,
        target: &PlatformTarget,
    ) -> Result<BTreeMap<String, String>> {
        let raw_opts = request.options();
        let opts = self.options(&raw_opts);
        // Fail here rather than drop the option: an entry locked without `libc` would
        // otherwise still match, and the install would reuse its URL.
        opts.libc()?;
        opts.attestations_since()?;
        self.workflow_source(&opts)?;
        Ok(opts.lockfile_options(target))
    }

    /// Resolve platform-specific lock information for cross-platform lockfile generation.
    /// This fetches release asset metadata including SHA256 digests from GitHub/GitLab API.
    async fn resolve_lock_info(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        let repo = self.repo();
        let raw_opts = tv.request.options();
        let opts = self.options(&raw_opts);

        // Fail closed on an invalid `matching_regex` instead of writing an empty
        // entry. The `Err` arm below intentionally swallows resolution failures so a
        // platform with no matching asset is skipped rather than failing the whole
        // (best-effort) lock — but `resolve_asset_url_for_target` returns the same
        // `Err` for an invalid regex, which would then be caught and written as a
        // url-less `PlatformInfo::default()`. Returning `Err` here makes the lock
        // orchestration skip the platform (no entry written) instead. Gated on the
        // same `asset_pattern` precedence as everywhere else, so an ignored regex is
        // never validated.
        if opts.asset_pattern_for_target(target).is_none() {
            asset_matcher::validate_matching_regex(opts.matching_regex().as_deref())?;
        }

        // The logins a locked install of the entry puts back on its URLs.
        let logins = ConfiguredLogins::new(&opts, tv, target);

        // Resolve asset for the target platform
        let asset = self
            .resolve_asset_url_for_target(tv, &opts, &repo, target)
            .await;

        match asset {
            Ok(asset) => {
                // From here on, the asset a locked install of this entry downloads.
                let (mut asset, probed) = locked_lock_asset(asset, &logins, true, |url| {
                    self.forge_headers(url, &opts.api_url())
                })
                .await?;
                let primary_explicit_pattern = opts.asset_pattern_for_target(target).is_some();
                // Detect provenance availability from release assets and attestation API
                // A required provenance is recorded without asking anyone;
                // the lock-time verification below still has to pass.
                let required = self.required_provenance(tv, &opts)?;
                let mut provenance = if let Some(required) = required.clone() {
                    Some(required)
                } else if !self.is_gitlab() && !self.is_forgejo() {
                    self.detect_provenance_type(tv, &opts, &asset, target, primary_explicit_pattern)
                        .await?
                } else {
                    None
                };
                // Every recorded provenance claim must be verified, including
                // artifacts for platforms other than the host running mise lock.
                // That downloads the artifact and checks its digest.
                let primary_downloaded = probed || provenance.is_some();
                if provenance.is_some() {
                    match self
                        .verify_provenance_at_lock_time(
                            tv,
                            &opts,
                            &mut asset,
                            target,
                            AssetVerification::primary(primary_explicit_pattern),
                        )
                        .await
                    {
                        Ok(verified) => {
                            provenance = verified;
                        }
                        Err(e) => {
                            return Err(e.wrap_err("lock-time provenance verification failed"));
                        }
                    }
                }
                ensure_required_provenance(tv, required.as_ref(), provenance.as_ref())?;
                let mut additional_artifacts = Vec::new();
                for pattern in opts.additional_asset_patterns_for_target(target) {
                    let additional = self
                        .resolve_asset_url_for_target_with_pattern(
                            tv,
                            &opts,
                            &repo,
                            target,
                            Some(&pattern),
                        )
                        .await?;
                    let (mut additional, probed) =
                        locked_lock_asset(additional, &logins, false, |url| {
                            self.forge_headers(url, &opts.api_url())
                        })
                        .await?;
                    // A requirement covers every asset of the release.
                    let mut additional_provenance = if let Some(required) = required.clone() {
                        Some(required)
                    } else if !self.is_gitlab() && !self.is_forgejo() {
                        self.detect_provenance_type(tv, &opts, &additional, target, true)
                            .await?
                    } else {
                        None
                    };
                    let additional_downloaded = probed || additional_provenance.is_some();
                    if additional_provenance.is_some() {
                        additional_provenance = self
                            .verify_provenance_at_lock_time(
                                tv,
                                &opts,
                                &mut additional,
                                target,
                                AssetVerification::ADDITIONAL,
                            )
                            .await?;
                    }
                    ensure_required_provenance(
                        tv,
                        required.as_ref(),
                        additional_provenance.as_ref(),
                    )?;
                    let checksum_source = locked_digest_source(&additional, additional_downloaded);
                    let (url, url_api, checksum) =
                        lock_urls_of(&additional, |url| self.forge_headers(url, &opts.api_url()))
                            .await?;
                    let (download_url, download_url_api, download_headers) =
                        self.lock_download(&additional, &opts.api_url())?;
                    additional_artifacts.push(ArtifactInfo {
                        checksum_source,
                        checksum,
                        url,
                        url_api,
                        download_headers,
                        download_url,
                        download_url_api,
                        provenance: additional_provenance,
                        ..Default::default()
                    });
                }

                let checksum_source = locked_digest_source(&asset, primary_downloaded);
                let (url, url_api, checksum) =
                    lock_urls_of(&asset, |url| self.forge_headers(url, &opts.api_url())).await?;
                // Where `mise lock` downloads the asset again to complete its
                // checksum or check a replaced md5 or sha1 pin: where a locked
                // install of this entry downloads it, with the same login and
                // forge token.
                let (download_url, download_url_api, download_headers) =
                    self.lock_download(&asset, &opts.api_url())?;
                Ok(PlatformInfo {
                    download_url,
                    download_url_api,
                    download_headers,
                    checksum_source,
                    url: Some(url),
                    url_api,
                    checksum,
                    provenance,
                    github_attestations: None,
                    additional_artifacts,
                    ..Default::default()
                })
            }
            Err(e) => {
                // An unsupported target is reported to the lock command as such.
                let unsupported = matches!(
                    e.downcast_ref::<crate::errors::Error>(),
                    Some(crate::errors::Error::UnsupportedTarget(_))
                );
                if unsupported || Settings::get().generate_lockfiles() {
                    return Err(e);
                }
                debug!(
                    "Failed to resolve asset for {} on {}: {}",
                    self.ba.full(),
                    target.to_key(),
                    e
                );
                Ok(PlatformInfo::default())
            }
        }
    }
}

impl UnifiedGitBackend {
    pub(crate) fn from_arg(ba: BackendArg) -> Self {
        Self { ba: Arc::new(ba) }
    }

    /// The headers a download from `url` sends: the forge token configured for
    /// the server of `api_url`, when `url` is on it.
    fn forge_headers(&self, url: &str, api_url: &str) -> Result<reqwest::header::HeaderMap> {
        forge_headers(&self.ba.backend_type(), url, api_url)
    }

    /// Where `mise lock` downloads `locked`, the asset a locked install
    /// downloads (see [`locked_lock_asset`]), to complete its
    /// checksum or check a replaced md5 or sha1 pin: the entry's
    /// `download_url` and `download_url_api` ([`lock_download_urls`]) and, as
    /// `download_headers`, the forge headers the install sends there. A
    /// private repository's API asset endpoint needs that token.
    fn lock_download(&self, locked: &ReleaseAsset, api_url: &str) -> Result<LockDownload> {
        let (download_url, download_url_api) = lock_download_urls(locked);
        // A workflow artifact is downloaded from an API URL alone.
        let url_api = if workflow::is_artifact_url(&locked.url) {
            &locked.url
        } else {
            &locked.url_api
        };
        let headers = if url_api.is_empty() {
            None
        } else {
            Some(crate::lockfile::DownloadHeaders::Client(
                self.forge_headers(url_api, api_url)?,
            ))
        };
        Ok((download_url, download_url_api, headers))
    }

    fn options<'a>(&self, raw: &'a ToolVersionOptions) -> GitBackendOptions<'a> {
        GitBackendOptions::new(raw, self.default_api_url())
    }

    fn default_api_url(&self) -> &'static str {
        if self.is_gitlab() {
            DEFAULT_GITLAB_API_BASE_URL
        } else if self.is_forgejo() {
            DEFAULT_FORGEJO_API_BASE_URL
        } else {
            DEFAULT_GITHUB_API_BASE_URL
        }
    }

    /// The provenance required for `tv`'s assets: GitHub attestations, from the
    /// version the mise registry or the tool's `attestations_since` option says
    /// publishes them. Without this, "no attestations" (from mise-versions, or
    /// a lockfile written after it) just skips verification. Off whenever the
    /// user has turned GitHub attestations off. The option can add to the
    /// registry's requirement but never lift it.
    fn required_provenance(
        &self,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
    ) -> Result<Option<ProvenanceType>> {
        let since = opts.attestations_since()?;
        let settings = Settings::get();
        if self.is_gitlab()
            || self.is_forgejo()
            || !settings.github_attestations
            || !settings.github.github_attestations
            || !opts.github_attestations()
        {
            return Ok(None);
        }
        // The requested version counts as well as the resolved one, as for the
        // registry's requirement.
        let configured = since.is_some_and(|since| {
            [tv.version.clone(), tv.request.version()]
                .iter()
                .any(|version| crate::registry::version_requires_attestations(&since, version))
        });
        let api_url = opts.api_url();
        if !attestations_supported(&api_url) {
            // The registry describes releases on github.com, but the option was
            // set for this tool: refuse rather than install unchecked.
            if configured {
                return Err(jdx_err::err!(
                    "attestations_since requires GitHub artifact attestations for {tv} but the \
                     configured api_url ({api_url}) does not serve attestations. Remove \
                     attestations_since or the custom api_url."
                ));
            }
            return Ok(None);
        }
        let required = configured
            || crate::registry::tool_version_requires_github_attestations(
                &self.ba.full_without_opts(),
                tv,
            );
        Ok(required.then_some(ProvenanceType::GithubAttestations))
    }

    /// Whether `--locked` refuses the additional artifacts the lockfile
    /// records for `target`: they must be one complete entry per configured
    /// pattern, each with a URL that matches it.
    fn locked_additional_artifacts_incomplete(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
        patterns: &[String],
        locked_platform: Option<&PlatformInfo>,
    ) -> bool {
        let artifacts = locked_platform.map_or(&[][..], |p| &p.additional_artifacts[..]);
        if self.additional_artifacts_match_patterns(tv, target, patterns, artifacts) {
            return false;
        }
        // A lockfile that is not trusted loses its artifact URLs but keeps the
        // checksums (see `Lockfile::drop_what_needs_trust`). The main asset is
        // then resolved from the release, and so are the extra ones, each still
        // verified against the checksum kept at its position.
        let urls_dropped = !artifacts.is_empty()
            && artifacts.len() == patterns.len()
            && artifacts
                .iter()
                .all(|a| a.url.is_empty() && a.checksum.is_some());
        (!patterns.is_empty() || !artifacts.is_empty()) && !urls_dropped
    }

    fn additional_artifacts_match_patterns(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
        patterns: &[String],
        artifacts: &[ArtifactInfo],
    ) -> bool {
        artifacts.len() == patterns.len()
            && artifacts.iter().zip(patterns).all(|(artifact, pattern)| {
                if artifact.url.is_empty() {
                    return false;
                }
                let name = get_filename_from_url(&artifact.url);
                let pattern = template_string_for_target(pattern, tv, target);
                self.pick_by_pattern([name], &pattern, String::as_str)
                    .is_some()
            })
    }

    fn additional_assets_install_state_matches(
        &self,
        tv: &ToolVersion,
        patterns: &[String],
    ) -> bool {
        let state_path = tv.install_path().join(ADDITIONAL_ASSETS_STATE_FILENAME);
        if !state_path.exists() {
            return patterns.is_empty();
        }
        file::read_to_string(&state_path)
            .ok()
            .and_then(|body| toml::from_str::<AdditionalAssetsInstallState>(&body).ok())
            .is_some_and(|state| state.patterns == patterns)
    }

    fn write_additional_assets_install_state(
        &self,
        tv: &ToolVersion,
        patterns: &[String],
    ) -> Result<()> {
        let state_path = tv.install_path().join(ADDITIONAL_ASSETS_STATE_FILENAME);
        if patterns.is_empty() {
            if state_path.exists() {
                file::remove_file(state_path)?;
            }
            return Ok(());
        }
        let state = AdditionalAssetsInstallState {
            patterns: patterns.to_vec(),
        };
        file::write(state_path, toml::to_string(&state)?)
    }

    /// Whether the install at `tv`'s path was made with the options `tv` asks for, as far as
    /// is known.
    fn recorded_install_options_match(&self, tv: &ToolVersion) -> bool {
        let install_path = tv.install_path();
        let record_path = install_path.join(INSTALL_OPTIONS_FILENAME);
        if !record_path.exists() {
            return true;
        }
        // Several stubs can run binaries of one install, each with its own `bin`.
        if matches!(tv.request.source(), ToolSource::ToolStub(_)) {
            return true;
        }
        // The identity layout already chose the directory by its options.
        if crate::install_layout::resolver::is_complete(&install_path) {
            return true;
        }
        let options = tv.request.options();
        let options = self.options(&options);
        // `mise x tool@1.0` where no config sets options for the tool asks for the version,
        // not for an install without options.
        if matches!(
            tv.request.source(),
            ToolSource::Argument | ToolSource::Environment(..)
        ) && !self
            .options(&tv.request.chosen_options())
            .ask_for_install(&options)
        {
            return true;
        }
        let expected = options.install_options();
        file::read_to_string(&record_path)
            .ok()
            .and_then(|body| toml::from_str::<InstallOptionsRecord>(&body).ok())
            .is_some_and(|record| record.options == expected)
    }

    fn record_install_options(&self, tv: &ToolVersion) -> Result<()> {
        // A stub's options are not compared, and must not make a config that names the same
        // version replace the install the stub runs.
        if matches!(tv.request.source(), ToolSource::ToolStub(_)) {
            return Ok(());
        }
        let record = InstallOptionsRecord {
            options: self.options(&tv.request.options()).install_options(),
        };
        file::write(
            tv.install_path().join(INSTALL_OPTIONS_FILENAME),
            toml::to_string(&record)?,
        )
    }

    async fn get_github_release_for_url(
        &self,
        api_url: &str,
        repo: &str,
        tag: &str,
    ) -> Result<github::GithubRelease> {
        github::get_release_for_url_with_versions_host(api_url, repo, tag, true).await
    }

    /// The release provenance for an asset lives on: the one the asset was
    /// picked from, or for an asset reused from a lockfile, the one its
    /// download URL names.
    ///
    /// Never the tag remembered for the version (`RESOLVED_TAGS`): `mise lock`
    /// selects assets for several platforms at once, and an install resolves
    /// its additional assets before the main one, so where two tags spell one
    /// version (`1.2.3`, `v1.2.3`) with different assets, the remembered tag
    /// can be the other release. An asset whose release can't be named either
    /// way is looked up without that memory, preferring the release that
    /// holds it.
    async fn release_for_asset(
        &self,
        api_url: &str,
        repo: &str,
        version: &str,
        opts: &GitBackendOptions<'_>,
        asset: &ReleaseAsset,
    ) -> Result<github::GithubRelease> {
        let tag = asset.release_tag.clone().or_else(|| {
            crate::backend::release_tag_from_download_url(
                &asset.url,
                &self.web_url_base(api_url, repo),
            )
        });
        if let Some(tag) = tag {
            return github::get_release_for_url_with_versions_host(api_url, repo, &tag, true).await;
        }
        let tags = opts.tag_filter()?;
        let mut first_release = None;
        let mut not_found = None;
        for candidate in tag_candidates(version, opts.version_prefix().as_deref(), Some(repo))
            .into_iter()
            .filter(|candidate| tags.allows(candidate))
        {
            match github::get_release_for_url_with_versions_host(api_url, repo, &candidate, true)
                .await
            {
                Ok(release) if release.assets.iter().any(|a| a.name == asset.name) => {
                    return Ok(release);
                }
                Ok(release) => {
                    first_release.get_or_insert(release);
                }
                Err(e) if e.is_not_found() => not_found = Some(e),
                Err(e) => return first_release.ok_or(e),
            }
        }
        first_release.ok_or_else(|| {
            not_found.unwrap_or_else(|| jdx_err::err!("No matching release found for {version}"))
        })
    }

    /// Detect what provenance type is available for a release by checking its assets
    /// and querying the GitHub attestation API.
    async fn detect_provenance_type(
        &self,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
        asset: &ReleaseAsset,
        target: &PlatformTarget,
        explicit_pattern: bool,
    ) -> Result<Option<ProvenanceType>> {
        let repo = self.repo();
        let api_url = opts.api_url();
        let settings = Settings::get();
        let version = &tv.version;

        let signer_pinned = settings.slsa && settings.github.slsa && opts.slsa_signer().is_some();
        let release = if opts.is_workflow_artifact(asset) {
            // A workflow artifact is in no release, but can have attestations.
            Ok(None)
        } else {
            self.release_for_asset(&api_url, &repo, version, opts, asset)
                .await
                .map(Some)
        };
        let release = match release {
            Ok(release) => release,
            // A tool that names its SLSA signer keeps that requirement when the
            // release can't be looked up (a direct `url` skips the lookup during
            // asset selection): lock-time verification then has to succeed, instead
            // of a checksum-only entry that later installs would trust.
            Err(e) if signer_pinned => {
                debug!("release lookup failed for {tv}, still requiring SLSA provenance: {e}");
                return Ok(Some(ProvenanceType::Slsa { url: None }));
            }
            Err(_) => return Ok(None),
        };

        // Check github-attestations first (higher priority, matching install verification order)
        // Uses the asset digest from the GitHub API to query attestations without downloading
        if settings.github_attestations
            && settings.github.github_attestations
            && opts.github_attestations()
            && attestations_supported(&api_url)
            && let Some(digest) = asset.digest.as_deref()
        {
            let parts: Vec<&str> = repo.split('/').collect();
            if parts.len() == 2 {
                let (owner, repo_name) = (parts[0], parts[1]);
                match crate::github::sigstore::detect_attestations(
                    owner, repo_name, &api_url, digest, true,
                )
                .await
                {
                    Ok(true) => return Ok(Some(ProvenanceType::GithubAttestations)),
                    Ok(false) => {}
                    Err(crate::github::sigstore::DetectError::SourceCreation(e)) => {
                        if !settings.provenance_api_failures_fatal
                            && crate::github::sigstore::is_api_failure(&e)
                        {
                            warn!(
                                "failed to create GitHub attestation source for {owner}/{repo_name}, skipping attestation provenance: {e}"
                            );
                        } else {
                            return Err(jdx_err::err!(
                                "failed to create GitHub attestation source for {owner}/{repo_name}: {e}"
                            ));
                        }
                    }
                    Err(crate::github::sigstore::DetectError::Fetch(e)) => {
                        if !settings.provenance_api_failures_fatal
                            && crate::github::sigstore::is_api_failure(&e)
                        {
                            warn!(
                                "GitHub attestation API query failed for {owner}/{repo_name}, skipping attestation provenance: {e}"
                            );
                        } else {
                            return Err(jdx_err::err!(
                                "GitHub attestation API query failed for {owner}/{repo_name}: {e}"
                            ));
                        }
                    }
                }
            }
        }

        // Check for SLSA provenance from release assets using the same platform-aware
        // picker as install-time verification. This ensures we only record SLSA provenance
        // when a matching provenance file exists for the target platform.
        if signer_pinned && let Some(release) = release {
            let asset_names: Vec<String> = release.assets.iter().map(|a| a.name.clone()).collect();
            // Narrow provenance the same way the binary is narrowed, so a
            // multi-binary release's per-binary provenance files don't
            // cross-verify the wrong digest. Suppressed when `asset_pattern` is
            // set (it selects the binary, ignoring `matching`).
            let (matching, matching_regex) = opts.matching_for_provenance(target, explicit_pattern);
            let picker = AssetPicker::with_libc(
                target.os_name().to_string(),
                target.arch_name().to_string(),
                opts.libc_for_provenance(
                    target,
                    explicit_pattern,
                    &asset.name,
                    &self.preferred_asset_name(),
                )?,
            )
            .with_preferred_name(self.preferred_asset_name())
            .with_matching(matching.unwrap_or_default())
            .with_matching_regex(matching_regex.unwrap_or_default());
            if let Some(provenance_name) = pick_slsa_provenance(&picker, &asset_names, &asset.name)
            {
                let url = release
                    .assets
                    .iter()
                    .find(|a| a.name == provenance_name)
                    .map(|a| a.browser_download_url.clone());
                return Ok(Some(ProvenanceType::Slsa { url }));
            }
            // The tool names its signer, so a release without provenance must not be
            // locked on its checksum alone (a later install would trust that entry).
            // Let lock-time verification decide: it still accepts GitHub attestations
            // the digest lookup above could not see, and refuses everything else.
            return Ok(Some(ProvenanceType::Slsa { url: None }));
        }

        Ok(None)
    }

    /// Verify provenance at lock time by downloading the artifact to a temp directory
    /// and running cryptographic verification. Only called for the current platform
    /// during `mise lock`.
    async fn verify_provenance_at_lock_time(
        &self,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
        asset: &mut ReleaseAsset,
        target: &PlatformTarget,
        verification: AssetVerification,
    ) -> Result<Option<ProvenanceType>> {
        let repo = self.repo();
        let api_url = opts.api_url();
        let tmp_dir = super::lock_scratch::download_dir()?;
        let filename = get_filename_from_url(&asset.url);
        let artifact_path = tmp_dir.path().join(&filename);

        info!(
            "downloading artifact for lock-time provenance verification: {}",
            filename
        );

        let (download_url, headers) =
            asset_download(asset, |url| self.forge_headers(url, &api_url)).await?;
        HTTP.download_file_with_headers(&download_url, &artifact_path, &headers, None)
            .await
            .map_err(|err| explain_download_error(err, asset, opts))?;

        if let Some((algorithm, expected)) = asset
            .digest
            .as_deref()
            .and_then(|digest| digest.split_once(':'))
        {
            crate::hash::ensure_checksum(&artifact_path, expected, None, algorithm)?;
        }
        asset.digest = Some(format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&artifact_path, None)?
        ));

        let settings = Settings::get();

        // Try GitHub artifact attestations first (highest priority)
        if settings.github_attestations
            && settings.github.github_attestations
            && opts.github_attestations()
            && attestations_supported(&api_url)
        {
            let parts: Vec<&str> = repo.split('/').collect();
            if parts.len() == 2 {
                let (owner, repo_name) = (parts[0], parts[1]);
                let tags = self.attestation_tags(tv, opts, &api_url, asset, target);
                let mut verified = Err(crate::github::sigstore::AttestationError::NoAttestations);
                for file in &attested_files(&artifact_path, opts, asset)?.files {
                    verified = crate::github::sigstore::verify_attestation(
                        file,
                        owner,
                        repo_name,
                        &tags,
                        None,
                        Some(&api_url),
                        true,
                    )
                    .await;
                    if !matches!(
                        verified,
                        Err(crate::github::sigstore::AttestationError::NoAttestations)
                    ) {
                        break;
                    }
                }
                match verified {
                    Ok(true) => {
                        debug!("lock-time GitHub attestations verified for {}", repo);
                        return Ok(Some(ProvenanceType::GithubAttestations));
                    }
                    Ok(false) => {
                        return Err(jdx_err::err!(
                            "GitHub artifact attestations verification returned false"
                        ));
                    }
                    Err(crate::github::sigstore::AttestationError::NoAttestations) => {
                        debug!("no GitHub attestations found at lock time, trying SLSA");
                    }
                    Err(e) => {
                        return Err(jdx_err::err!(
                            "GitHub artifact attestations verification failed: {e}"
                        ));
                    }
                }
            }
        }

        // Fall back to SLSA provenance
        if settings.slsa
            && settings.github.slsa
            && let Some((identity, issuer)) = opts.slsa_signer_for(tv)
        {
            let version = &tv.version;
            let release = self
                .release_for_asset(&api_url, &repo, version, opts, asset)
                .await?;
            let signer = crate::github::sigstore::SlsaSignerIdentity {
                identity: &identity,
                issuer: &issuer,
                source_repository: Some(&repo),
                source_tag: self.slsa_source_tag(tv, opts, &release),
            };

            let asset_names: Vec<String> = release.assets.iter().map(|a| a.name.clone()).collect();
            // Keep provenance aligned with the matching-selected binary, unless
            // `asset_pattern` is set (it selects the binary, ignoring `matching`).
            let (matching, matching_regex) =
                opts.matching_for_provenance(target, verification.explicit_pattern);
            let picker = AssetPicker::with_libc(
                target.os_name().to_string(),
                target.arch_name().to_string(),
                opts.libc_for_provenance(
                    target,
                    verification.explicit_pattern,
                    &asset.name,
                    &self.preferred_asset_name(),
                )?,
            )
            .with_preferred_name(self.preferred_asset_name())
            .with_matching(matching.unwrap_or_default())
            .with_matching_regex(matching_regex.unwrap_or_default());

            if let Some(provenance_name) = pick_slsa_provenance(&picker, &asset_names, &asset.name)
            {
                let provenance_asset = release
                    .assets
                    .iter()
                    .find(|a| a.name == provenance_name)
                    .expect("provenance asset should exist since we found its name");

                // Under a fixed name in a directory of its own: the release chooses the
                // asset's name, which may equal the artifact's or climb out with `..`.
                let provenance_dir = tempfile::tempdir_in(tmp_dir.path())?;
                let provenance_path = provenance_dir.path().join("provenance");
                HTTP.download_file(
                    &provenance_asset.browser_download_url,
                    &provenance_path,
                    None,
                )
                .await?;

                let provenance_url = provenance_asset.browser_download_url.clone();
                match crate::github::sigstore::verify_slsa_provenance(
                    &artifact_path,
                    &provenance_path,
                    1u8,
                    signer,
                )
                .await
                {
                    Ok(true) => {
                        debug!("lock-time SLSA provenance verified for {}", repo);
                        return Ok(Some(ProvenanceType::Slsa {
                            url: Some(provenance_url),
                        }));
                    }
                    Ok(false) => {
                        return Err(jdx_err::err!("SLSA provenance verification failed"));
                    }
                    Err(e) => {
                        if crate::github::sigstore::is_slsa_subject_mismatch(&e) {
                            debug!(
                                "lock-time SLSA provenance did not cover downloaded artifact for {}; trying archive content subjects: {e}",
                                repo
                            );
                            match self
                                .try_verify_slsa_archive_contents(
                                    tv,
                                    &artifact_path,
                                    &provenance_path,
                                    verification.additional_overlay,
                                    signer,
                                )
                                .await
                            {
                                Ok(true) => {
                                    debug!(
                                        "lock-time SLSA provenance verified archive contents for {}",
                                        repo
                                    );
                                    return Ok(Some(ProvenanceType::Slsa {
                                        url: Some(provenance_url),
                                    }));
                                }
                                Ok(false) => {
                                    return Err(jdx_err::err!(
                                        "SLSA archive content verification failed"
                                    ));
                                }
                                Err(content_err) => {
                                    return Err(jdx_err::err!(
                                        "SLSA archive content verification error: {content_err}"
                                    ));
                                }
                            }
                        } else if is_slsa_format_issue(&e) {
                            debug!("SLSA provenance file not in verifiable format: {e}");
                        } else {
                            return Err(jdx_err::err!("SLSA verification error: {e}"));
                        }
                    }
                }
            }
        }

        if settings.slsa && settings.github.slsa && opts.slsa_signer().is_some() {
            return Err(slsa_provenance_missing_error(tv, &asset.name));
        }
        Err(jdx_err::err!(
            "provenance was detected but could not be verified at lock time"
        ))
    }

    fn is_gitlab(&self) -> bool {
        self.ba.backend_type() == BackendType::Gitlab
    }

    fn is_forgejo(&self) -> bool {
        self.ba.backend_type() == BackendType::Forgejo
    }

    /// Web URL for the repository, derived from the API URL so an enterprise
    /// host resolves to its own front end rather than the public one.
    ///
    /// Shared by the version listing and the stable-latest shortcut, which have
    /// to agree: a release reached through one and then described by the other
    /// would otherwise be handed two different URLs.
    ///
    /// A login in `api_url` (`https://user:token@host/api/v3`) authenticates
    /// the API requests and is not part of the web URL, which is printed as
    /// `release_url` and stored in the version cache.
    fn web_url_base(&self, api_url: &str, repo: &str) -> String {
        let api_url = mise_util::redactions::strip_credentials_in_value(api_url);
        let api_url = api_url.as_ref();
        if self.is_gitlab() {
            if api_url == DEFAULT_GITLAB_API_BASE_URL {
                format!("https://gitlab.com/{repo}")
            } else {
                // Enterprise GitLab - derive web URL from API URL
                let web_url = api_url.replace("/api/v4", "");
                format!("{web_url}/{repo}")
            }
        } else if self.is_forgejo() {
            if api_url == DEFAULT_FORGEJO_API_BASE_URL {
                format!("https://codeberg.org/{repo}")
            } else {
                // Enterprise Forgejo - derive web URL from API URL
                let web_url = api_url.replace("/api/v1", "");
                format!("{web_url}/{repo}")
            }
        } else if api_url == DEFAULT_GITHUB_API_BASE_URL {
            format!("https://github.com/{repo}")
        } else {
            // Enterprise GitHub - derive web URL from API URL
            let web_url = api_url.replace("/api/v3", "").replace("api.", "");
            format!("{web_url}/{repo}")
        }
    }

    fn repo(&self) -> String {
        // Use tool_name() method to properly resolve aliases
        // This ensures that when an alias like "test-edit = github:microsoft/edit" is used,
        // the repository name is correctly extracted as "microsoft/edit"
        self.ba.tool_name()
    }

    /// The tag the versions host's list records for `version`, tried before
    /// any guessed spelling: `cli-2.6.0` is not `vcli-2.6.0`, and `6.6.2` is
    /// not `v6.6.2`. Accepted only when these options list the tag as
    /// `version`, which is how `_list_remote_versions` names its releases.
    async fn listed_release_tag(
        &self,
        opts: &GitBackendOptions<'_>,
        version: &str,
    ) -> Option<String> {
        if self.is_gitlab() || self.is_forgejo() {
            return None;
        }
        let config = Config::get().await.ok()?;
        let url = self.listed_release_url(&config, version).await?;
        let web_url_base = self.web_url_base(&opts.api_url(), &self.repo());
        let tag = crate::backend::release_tag_from_url(&url, &web_url_base)?;
        let listed = opts.tag_filter().ok()?.lists(&tag);
        (listed && self.strip_version_prefix(&tag, opts) == version).then_some(tag)
    }

    fn preferred_asset_name(&self) -> String {
        self.repo()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string()
    }

    // Helper to format asset names for error messages
    fn format_asset_list<'a, I>(assets: I) -> String
    where
        I: Iterator<Item = &'a String>,
    {
        assets.cloned().collect::<Vec<_>>().join(", ")
    }

    /// Downloads and installs the asset
    async fn download_and_install(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
        asset: &ReleaseAsset,
        opts: &GitBackendOptions<'_>,
    ) -> Result<()> {
        let filename = asset.name.clone();
        ensure_plain_asset_name(&filename)?;
        let file_path = tv.download_path().join(&filename);

        // Store the asset URL and digest (if available) in the tool version
        let platform_key = self.get_platform_key();
        let lockfile_has_checksum = tv
            .lock_platforms
            .get(&platform_key)
            .is_some_and(|p| p.checksum.is_some());
        // Whether that checksum stands for a download that was verified. The one a
        // lockfile that is not trusted keeps has no URL until the asset is recorded
        // below: it pins the bytes and replaces no check.
        let lockfile_vouches = tv
            .lock_platforms
            .get(&platform_key)
            .is_some_and(PlatformInfo::has_vouched_checksum);
        // Read before the asset's digest is recorded below.
        let pinned = pinned_checksum(tv, &platform_key, opts.raw());
        let platform_info = tv.lock_platforms.entry(platform_key).or_default();
        let pinned = record_release_asset(platform_info, asset, pinned);

        let (url, headers) =
            asset_download(asset, |url| self.forge_headers(url, &opts.api_url())).await?;

        ctx.pr.set_message(format!("download {filename}"));
        HTTP.download_file_linked(
            &url,
            &file_path,
            &headers,
            pinned.as_deref(),
            Some(ctx.pr.as_ref()),
        )
        .await
        .map_err(|err| explain_download_error(err, asset, opts))?;

        // Verify and install
        ctx.pr.next_operation();
        // Keep this unconditional: verify_artifact checks the `checksum` and
        // `size` options independently, so gating it on one skips the other.
        verify_artifact(tv, &file_path, opts.raw(), Some(ctx.pr.as_ref()))?;

        // Check before verify_checksum, which may generate a new checksum from the
        // downloaded file. Reuse non-SLSA provenance only when the lockfile had
        // integrity data before this install; SLSA checks the current signer.
        let platform_key = self.get_platform_key();
        let recorded_provenance = tv
            .lock_platforms
            .get(&platform_key)
            .and_then(|platform| platform.provenance.clone());
        let required = self.required_provenance(tv, opts)?;
        let has_lockfile_integrity = tv
            .lock_platforms
            .get(&platform_key)
            .is_some_and(PlatformInfo::has_checksum_and_provenance)
            && locked_provenance_satisfies(recorded_provenance.as_ref(), required.as_ref());
        let locked_provenance = expected_install_provenance(recorded_provenance, required);

        if let Err(err) = self.verify_checksum(ctx, tv, &file_path) {
            return Err(github::with_checksum_mismatch_note(
                err,
                &asset.url,
                &file_path,
                lockfile_has_checksum,
            )
            .await);
        }
        // The entry records the URLs without a login, so `mise lock` could not
        // fetch the artifact to replace a missing, md5 or sha1 checksum: pin
        // what was downloaded through the login now. A login nothing in the
        // configuration puts back marks the entry with the download a locked
        // install makes, for the lockfile update to check.
        let logins = ConfiguredLogins::new(opts, tv, &PlatformTarget::from_current());
        let locked_download = locked_download_of(
            asset,
            &logins,
            true,
            &self.ba.backend_type(),
            &opts.api_url(),
        );
        if let Some(info) = tv.lock_platforms.get_mut(&platform_key) {
            forget_locked_login(info, &url, &file_path)?;
            info.locked_download = locked_download;
        }

        let settings = Settings::get();
        let force_verify = settings.force_provenance_verify();
        // `has_lockfile_integrity` also counts a checksum taken from the release API above;
        // only a checksum the lockfile already had, and vouches for, may stand in for
        // verification.
        let pinned_without_provenance =
            lockfile_vouches && locked_provenance.is_none() && !force_verify;
        if lockfile_vouches && has_lockfile_integrity && !force_verify {
            // Still check that the recorded provenance type's setting is enabled —
            // disabling a verification setting with a provenance-bearing lockfile is a downgrade.
            self.ensure_provenance_setting_enabled(tv, &platform_key)?;
        } else if pinned_without_provenance && lock_looks_for_provenance(opts, asset) {
            debug!(
                "skipping provenance detection for {} \
                 (lockfile has checksum but no provenance)",
                tv.style()
            );
        } else {
            let provenance_result = self
                .verify_attestations_or_slsa(
                    ctx,
                    tv,
                    &file_path,
                    asset,
                    locked_provenance.as_ref(),
                    AssetVerification::primary(
                        opts.asset_pattern_for_target(&PlatformTarget::from_current())
                            .is_some(),
                    )
                    .with_pinned(pinned_without_provenance),
                )
                .await?;

            // Record provenance verification result in lock_platforms
            if provenance_result.is_some() {
                let platform_info = tv.lock_platforms.entry(platform_key).or_default();
                platform_info.provenance = provenance_result;
                platform_info.github_attestations = None;
            }
        }

        ctx.pr.next_operation();
        self.install_primary_artifact(
            tv,
            &file_path,
            opts,
            &PlatformTarget::from_current(),
            Some(ctx.pr.as_ref()),
        )?;

        if let Some(bins) = opts.filter_bins() {
            self.create_symlink_bin_dir(tv, bins)?;
        }

        Ok(())
    }

    async fn download_verify_and_install_additional_asset(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
        asset: &ReleaseAsset,
        opts: &GitBackendOptions<'_>,
        index: usize,
    ) -> Result<()> {
        let filename = asset.name.clone();
        ensure_plain_asset_name(&filename)?;
        let file_path = tv.download_path().join(&filename);
        let platform_key = self.get_platform_key();
        let mut artifact_info = tv
            .lock_platforms
            .get(&platform_key)
            .and_then(|platform| platform.additional_artifacts.get(index))
            .cloned()
            .unwrap_or_default();
        let lockfile_has_checksum = artifact_info.checksum.is_some();
        // Read before the URL is recorded below: a lockfile that is not trusted
        // keeps the checksum without it, as a pin that replaces no check.
        let lockfile_vouches = artifact_info.has_vouched_checksum();
        let required = self.required_provenance(tv, opts)?;
        let has_lockfile_integrity = lockfile_vouches
            && artifact_info.has_checksum_and_provenance()
            && locked_provenance_satisfies(artifact_info.provenance.as_ref(), required.as_ref());
        artifact_info.url = lock_url(&asset.url);
        artifact_info.url_api = lock_url_api(&asset.url_api);
        if let Some(digest) = &asset.digest
            && !lockfile_has_checksum
        {
            artifact_info.checksum = Some(digest.clone());
        }

        let (url, headers) =
            asset_download(asset, |url| self.forge_headers(url, &opts.api_url())).await?;

        ctx.pr.set_message(format!("download {filename}"));
        HTTP.download_file_with_headers(&url, &file_path, &headers, Some(ctx.pr.as_ref()))
            .await
            .map_err(|err| explain_download_error(err, asset, opts))?;
        ctx.pr.next_operation();

        if let Err(err) =
            self.verify_additional_artifact_checksum(ctx, &file_path, &mut artifact_info)
        {
            return Err(github::with_checksum_mismatch_note(
                err,
                &asset.url,
                &file_path,
                lockfile_has_checksum,
            )
            .await);
        }
        // As for the main asset: the recorded URL has no login.
        pin_download_with_login(
            &mut artifact_info.checksum,
            &mut artifact_info.checksum_source,
            &url,
            &file_path,
        )?;
        let logins = ConfiguredLogins::new(opts, tv, &PlatformTarget::from_current());
        artifact_info.locked_download = locked_download_of(
            asset,
            &logins,
            false,
            &self.ba.backend_type(),
            &opts.api_url(),
        );
        let expected_provenance =
            expected_install_provenance(artifact_info.provenance.clone(), required);
        let force_verify = Settings::get().force_provenance_verify();
        let pinned_without_provenance =
            lockfile_vouches && expected_provenance.is_none() && !force_verify;
        if has_lockfile_integrity && !force_verify {
            if let Some(provenance) = expected_provenance.as_ref() {
                self.ensure_provenance_type_setting_enabled(tv, opts, provenance)?;
            }
        } else if pinned_without_provenance && lock_looks_for_provenance(opts, asset) {
            debug!(
                "skipping provenance detection for additional asset {} \
                 (lockfile has checksum but no provenance)",
                asset.name
            );
        } else {
            let provenance = self
                .verify_attestations_or_slsa(
                    ctx,
                    tv,
                    &file_path,
                    asset,
                    expected_provenance.as_ref(),
                    AssetVerification::ADDITIONAL.with_pinned(pinned_without_provenance),
                )
                .await?;
            if provenance.is_some() {
                artifact_info.provenance = provenance;
            }
        }

        let platform = tv.lock_platforms.entry(platform_key).or_default();
        if platform.additional_artifacts.len() <= index {
            platform
                .additional_artifacts
                .resize_with(index + 1, ArtifactInfo::default);
        }
        platform.additional_artifacts[index] = artifact_info;

        ctx.pr.next_operation();
        self.install_additional_artifact(
            &tv.install_path(),
            &file_path,
            opts,
            Some(ctx.pr.as_ref()),
        )?;

        if let Some(bins) = opts.filter_bins() {
            self.create_symlink_bin_dir(tv, bins)?;
        }
        Ok(())
    }

    fn verify_additional_artifact_checksum(
        &self,
        ctx: &InstallContext,
        file_path: &Path,
        artifact: &mut ArtifactInfo,
    ) -> Result<()> {
        let filename = file_path.file_name().unwrap_or_default().to_string_lossy();
        if let Some(checksum) = &artifact.checksum {
            ctx.pr.set_message(format!("checksum {filename}"));
            let Some((algorithm, expected)) = checksum.split_once(':') else {
                jdx_err::bail!("Invalid checksum: {checksum}");
            };
            crate::hash::ensure_checksum(file_path, expected, Some(ctx.pr.as_ref()), algorithm)?;
        } else if Settings::get().lockfile_enabled() {
            ctx.pr.set_message(format!("generate checksum {filename}"));
            let hash = crate::hash::file_hash_blake3(file_path, Some(ctx.pr.as_ref()))?;
            artifact.checksum = Some(format!("blake3:{hash}"));
        }

        if let Some(expected_size) = artifact.size {
            let actual_size = file_path.metadata()?.len();
            if actual_size != expected_size {
                jdx_err::bail!(
                    "Size mismatch for {}: expected {}, got {}",
                    filename,
                    expected_size,
                    actual_size
                );
            }
        } else if Settings::get().lockfile_enabled() {
            artifact.size = Some(file_path.metadata()?.len());
        }
        Ok(())
    }

    /// Unpacks the main download into the install directory.
    fn install_primary_artifact(
        &self,
        tv: &ToolVersion,
        file_path: &Path,
        opts: &GitBackendOptions<'_>,
        target: &PlatformTarget,
        pr: Option<&dyn crate::ui::progress_report::SingleReport>,
    ) -> Result<()> {
        if !opts.installs_workflow_artifact(target) {
            return install_artifact(tv, file_path, opts.raw(), ArchiveLayout::Guessed, pr);
        }
        let scratch = workflow::scratch_dir(file_path)?;
        let content = opts.artifact_unwrap().artifact(file_path, scratch.path())?;
        install_artifact(tv, &content, opts.raw(), ArchiveLayout::Guessed, pr)
    }

    /// Unpacks an additional download over what is installed.
    fn install_additional_artifact(
        &self,
        install_path: &Path,
        file_path: &Path,
        opts: &GitBackendOptions<'_>,
        pr: Option<&dyn crate::ui::progress_report::SingleReport>,
    ) -> Result<()> {
        if opts.workflow().is_none() {
            return self.install_additional_archive(install_path, file_path, pr);
        }
        // The `format` option is about the main download.
        let unwrap = workflow::Unwrap {
            archives_only: true,
            ..Default::default()
        };
        let scratch = workflow::scratch_dir(file_path)?;
        let content = unwrap.artifact(file_path, scratch.path())?;
        self.install_additional_archive(install_path, &content, pr)
    }

    fn install_additional_archive(
        &self,
        install_path: &Path,
        file_path: &Path,
        pr: Option<&dyn crate::ui::progress_report::SingleReport>,
    ) -> Result<()> {
        let format = file::ExtractionFormat::from_file_name(
            &file_path.file_name().unwrap_or_default().to_string_lossy(),
        );
        if !format.is_archive() {
            jdx_err::bail!(
                "additional asset '{}' is not an archive",
                file_path.display()
            );
        }
        let extract_opts = file::ExtractOptions {
            pr,
            ..Default::default()
        };
        file::extract_archive(file_path, install_path, format, &extract_opts)?;
        file::ensure_symlinks_stay_within(install_path)
    }

    /// Discovers bin paths in the installation directory
    fn discover_bin_paths(&self, tv: &ToolVersion) -> Result<Vec<std::path::PathBuf>> {
        let raw_opts = tv.request.options();
        let opts = self.options(&raw_opts);
        if let Some(bin_path_template) = opts.bin_path() {
            let bin_path = render_bin_path(&bin_path_template, tv)?;
            return Ok(vec![tv.install_path().join(&bin_path)]);
        }

        let exists = crate::backend::static_helpers::exists;
        let bin_path = tv.install_path().join("bin");
        if exists(&bin_path) {
            return Ok(vec![bin_path]);
        }

        // Check for macOS .app bundle structure at root (happens when auto-strip removed .app wrapper)
        // Look for Contents/MacOS/ which indicates a stripped .app bundle
        let contents_macos = tv.install_path().join("Contents").join("MacOS");
        if exists(&contents_macos) && contents_macos.is_dir() {
            return Ok(vec![contents_macos]);
        }

        // Check if the root directory contains an executable file
        // If so, use the root directory as a bin path
        if let Ok(entries) = std::fs::read_dir(tv.install_path()) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && crate::backend::static_helpers::is_executable(&path) {
                    return Ok(vec![tv.install_path()]);
                }
            }
        }

        // Look for bin directory or executables in subdirectories (for extracted archives)
        let mut paths = Vec::new();
        if let Ok(entries) = std::fs::read_dir(tv.install_path()) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    // Check for macOS .app bundles (e.g., SwiftFormat.app/Contents/MacOS/)
                    let path_str = path.file_name().unwrap_or_default().to_string_lossy();
                    if path_str.ends_with(".app") {
                        let macos_dir = path.join("Contents").join("MacOS");
                        if exists(&macos_dir) && macos_dir.is_dir() {
                            paths.push(macos_dir);
                            continue;
                        }
                    }
                    // Check for {subdir}/bin
                    let sub_bin_path = path.join("bin");
                    if exists(&sub_bin_path) {
                        paths.push(sub_bin_path);
                    } else {
                        // Check for executables directly in subdir (e.g., tusd_darwin_arm64/tusd)
                        if let Ok(sub_entries) = std::fs::read_dir(&path) {
                            for sub_entry in sub_entries.flatten() {
                                let sub_path = sub_entry.path();
                                if sub_path.is_file()
                                    && crate::backend::static_helpers::is_executable(&sub_path)
                                {
                                    paths.push(path.clone());
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }

        if paths.is_empty() {
            Ok(vec![tv.install_path()])
        } else {
            Ok(paths)
        }
    }

    /// Resolves the asset URL using either explicit patterns or auto-detection.
    /// Delegates to resolve_asset_url_for_target with the current platform.
    async fn resolve_asset_url(
        &self,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
        repo: &str,
    ) -> Result<ReleaseAsset> {
        let current_platform = PlatformTarget::from_current();
        self.resolve_asset_url_for_target(tv, opts, repo, &current_platform)
            .await
    }

    /// Resolves asset URL for a specific target platform (for cross-platform lockfile generation)
    async fn resolve_asset_url_for_target(
        &self,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
        repo: &str,
        target: &PlatformTarget,
    ) -> Result<ReleaseAsset> {
        self.resolve_asset_url_for_target_with_pattern(tv, opts, repo, target, None)
            .await
    }

    async fn resolve_asset_url_for_target_with_pattern(
        &self,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
        repo: &str,
        target: &PlatformTarget,
        asset_pattern: Option<&str>,
    ) -> Result<ReleaseAsset> {
        // Check for direct platform-specific URLs first
        if asset_pattern.is_none()
            && let Some(direct_url) = opts.direct_url_for_target(target)
        {
            let direct_url = template_string_for_target(&direct_url, tv, target);
            return Ok(ReleaseAsset {
                name: get_filename_from_url(&direct_url),
                url: direct_url.clone(),
                url_api: direct_url.clone(),
                digest: None, // Direct URLs don't have API digest
                release_tag: None,
            });
        }

        if let Some(source) = self.workflow_source(opts)? {
            return self
                .resolve_workflow_artifact(&source, tv, opts, target, asset_pattern)
                .await;
        }

        let version = &tv.version;
        let version_prefix = opts.version_prefix();
        let tags = opts.tag_filter()?;
        let allowed = |tag: &str| tags.allows(tag);
        // Two tags can spell one version (`2.0.0` and `v2.0.0`), each its own
        // release with its own date, and the cutoff chose the version by the
        // date of one that passed it. A candidate whose release the cutoff
        // hides is passed over for the version's other spellings.
        let cutoff = selection_cutoff(tv);
        let hidden = &std::sync::Mutex::new(None);
        let resolved = if self.is_gitlab() {
            try_allowed_release_tags(
                version,
                version_prefix.as_deref(),
                None,
                None,
                None,
                allowed,
                |candidate| async move {
                    self.check_release_age(opts, repo, &candidate, cutoff, hidden)
                        .await?;
                    self.resolve_gitlab_asset_url_for_target(
                        tv,
                        opts,
                        repo,
                        &candidate,
                        target,
                        asset_pattern,
                    )
                    .await
                    .map_err(TagError)
                },
            )
            .await
        } else if self.is_forgejo() {
            try_allowed_release_tags(
                version,
                version_prefix.as_deref(),
                None,
                None,
                None,
                allowed,
                |candidate| async move {
                    self.check_release_age(opts, repo, &candidate, cutoff, hidden)
                        .await?;
                    self.resolve_forgejo_asset_url_for_target(
                        tv,
                        opts,
                        repo,
                        &candidate,
                        target,
                        asset_pattern,
                    )
                    .await
                    .map_err(TagError)
                },
            )
            .await
        } else {
            // Pass full repo for trying reponame@version formats
            let listed_tag = self.listed_release_tag(opts, version).await;
            let api_url = opts.api_url();
            try_allowed_release_tags(
                version,
                version_prefix.as_deref(),
                Some(repo),
                Some(&api_url),
                listed_tag.as_deref(),
                allowed,
                |candidate| async move {
                    self.check_release_age(opts, repo, &candidate, cutoff, hidden)
                        .await?;
                    self.resolve_github_asset_url_for_target(
                        tv,
                        opts,
                        repo,
                        &candidate,
                        target,
                        asset_pattern,
                    )
                    .await
                    .map_err(TagError)
                },
            )
            .await
        };
        match resolved {
            Err(err) if err.is_not_found() || err.is::<HiddenByCutoff>() => {
                let Some(hidden) = hidden.lock().unwrap().take() else {
                    return Err(err);
                };
                jdx_err::bail!(
                    "refusing to install {}@{version}: minimum_release_age chose {version} by a release older than the cutoff, but the only release of it mise found is newer: {hidden}. \
                     Install it by naming the version exactly ({}@{version}), or wait until the release is older than minimum_release_age.",
                    self.ba(),
                    self.ba(),
                )
            }
            resolved => resolved,
        }
    }

    /// Refuses the release tagged `tag` when it was published after `cutoff`.
    /// Such a tag is recorded in `hidden` and counts as not found, so the
    /// version's other spellings are tried. This runs before an asset is
    /// picked from the release, so a problem with a hidden release's assets
    /// or checksum files never stops the search for an older spelling.
    async fn check_release_age(
        &self,
        opts: &GitBackendOptions<'_>,
        repo: &str,
        tag: &str,
        cutoff: Option<jiff::Timestamp>,
        hidden: &std::sync::Mutex<Option<HiddenByCutoff>>,
    ) -> std::result::Result<(), TagError> {
        let Some(before) = cutoff else {
            return Ok(());
        };
        let published = self.release_published_at(opts, repo, tag).await?;
        let release = VersionInfo {
            created_at: published.clone(),
            ..Default::default()
        };
        if !release.hidden_by_date(before) {
            return Ok(());
        }
        let found = HiddenByCutoff {
            tag: tag.to_string(),
            published: published.unwrap_or_default(),
            before,
        };
        debug!("{repo}: {found}; trying the version's other tags");
        hidden.lock().unwrap().get_or_insert_with(|| found.clone());
        Err(TagError(jdx_err::Report::new(found)))
    }

    /// The date the version list gives the release tagged `tag`. The asset is
    /// picked from the same release next, and reads it from the cache.
    async fn release_published_at(
        &self,
        opts: &GitBackendOptions<'_>,
        repo: &str,
        tag: &str,
    ) -> Result<Option<String>> {
        let api_url = opts.api_url();
        Ok(if self.is_gitlab() {
            let release = gitlab::get_release_for_url(&api_url, repo, tag).await?;
            release.published_at().map(str::to_string)
        } else if self.is_forgejo() {
            Some(
                forgejo::get_release_for_url(&api_url, repo, tag)
                    .await?
                    .created_at,
            )
        } else {
            let release = self.get_github_release_for_url(&api_url, repo, tag).await?;
            Some(release.released_at().to_string())
        })
    }

    /// Resolves GitHub asset URL for a specific target platform
    async fn resolve_github_asset_url_for_target(
        &self,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
        repo: &str,
        version: &str,
        target: &PlatformTarget,
        asset_pattern: Option<&str>,
    ) -> Result<ReleaseAsset> {
        let api_url = opts.api_url();
        let release = self
            .get_github_release_for_url(&api_url, repo, version)
            .await?;
        let available_assets: Vec<String> = release.assets.iter().map(|a| a.name.clone()).collect();

        // Build asset list with URLs for checksum fetching
        let assets_with_urls: Vec<Asset> = release
            .assets
            .iter()
            .map(|a| Asset::new(&a.name, &a.browser_download_url).with_api_url(&a.url))
            .collect();

        // Try explicit pattern first. `asset_pattern` replaces autodetection
        // entirely, so it intentionally takes precedence over and ignores
        // `matching`/`matching_regex` (there is no autodetected candidate set left
        // to narrow). Do NOT thread the matching filter into this branch.
        if let Some(pattern) = asset_pattern
            .map(str::to_string)
            .or_else(|| opts.asset_pattern_for_target(target))
        {
            // Template the pattern for the target platform
            let templated_pattern = template_string_for_target(&pattern, tv, target);

            let asset = self
                .pick_by_pattern(release.assets, &templated_pattern, |a| &a.name)
                .ok_or_else(|| {
                    jdx_err::err!(
                        "No matching asset found for pattern: {}{}\nAvailable assets: {}",
                        templated_pattern,
                        // `matching_regex` narrows the primary asset only, so
                        // do not suggest it for an additional asset pattern.
                        if asset_pattern.is_none() {
                            asset_matcher::asset_pattern_hint(&templated_pattern)
                        } else {
                            ""
                        },
                        Self::format_asset_list(available_assets.iter())
                    )
                })?;

            // Try to get checksum from API digest or fetch from release assets
            let digest = if asset.digest.is_some() {
                asset.digest
            } else {
                self.try_fetch_checksum_from_assets(
                    opts,
                    &assets_with_urls,
                    &asset.name,
                    pins_asset(tv, opts, target, asset_pattern),
                )
                .await?
            };

            return Ok(ReleaseAsset {
                name: asset.name,
                url: asset.browser_download_url,
                url_api: asset.url,
                digest,
                release_tag: Some(version.to_string()),
            });
        }

        // Fall back to auto-detection for target platform
        let asset_name = asset_matcher::AssetMatcher::new()
            .for_tool_target(target, opts.libc()?)
            .with_no_app(opts.no_app_for_target(target))
            .with_preferred_name(self.preferred_asset_name())
            .with_matching(opts.matching().unwrap_or_default())
            .with_matching_regex(opts.matching_regex().unwrap_or_default())
            .pick_from(&available_assets)?
            .name;
        let asset = self
            .find_asset_case_insensitive(&release.assets, &asset_name, |a| &a.name)
            .ok_or_else(|| {
                jdx_err::err!(
                    "Auto-detected asset not found: {}\nAvailable assets: {}",
                    asset_name,
                    Self::format_asset_list(available_assets.iter())
                )
            })?;

        // Try to get checksum from API digest or fetch from release assets
        let digest = if asset.digest.is_some() {
            asset.digest.clone()
        } else {
            self.try_fetch_checksum_from_assets(
                opts,
                &assets_with_urls,
                &asset.name,
                pins_asset(tv, opts, target, asset_pattern),
            )
            .await?
        };

        Ok(ReleaseAsset {
            name: asset.name.clone(),
            url: asset.browser_download_url.clone(),
            url_api: asset.url.clone(),
            digest,
            release_tag: Some(version.to_string()),
        })
    }

    /// Resolves GitLab asset URL for a specific target platform
    async fn resolve_gitlab_asset_url_for_target(
        &self,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
        repo: &str,
        version: &str,
        target: &PlatformTarget,
        asset_pattern: Option<&str>,
    ) -> Result<ReleaseAsset> {
        let api_url = opts.api_url();
        let release = gitlab::get_release_for_url(&api_url, repo, version).await?;
        let available_assets: Vec<String> = release
            .assets
            .links
            .iter()
            .map(|a| a.name.clone())
            .collect();

        // Build asset list with URLs for checksum fetching
        let assets_with_urls: Vec<Asset> = release
            .assets
            .links
            .iter()
            .map(|a| Asset::new(&a.name, &a.direct_asset_url).with_api_url(&a.url))
            .collect();

        // Try explicit pattern first. `asset_pattern` replaces autodetection
        // entirely, so it intentionally takes precedence over and ignores
        // `matching`/`matching_regex` (there is no autodetected candidate set left
        // to narrow). Do NOT thread the matching filter into this branch.
        if let Some(pattern) = asset_pattern
            .map(str::to_string)
            .or_else(|| opts.asset_pattern_for_target(target))
        {
            // Template the pattern for the target platform
            let templated_pattern = template_string_for_target(&pattern, tv, target);

            let asset = self
                .pick_by_pattern(release.assets.links, &templated_pattern, |a| &a.name)
                .ok_or_else(|| {
                    jdx_err::err!(
                        "No matching asset found for pattern: {}{}\nAvailable assets: {}",
                        templated_pattern,
                        // `matching_regex` narrows the primary asset only, so
                        // do not suggest it for an additional asset pattern.
                        if asset_pattern.is_none() {
                            asset_matcher::asset_pattern_hint(&templated_pattern)
                        } else {
                            ""
                        },
                        Self::format_asset_list(available_assets.iter())
                    )
                })?;

            // GitLab doesn't provide digests, so try fetching from release assets
            let digest = self
                .try_fetch_checksum_from_assets(
                    opts,
                    &assets_with_urls,
                    &asset.name,
                    pins_asset(tv, opts, target, asset_pattern),
                )
                .await?;

            return Ok(ReleaseAsset {
                name: forge_download_name(&asset.direct_asset_url),
                url: asset.direct_asset_url.clone(),
                url_api: asset.url,
                digest,
                release_tag: None,
            });
        }

        // Fall back to auto-detection for target platform
        let asset_name = asset_matcher::AssetMatcher::new()
            .for_tool_target(target, opts.libc()?)
            .with_no_app(opts.no_app_for_target(target))
            .with_preferred_name(self.preferred_asset_name())
            .with_matching(opts.matching().unwrap_or_default())
            .with_matching_regex(opts.matching_regex().unwrap_or_default())
            .pick_from(&available_assets)?
            .name;
        let asset = self
            .find_asset_case_insensitive(&release.assets.links, &asset_name, |a| &a.name)
            .ok_or_else(|| {
                jdx_err::err!(
                    "Auto-detected asset not found: {}\nAvailable assets: {}",
                    asset_name,
                    Self::format_asset_list(available_assets.iter())
                )
            })?;

        // GitLab doesn't provide digests, so try fetching from release assets
        let digest = self
            .try_fetch_checksum_from_assets(
                opts,
                &assets_with_urls,
                &asset.name,
                pins_asset(tv, opts, target, asset_pattern),
            )
            .await?;

        Ok(ReleaseAsset {
            name: forge_download_name(&asset.direct_asset_url),
            url: asset.direct_asset_url.clone(),
            url_api: asset.url.clone(),
            digest,
            release_tag: None,
        })
    }

    /// Resolves Forgejo asset URL for a specific target platform
    async fn resolve_forgejo_asset_url_for_target(
        &self,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
        repo: &str,
        version: &str,
        target: &PlatformTarget,
        asset_pattern: Option<&str>,
    ) -> Result<ReleaseAsset> {
        let api_url = opts.api_url();
        let release = forgejo::get_release_for_url(&api_url, repo, version).await?;
        let available_assets: Vec<String> = release.assets.iter().map(|a| a.name.clone()).collect();

        // Helper to build API attachment URL
        let asset_url_api = |asset_uuid: &str| {
            format!(
                "{}/attachments/{}",
                api_url.replace("/api/v1", ""),
                asset_uuid
            )
        };

        // Build asset list with URLs for checksum fetching
        let assets_with_urls: Vec<Asset> = release
            .assets
            .iter()
            .map(|a| {
                Asset::new(&a.name, &a.browser_download_url).with_api_url(asset_url_api(&a.uuid))
            })
            .collect();

        // Try explicit pattern first. `asset_pattern` replaces autodetection
        // entirely, so it intentionally takes precedence over and ignores
        // `matching`/`matching_regex` (there is no autodetected candidate set left
        // to narrow). Do NOT thread the matching filter into this branch.
        if let Some(pattern) = asset_pattern
            .map(str::to_string)
            .or_else(|| opts.asset_pattern_for_target(target))
        {
            // Template the pattern for the target platform
            let templated_pattern = template_string_for_target(&pattern, tv, target);

            let asset = self
                .pick_by_pattern(release.assets, &templated_pattern, |a| &a.name)
                .ok_or_else(|| {
                    jdx_err::err!(
                        "No matching asset found for pattern: {}{}\nAvailable assets: {}",
                        templated_pattern,
                        // `matching_regex` narrows the primary asset only, so
                        // do not suggest it for an additional asset pattern.
                        if asset_pattern.is_none() {
                            asset_matcher::asset_pattern_hint(&templated_pattern)
                        } else {
                            ""
                        },
                        Self::format_asset_list(available_assets.iter())
                    )
                })?;

            // Try to get checksum from API digest or fetch from release assets
            let digest = self
                .try_fetch_checksum_from_assets(
                    opts,
                    &assets_with_urls,
                    &asset.name,
                    pins_asset(tv, opts, target, asset_pattern),
                )
                .await?;

            return Ok(ReleaseAsset {
                name: forge_download_name(&asset.browser_download_url),
                url: asset.browser_download_url,
                url_api: asset_url_api(&asset.uuid),
                digest,
                release_tag: None,
            });
        }

        // Fall back to auto-detection for target platform
        let asset_name = asset_matcher::AssetMatcher::new()
            .for_tool_target(target, opts.libc()?)
            .with_no_app(opts.no_app_for_target(target))
            .with_preferred_name(self.preferred_asset_name())
            .with_matching(opts.matching().unwrap_or_default())
            .with_matching_regex(opts.matching_regex().unwrap_or_default())
            .pick_from(&available_assets)?
            .name;
        let asset = self
            .find_asset_case_insensitive(&release.assets, &asset_name, |a| &a.name)
            .ok_or_else(|| {
                jdx_err::err!(
                    "Auto-detected asset not found: {}\nAvailable assets: {}",
                    asset_name,
                    Self::format_asset_list(available_assets.iter())
                )
            })?;

        // Try to get checksum from API digest or fetch from release assets
        let digest = self
            .try_fetch_checksum_from_assets(
                opts,
                &assets_with_urls,
                &asset.name,
                pins_asset(tv, opts, target, asset_pattern),
            )
            .await?;

        Ok(ReleaseAsset {
            name: forge_download_name(&asset.browser_download_url),
            url: asset.browser_download_url.clone(),
            url_api: asset_url_api(&asset.uuid),
            digest,
            release_tag: None,
        })
    }

    fn find_asset_case_insensitive<'a, T>(
        &self,
        assets: &'a [T],
        target_name: &str,
        get_name: impl Fn(&T) -> &str,
    ) -> Option<&'a T> {
        // First try exact match, then case-insensitive
        assets
            .iter()
            .find(|a| get_name(a) == target_name)
            .or_else(|| {
                let target_lower = target_name.to_lowercase();
                assets
                    .iter()
                    .find(|a| get_name(a).to_lowercase() == target_lower)
            })
    }

    /// Picks the best asset from `assets` whose name matches `pattern`.
    ///
    /// When a pattern matches more than one asset (e.g. `*linux*64` matching both
    /// `cloudflared-linux-amd64` and `cloudflared-fips-linux-amd64`), prefer the
    /// shortest name, then lexicographic order for determinism. Mirrors the
    /// tiebreaker used by auto-detection.
    /// See: https://github.com/jdx/mise/discussions/9358
    fn pick_by_pattern<T, I, F>(&self, assets: I, pattern: &str, name_of: F) -> Option<T>
    where
        I: IntoIterator<Item = T>,
        F: Fn(&T) -> &str,
    {
        // Compile the regex once instead of recompiling per asset.
        let regex_pattern = pattern
            .replace(".", "\\.")
            .replace("*", ".*")
            .replace("?", ".");
        let re = Regex::new(&format!("^{regex_pattern}$")).ok();

        assets
            .into_iter()
            .filter(|a| {
                let name = name_of(a);
                match &re {
                    Some(re) => re.is_match(name),
                    None => name.contains(pattern),
                }
            })
            .min_by(|a, b| {
                let na = name_of(a);
                let nb = name_of(b);
                na.len().cmp(&nb.len()).then_with(|| na.cmp(nb))
            })
    }

    /// The tag SLSA provenance for `tv` must have been built from: the tag of
    /// the release its asset came from, when that tag spells `tv`'s version.
    /// The release comes from the API, which can't vouch for itself: a tag
    /// that names another version would let that version's provenance pass.
    fn slsa_source_tag<'r>(
        &self,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
        release: &'r github::GithubRelease,
    ) -> Option<&'r str> {
        let tag = release.tag_name.as_str();
        if self.strip_version_prefix(tag, opts) == tv.version
            || tag_candidates(
                &tv.version,
                opts.version_prefix().as_deref(),
                Some(&self.repo()),
            )
            .iter()
            .any(|candidate| candidate == tag)
        {
            return Some(tag);
        }
        debug!("release tag {tag} does not name {tv}; not checking the SLSA provenance's tag");
        None
    }

    /// The tags a GitHub attestation of `tv`'s `asset` may name: the ways to
    /// spell `tv`'s version as a tag, and the tag of the release the asset
    /// came from (the one in its URL, when that is all there is) if it spells
    /// that version too. As for [`Self::slsa_source_tag`], a tag only the API
    /// or a lockfile vouches for does not count: one that names another
    /// version would let that version's attestation pass. The tag in the
    /// `url` option for `target`, rendered for `tv`, counts as written: the
    /// user says there where the version is. Only the option's own URL gives
    /// that tag; a locked URL or another asset's URL is held to the version
    /// check. Empty, which skips the check, for `latest`.
    fn attestation_tags(
        &self,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
        api_url: &str,
        asset: &ReleaseAsset,
        target: &PlatformTarget,
    ) -> Vec<String> {
        // A workflow artifact is built from a branch, not a tag.
        if tv.version == "latest" || opts.is_workflow_artifact(asset) {
            return vec![];
        }
        let repo = self.repo();
        let web_url = self.web_url_base(api_url, &repo);
        let mut tags = tag_candidates(&tv.version, opts.version_prefix().as_deref(), Some(&repo));
        let found = asset
            .release_tag
            .clone()
            .or_else(|| crate::backend::release_tag_from_download_url(&asset.url, &web_url))
            .filter(|tag| self.strip_version_prefix(tag, opts) == tv.version);
        let configured = opts.direct_url_for_target(target).and_then(|url| {
            let url = template_string_for_target(&url, tv, target);
            crate::backend::release_tag_from_download_url(&url, &web_url)
        });
        for tag in found.into_iter().chain(configured) {
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        tags
    }

    /// Pick the tag [`resolve_release_tag`] answers with from `releases`,
    /// listed newest first.
    fn select_release_tag(
        &self,
        releases: &[github::ReleaseVersion],
        query: &str,
        cutoff: Option<Timestamp>,
        in_use: Option<&str>,
        marked: Option<&str>,
    ) -> Result<String> {
        let repo = self.repo();
        let raw_opts = ToolVersionOptions::default();
        let opts = self.options(&raw_opts);
        let written = query;
        let query = bare_query(query);
        // `latest` asks to follow releases, so it names none in full, not even a
        // rolling release tagged `latest`
        let names = |release: &github::ReleaseVersion, info: &VersionInfo| {
            query != "latest" && (info.version == query || release.tag_name == written)
        };
        // oldest first, each by the version a `github:` tool would list it as
        let listed = releases
            .iter()
            .rev()
            .map(|release| {
                let info = VersionInfo {
                    version: self.strip_version_prefix(&release.tag_name, &opts),
                    created_at: release.released_at.clone(),
                    ..Default::default()
                };
                (release, info)
            })
            // a prerelease only when named in full
            .filter(|(release, info)| !release.prerelease || names(release, info))
            .collect::<Vec<_>>();
        let versions = listed
            .iter()
            .map(|(_, info)| info.version.clone())
            .collect::<Vec<_>>();
        let mut matching: HashSet<String> = self
            .fuzzy_match_filter(versions.clone(), query, true)
            .into_iter()
            .collect();
        if query == "latest" {
            matching.remove("latest");
        }
        // releases tagged `nightly` and the like have no number to match
        if matching.is_empty() && query == "latest" {
            matching = versions.into_iter().collect();
        }
        // the release marked as latest counts whatever its tag looks like, as
        // it does for a tool, and so does the one in use, which may have been
        // marked before: a newer mark too new to take must not move past it
        if query == "latest" {
            matching.extend(
                listed
                    .iter()
                    .filter(|(release, _)| {
                        let tag = Some(release.tag_name.as_str());
                        tag == marked || tag == in_use
                    })
                    .map(|(_, info)| info.version.clone()),
            );
        }
        let matched = listed
            .into_iter()
            .filter(|(release, info)| matching.contains(&info.version) || names(release, info))
            .collect::<Vec<_>>();
        if matched.is_empty() {
            bail!("{repo} has no release matching version {written:?}");
        }
        let eligible =
            |info: &VersionInfo| cutoff.is_none_or(|cutoff| !info.hidden_by_date(cutoff));
        // a release named in full is the user's own choice, whatever its age
        let exact = matched
            .iter()
            .rposition(|(release, info)| names(release, info));
        // the release in use, where it is too new to have been taken now:
        // whatever is old enough was published before it
        let kept = matched.iter().position(|(release, info)| {
            Some(release.tag_name.as_str()) == in_use && !eligible(info)
        });
        let newest = || {
            matched
                .iter()
                .position(|(release, info)| {
                    Some(release.tag_name.as_str()) == marked && eligible(info)
                })
                .or_else(|| matched.iter().rposition(|(_, info)| eligible(info)))
        };
        let Some(index) = exact.or(kept).or_else(newest) else {
            bail!(
                "no release of {repo} matching version {written:?} is older than the minimum_release_age cutoff"
            );
        };
        Ok(matched[index].0.tag_name.clone())
    }

    fn strip_version_prefix(&self, tag_name: &str, opts: &GitBackendOptions<'_>) -> String {
        // If a custom version_prefix is configured, strip it first
        if let Some(prefix) = opts.version_prefix()
            && let Some(stripped) = tag_name.strip_prefix(&*prefix)
        {
            return stripped.to_string();
        }

        // Handle projectname@version format (e.g., "tectonic@0.15.0" -> "0.15.0")
        // Only strip if the prefix matches the repo short name or full repo name to ensure
        // we can reconstruct the tag later during installation. For repos with multiple
        // packages (e.g., tectonic@ and tectonic_xetex_layout@), users must configure
        // version_prefix to install packages that don't match the repo name.
        if let Some(caps) = regex!(r"^([^@]+)@(\d.*)$").captures(tag_name) {
            let prefix = caps.get(1).unwrap().as_str();
            let version = caps.get(2).unwrap().as_str();
            let repo = self.repo();
            let repo_short_name = repo.split('/').next_back();
            // Strip if prefix matches repo short name OR full repo name
            if repo_short_name == Some(prefix) || repo == prefix {
                return version.to_string();
            }
        }

        // Fall back to stripping 'v' prefix
        if tag_name.starts_with('v') {
            tag_name.trim_start_matches('v').to_string()
        } else {
            tag_name.to_string()
        }
    }

    /// Tries to fetch a checksum for an asset from release checksum files.
    ///
    /// This method looks for checksum files (SHA256SUMS, *.sha256, etc.) in the release
    /// assets and attempts to extract the checksum for the target asset.
    ///
    /// Returns the checksum in "sha256:hash" format if found, None when the
    /// release's checksum files do not list the asset. Fails when a checksum
    /// file that may hold the asset's checksum could not be downloaded or read
    /// and no other one gives it, unless `pinned`: the tool's options or
    /// lockfile already give the checksum the download is checked against.
    async fn try_fetch_checksum_from_assets(
        &self,
        opts: &GitBackendOptions<'_>,
        assets: &[Asset],
        asset_name: &str,
        pinned: bool,
    ) -> Result<Option<String>> {
        let fetcher = ChecksumFetcher::new(assets);
        let source = ForgeChecksumSource {
            backend: self,
            api_url: opts.api_url(),
        };
        let found = match fetcher.fetch_checksum_for(asset_name, &source).await {
            Err(e) if pinned => {
                debug!("using the pinned checksum: {e:#}");
                None
            }
            found => found?,
        };
        match found {
            Some(result) => {
                debug!(
                    "Found checksum for {} from {}: {}",
                    asset_name,
                    result.source_file,
                    result.to_string_formatted()
                );
                Ok(Some(result.to_string_formatted()))
            }
            None => {
                trace!("No checksum file found for {}", asset_name);
                Ok(None)
            }
        }
    }

    /// Creates a `.mise-bins` directory with symlinks only to the binaries specified in filter_bins.
    fn create_symlink_bin_dir(&self, tv: &ToolVersion, bins: Vec<String>) -> Result<()> {
        let symlink_dir = tv.install_path().join(MISE_BINS_DIR);
        file::create_dir_all(&symlink_dir)?;

        // Find where the actual binaries are
        let install_path = tv.install_path();
        let bin_paths = self.discover_bin_paths(tv)?;

        // Collect all possible source directories (install root + discovered bin paths)
        let mut src_dirs = bin_paths;
        if !src_dirs.contains(&install_path) {
            src_dirs.push(install_path);
        }

        for bin_name in bins {
            // A name with separators or parent components would resolve outside
            // the install directories and symlink an arbitrary file onto PATH.
            if !file::is_plain_file_name(&bin_name) {
                warn!(
                    "filter_bins: '{}' must be a plain file name, skipping",
                    bin_name
                );
                continue;
            }
            // Find the binary in any of the source directories
            let mut found = false;
            for dir in &src_dirs {
                let src = dir.join(&bin_name);
                if crate::backend::static_helpers::exists(&src) {
                    let dst = symlink_dir.join(&bin_name);
                    if !dst.exists() {
                        super::mise_bins::link(&src, &dst)?;
                    }
                    found = true;
                    break;
                }
            }

            if !found {
                warn!(
                    "Could not find binary '{}' in install directories. Available paths: {:?}",
                    bin_name, src_dirs
                );
            }
        }
        Ok(())
    }

    /// When skipping full provenance re-verification (lockfile has checksum+provenance),
    /// check that the setting for the recorded provenance type is still enabled.
    /// Disabling a verification setting while the lockfile expects it is a downgrade.
    pub(crate) fn ensure_provenance_setting_enabled(
        &self,
        tv: &ToolVersion,
        platform_key: &str,
    ) -> Result<()> {
        let raw_opts = tv.request.options();
        let opts = self.options(&raw_opts);
        if !opts.github_attestations()
            && let Some(provenance) = tv
                .lock_platforms
                .get(platform_key)
                .and_then(|pi| pi.provenance.as_ref())
            && provenance.is_github_attestations()
        {
            return Err(github_attestations_disabled_for_tool_error(tv));
        }

        super::ensure_provenance_setting_enabled(tv, platform_key, |provenance| {
            let settings = Settings::get();
            match provenance {
                ProvenanceType::GithubAttestations => {
                    Ok(!settings.github_attestations || !settings.github.github_attestations)
                }
                ProvenanceType::Slsa { .. } => Ok(!settings.slsa || !settings.github.slsa),
                // The github backend only writes GithubAttestations and Slsa; reaching here means
                // a lockfile was hand-edited or migrated incorrectly.
                _ => Err(jdx_err::err!(
                    "Lockfile has unexpected provenance type {provenance} for github backend tool {tv}. \
                     Update the lockfile to remove the stale provenance entry."
                )),
            }
        })
    }

    fn ensure_provenance_type_setting_enabled(
        &self,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
        provenance: &ProvenanceType,
    ) -> Result<()> {
        let settings = Settings::get();
        let disabled = match provenance {
            ProvenanceType::GithubAttestations => {
                if !opts.github_attestations() {
                    return Err(github_attestations_disabled_for_tool_error(tv));
                }
                !settings.github_attestations || !settings.github.github_attestations
            }
            ProvenanceType::Slsa { .. } => !settings.slsa || !settings.github.slsa,
            _ => {
                return Err(jdx_err::err!(
                    "Lockfile has unexpected provenance type {provenance} for github backend tool {tv}. \
                     Update the lockfile to remove the stale provenance entry."
                ));
            }
        };
        if disabled {
            return Err(jdx_err::err!(
                "Lockfile requires {provenance} provenance for {tv} but the corresponding \
                 verification setting is disabled. This may indicate a downgrade attack. \
                 Enable the setting or update the lockfile."
            ));
        }
        Ok(())
    }

    /// Verify artifact using GitHub artifact attestations or SLSA provenance.
    /// Tries attestations first, falls back to SLSA if no attestations found.
    /// If verification is attempted and fails, it's a hard error.
    ///
    /// Returns the verified provenance type and the GitHub attestation probe status.
    async fn verify_attestations_or_slsa(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        file_path: &std::path::Path,
        asset: &ReleaseAsset,
        expected_provenance: Option<&ProvenanceType>,
        verification: AssetVerification,
    ) -> Result<Option<ProvenanceType>> {
        let settings = Settings::get();

        // Only verify for GitHub repos (not GitLab/Forgejo)
        if self.is_gitlab() || self.is_forgejo() {
            if let Some(expected) = expected_provenance {
                return Err(jdx_err::err!(
                    "Lockfile requires {expected} provenance for {tv} but verification is not available \
                     for GitLab/Forgejo backends. This may indicate a downgrade attack."
                ));
            }
            return Ok(None);
        }

        // When the lockfile specifies a provenance type, only run that specific mechanism
        let skip_attestations = expected_provenance.is_some_and(|l| !l.is_github_attestations());
        let skip_slsa = expected_provenance.is_some_and(|l| !l.is_slsa());

        // If the lockfile expects github-attestations but the configured api_url
        // doesn't support them (e.g. GHE Server), surface a clear, actionable
        // error rather than falling through to the generic "downgrade attack"
        // path below.
        let raw_opts = tv.request.options();
        let opts = self.options(&raw_opts);
        let api_url = opts.api_url();
        if expected_provenance.is_some_and(ProvenanceType::is_slsa) && opts.slsa_signer().is_none()
        {
            return Err(slsa_signer_missing_error(tv));
        }
        if !attestations_supported(&api_url)
            && let Some(expected) = expected_provenance
            && expected.is_github_attestations()
        {
            return Err(jdx_err::err!(
                "Lockfile requires github-attestations provenance for {tv} but the \
                 configured api_url ({api_url}) does not serve attestations. \
                 Re-run `mise lock` to refresh the lockfile, or remove the custom api_url."
            ));
        }
        if !opts.github_attestations()
            && let Some(expected) = expected_provenance
            && expected.is_github_attestations()
        {
            return Err(github_attestations_disabled_for_tool_error(tv));
        }

        // Try GitHub artifact attestations first (if enabled globally and for github backend)
        if !skip_attestations
            && settings.github_attestations
            && settings.github.github_attestations
            && opts.github_attestations()
            && attestations_supported(&api_url)
        {
            let tags =
                self.attestation_tags(tv, &opts, &api_url, asset, &PlatformTarget::from_current());
            let mut verified = Err(VerificationStatus::NoAttestations);
            for file in &attested_files(file_path, &opts, asset)?.files {
                verified = self
                    .try_verify_github_attestations(ctx, tv, file, &api_url, &tags)
                    .await;
                if !matches!(verified, Err(VerificationStatus::NoAttestations)) {
                    break;
                }
            }
            match verified {
                Ok(true) => {
                    // Defense-in-depth: verify the result matches the lockfile expectation
                    if let Some(expected) = expected_provenance
                        && !expected.is_github_attestations()
                    {
                        return Err(jdx_err::err!(
                            "Lockfile requires {expected} provenance for {tv} but github-attestations was verified. \
                             This may indicate a provenance type mismatch."
                        ));
                    }
                    return Ok(Some(ProvenanceType::GithubAttestations));
                }
                Ok(false) => {
                    // Attestations exist but verification failed - hard error
                    return Err(jdx_err::err!(
                        "GitHub artifact attestations verification failed for {tv}"
                    ));
                }
                Err(VerificationStatus::NoAttestations) => {
                    // No attestations - fall through to try SLSA
                    debug!("No GitHub artifact attestations found for {tv}, trying SLSA");
                }
                Err(VerificationStatus::ApiError(e)) => {
                    if verification.lookup_failure_is_fatal(
                        expected_provenance,
                        settings.provenance_api_failures_fatal,
                    ) {
                        return Err(jdx_err::err!(
                            "GitHub artifact attestations verification error for {tv}: {e}"
                        ));
                    }
                    warn!("GitHub artifact attestations API failed for {tv}, trying SLSA: {e}");
                }
                Err(VerificationStatus::Error(e)) => {
                    // Error during verification - hard error
                    return Err(jdx_err::err!(
                        "GitHub artifact attestations verification error for {tv}: {e}"
                    ));
                }
            }
        }

        // Fall back to SLSA provenance (if enabled globally and for github backend)
        if !skip_slsa && settings.slsa && settings.github.slsa && opts.slsa_signer().is_some() {
            match self
                .try_verify_slsa(ctx, tv, file_path, asset, &api_url, verification)
                .await
            {
                Ok((true, provenance_url)) => {
                    // Defense-in-depth: verify the result matches the lockfile expectation
                    if let Some(expected) = expected_provenance
                        && !expected.is_slsa()
                    {
                        return Err(jdx_err::err!(
                            "Lockfile requires {expected} provenance for {tv} but slsa was verified. \
                             This may indicate a provenance type mismatch."
                        ));
                    }
                    return Ok(Some(ProvenanceType::Slsa {
                        url: provenance_url,
                    }));
                }
                Ok((false, _)) => {
                    // Provenance exists but verification failed - hard error
                    return Err(jdx_err::err!(
                        "SLSA provenance verification failed for {tv}"
                    ));
                }
                Err(VerificationStatus::NoAttestations) => {
                    // The signer is only set by a tool that publishes SLSA provenance,
                    // so a missing or unverifiable provenance file is a failure, not a
                    // release that has none.
                    return Err(slsa_provenance_missing_error(tv, &asset.name));
                }
                Err(VerificationStatus::ApiError(e)) => {
                    if expected_provenance.is_some() || settings.provenance_api_failures_fatal {
                        return Err(jdx_err::err!("SLSA verification error for {tv}: {e}"));
                    }
                    warn!("SLSA provenance API failed for {tv}, skipping SLSA provenance: {e}");
                }
                Err(VerificationStatus::Error(e)) => {
                    // Error during verification - hard error
                    return Err(jdx_err::err!("SLSA verification error for {tv}: {e}"));
                }
            }
        }

        // If the lockfile, the registry or the tool expects provenance but no verification
        // succeeded, it's a downgrade attack
        if let Some(expected) = expected_provenance {
            return Err(jdx_err::err!(
                "Lockfile, mise registry or attestations_since requires {expected} provenance for {tv} but verification \
                 was not performed. This may indicate a downgrade attack. Enable the corresponding \
                 verification setting or update the lockfile."
            ));
        }

        Ok(None)
    }

    /// Try to verify GitHub artifact attestations. Returns:
    /// - Ok(true) if attestations exist and verified successfully
    /// - Ok(false) if attestations exist but verification failed
    /// - Err(NoAttestations) if no attestations found
    /// - Err(Error) if an error occurred during verification
    async fn try_verify_github_attestations(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        file_path: &std::path::Path,
        api_url: &str,
        tags: &[String],
    ) -> std::result::Result<bool, VerificationStatus> {
        ctx.pr
            .set_message("verify GitHub artifact attestations".to_string());

        // Parse owner/repo from the repo string
        let repo = self.repo();
        let parts: Vec<&str> = repo.split('/').collect();
        if parts.len() != 2 {
            return Err(VerificationStatus::Error(format!(
                "Invalid repo format: {repo}"
            )));
        }
        let (owner, repo_name) = (parts[0], parts[1]);

        match crate::github::sigstore::verify_attestation(
            file_path,
            owner,
            repo_name,
            tags,
            None, // We don't know the expected workflow
            Some(api_url),
            true,
        )
        .await
        {
            Ok(verified) => {
                if verified {
                    ctx.pr
                        .set_message("✓ GitHub artifact attestations verified".to_string());
                    debug!("GitHub artifact attestations verified successfully for {tv}");
                }
                Ok(verified)
            }
            Err(crate::github::sigstore::AttestationError::NoAttestations) => {
                Err(VerificationStatus::NoAttestations)
            }
            Err(e) if crate::github::sigstore::is_api_failure(&e) => {
                Err(VerificationStatus::ApiError(e.to_string()))
            }
            Err(e) => Err(VerificationStatus::Error(e.to_string())),
        }
    }

    async fn try_verify_slsa_archive_contents(
        &self,
        tv: &ToolVersion,
        file_path: &std::path::Path,
        provenance_path: &std::path::Path,
        additional_overlay: bool,
        signer: crate::github::sigstore::SlsaSignerIdentity<'_>,
    ) -> Result<bool> {
        let raw_opts = tv.request.options().literal();
        let format = if !additional_overlay
            && let Some(format_opt) = lookup_with_fallback(&raw_opts, "format")
        {
            file::ExtractionFormat::from_ext(&format_opt).unwrap_or(file::ExtractionFormat::Raw)
        } else {
            file::ExtractionFormat::from_file_name(
                &file_path.file_name().unwrap_or_default().to_string_lossy(),
            )
        };

        if !format.is_archive() {
            return Err(jdx_err::err!(
                "SLSA provenance subject mismatch and content-level fallback is only supported for archives"
            ));
        }

        let mut strip_components = if additional_overlay {
            None
        } else {
            lookup_platform_key(&raw_opts, "strip_components")
                .or_else(|| raw_opts.get_string("strip_components"))
                .and_then(|s| s.parse().ok())
        };
        if !additional_overlay
            && strip_components.is_none()
            && lookup_with_fallback(&raw_opts, "bin_path").is_none()
            && file::should_strip_components(file_path, format)?
        {
            strip_components = Some(1);
        }

        let contents =
            file::archive_content_files(file_path, format, strip_components.unwrap_or(0))?;
        let artifacts = contents
            .into_iter()
            .map(|content| crate::github::sigstore::SlsaArtifact {
                name: content.name,
                sha256: content.sha256,
            })
            .collect::<Vec<_>>();

        crate::github::sigstore::verify_slsa_provenance_artifacts(
            provenance_path,
            &artifacts,
            1u8,
            signer,
        )
        .await
        .map_err(|e| jdx_err::err!("content-level SLSA verification failed: {e}"))
    }

    /// Try to verify SLSA provenance. Returns:
    /// - Ok((true, Some(url))) if provenance exists and verified successfully
    /// - Ok((false, _)) if provenance exists but verification failed
    /// - Err(NoAttestations) if no provenance found
    /// - Err(Error) if an error occurred during verification
    async fn try_verify_slsa(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        file_path: &std::path::Path,
        asset: &ReleaseAsset,
        api_url: &str,
        verification: AssetVerification,
    ) -> std::result::Result<(bool, Option<String>), VerificationStatus> {
        let asset_name = asset.name.as_str();
        if self.is_gitlab() || self.is_forgejo() {
            return Err(VerificationStatus::NoAttestations);
        }

        ctx.pr.set_message("verify SLSA provenance".to_string());

        // Get the release to find provenance assets
        let repo = self.repo();
        let raw_opts = tv.request.options();
        let opts = self.options(&raw_opts);
        let (identity, issuer) = opts.slsa_signer_for(tv).ok_or_else(|| {
            VerificationStatus::Error("SLSA signer identity and issuer are missing".to_string())
        })?;
        let version = &tv.version;

        // Try to get the release (with version prefix support)
        let release = match self
            .release_for_asset(api_url, &repo, version, &opts, asset)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return Err(VerificationStatus::ApiError(format!(
                    "Failed to get release: {e}"
                )));
            }
        };
        let signer = crate::github::sigstore::SlsaSignerIdentity {
            identity: &identity,
            issuer: &issuer,
            source_repository: Some(&repo),
            source_tag: self.slsa_source_tag(tv, &opts, &release),
        };

        // Find the best provenance asset for the current platform
        let asset_names: Vec<String> = release.assets.iter().map(|a| a.name.clone()).collect();
        let current_platform = PlatformTarget::from_current();
        // Keep provenance aligned with the matching-selected binary at install
        // time, matching the selection used at lock time. Suppressed when
        // `asset_pattern` is set (it selects the binary, ignoring `matching`).
        let (matching, matching_regex) =
            opts.matching_for_provenance(&current_platform, verification.explicit_pattern);
        let picker = AssetPicker::with_libc(
            current_platform.os_name().to_string(),
            current_platform.arch_name().to_string(),
            opts.libc_for_provenance(
                &current_platform,
                verification.explicit_pattern,
                asset_name,
                &self.preferred_asset_name(),
            )
            .map_err(|e| VerificationStatus::Error(e.to_string()))?,
        )
        .with_preferred_name(self.preferred_asset_name())
        .with_matching(matching.unwrap_or_default())
        .with_matching_regex(matching_regex.unwrap_or_default());

        let provenance_name = match pick_slsa_provenance(&picker, &asset_names, asset_name) {
            Some(name) => name,
            None => return Err(VerificationStatus::NoAttestations),
        };

        let provenance_asset = release
            .assets
            .iter()
            .find(|a| a.name == provenance_name)
            .expect("provenance asset should exist since we found its name");

        // Download the provenance file under a fixed name in a directory of its own.
        // The release chooses the asset's name: next to the artifact, a name equal to
        // the artifact's (or `provenance/../<artifact>`) would replace the file whose
        // checksum was just verified, and more `..` would write outside the download
        // directory.
        let provenance_dir = tempfile::tempdir_in(tv.download_path()).map_err(|e| {
            VerificationStatus::Error(format!("Failed to create provenance directory: {e}"))
        })?;
        let provenance_path = provenance_dir.path().join("provenance");

        ctx.pr
            .set_message(format!("fetch {}", provenance_asset.name));
        if let Err(e) = HTTP
            .download_file(
                &provenance_asset.browser_download_url,
                &provenance_path,
                Some(ctx.pr.as_ref()),
            )
            .await
        {
            return Err(VerificationStatus::ApiError(format!(
                "Failed to download provenance: {e}"
            )));
        }

        ctx.pr.set_message("verify SLSA provenance".to_string());

        // Verify the provenance
        let provenance_download_url = provenance_asset.browser_download_url.clone();
        match crate::github::sigstore::verify_slsa_provenance(
            file_path,
            &provenance_path,
            1, // Minimum SLSA level
            signer,
        )
        .await
        {
            Ok(verified) => {
                if verified {
                    debug!("SLSA provenance verified successfully for {tv}");
                    Ok((true, Some(provenance_download_url)))
                } else {
                    Ok((false, None))
                }
            }
            Err(e) => {
                if crate::github::sigstore::is_slsa_subject_mismatch(&e) {
                    debug!(
                        "SLSA provenance did not cover downloaded artifact for {tv}; trying archive content subjects: {e}"
                    );
                    match self
                        .try_verify_slsa_archive_contents(
                            tv,
                            file_path,
                            &provenance_path,
                            verification.additional_overlay,
                            signer,
                        )
                        .await
                    {
                        Ok(true) => {
                            debug!(
                                "SLSA provenance verified archive contents successfully for {tv}"
                            );
                            Ok((true, Some(provenance_download_url)))
                        }
                        Ok(false) => Ok((false, None)),
                        Err(content_err) => Err(VerificationStatus::Error(content_err.to_string())),
                    }
                } else if is_slsa_format_issue(&e) {
                    debug!("SLSA provenance file not in verifiable format for {tv}: {e}");
                    Err(VerificationStatus::NoAttestations)
                } else {
                    Err(VerificationStatus::Error(e.to_string()))
                }
            }
        }
    }
}

/// Prefer provenance explicitly attached to the selected release asset. This is
/// important when `asset_pattern` intentionally selects an asset for a platform
/// other than the host. Fall back to the existing platform-aware picker for
/// shared provenance files and releases without an exact sidecar. The selected
/// asset is never its own provenance, even when its name looks like one.
fn pick_slsa_provenance(
    picker: &AssetPicker,
    assets: &[String],
    selected_asset: &str,
) -> Option<String> {
    let sidecar = format!("{selected_asset}.intoto.jsonl");
    assets
        .iter()
        .find(|asset| asset.eq_ignore_ascii_case(&sidecar))
        .cloned()
        .or_else(|| {
            let others = assets
                .iter()
                .filter(|asset| !asset.eq_ignore_ascii_case(selected_asset))
                .cloned()
                .collect::<Vec<_>>();
            picker.pick_best_provenance(&others)
        })
}

/// Templates a string pattern with version and target platform values
fn template_string_for_target(template: &str, tv: &ToolVersion, target: &PlatformTarget) -> String {
    let version = &tv.version;
    let os = target.os_name();
    let arch = target.arch_name();

    // Map to common naming conventions
    let darwin_os = if os == "macos" { "darwin" } else { os };
    let amd64_arch = match arch {
        "x64" => "amd64",
        _ => arch, // arm64 stays as "arm64" in amd64/arm64 convention
    };
    let x86_64_arch = match arch {
        "x64" => "x86_64",
        "arm64" => "aarch64",
        _ => arch,
    };
    // GNU-style arch: x64 -> x86_64, arm64 stays arm64 (used by opam, etc.)
    let gnu_arch = match arch {
        "x64" => "x86_64",
        _ => arch,
    };

    // Check for legacy {placeholder} syntax (any of the supported placeholders)
    const LEGACY_NAMES: [&str; 7] = [
        "version",
        "os",
        "arch",
        "darwin_os",
        "amd64_arch",
        "x86_64_arch",
        "gnu_arch",
    ];
    let has_legacy_placeholder = LEGACY_NAMES.iter().any(|name| {
        template.contains(&format!("{{{name}}}")) && !template.contains(&format!("{{{{{name}}}}}"))
    });

    if has_legacy_placeholder {
        deprecated_at!(
            "2026.3.0",
            "2027.3.0",
            "legacy-version-template",
            "Use Tera syntax (e.g., {{{{ version }}}}) instead of legacy {{version}} in templates"
        );
    }
    // Legacy support: replace {placeholder} patterns
    let legacy_replace = || {
        template
            .replace("{version}", version)
            .replace("{os}", os)
            .replace("{arch}", arch)
            .replace("{darwin_os}", darwin_os)
            .replace("{amd64_arch}", amd64_arch)
            .replace("{x86_64_arch}", x86_64_arch)
            .replace("{gnu_arch}", gnu_arch)
    };

    if !crate::tera::contains_template_syntax(template) {
        return if has_legacy_placeholder {
            legacy_replace()
        } else {
            template.to_string()
        };
    }
    // A template with Tera syntax as well, such as text that the config-load render escaped,
    // takes its legacy placeholders through the same render, which also turns that text back
    // into the data it was.
    let source = if has_legacy_placeholder {
        crate::backend::static_helpers::legacy_placeholders_as_tera(template, &LEGACY_NAMES, false)
    } else {
        template.to_string()
    };

    // Use Tera rendering for templates
    let mut ctx = crate::tera::BASE_CONTEXT.clone();
    ctx.insert("version", version);
    ctx.insert("os", os);
    ctx.insert("arch", arch);
    ctx.insert("darwin_os", darwin_os);
    ctx.insert("amd64_arch", amd64_arch);
    ctx.insert("x86_64_arch", x86_64_arch);
    ctx.insert("gnu_arch", gnu_arch);

    let mut tera = crate::tera::get_tera_v2(None);
    // Register target-aware os() and arch() functions that use the target platform
    // instead of the compile-time platform
    let make_remapping_fn = |value: String| {
        move |args: tera::Kwargs, _: &tera::State| -> tera::TeraResult<tera::Value> {
            if let Some(s) = args.get::<&str>(&value)? {
                Ok(tera::Value::from(s))
            } else {
                Ok(tera::Value::from(value.clone()))
            }
        }
    };
    tera.register_function("os", make_remapping_fn(os.to_string()));
    tera.register_function("arch", make_remapping_fn(arch.to_string()));

    match crate::tera::render_str_v2(&mut tera, &source, &ctx) {
        Ok(rendered) => rendered,
        Err(e) => {
            warn!("Failed to render template '{}': {}", template, e);
            if has_legacy_placeholder {
                legacy_replace()
            } else {
                template.to_string()
            }
        }
    }
}

#[cfg(test)]
mod release_tag_tests {
    use super::*;

    fn release(tag: &str, day: u8, prerelease: bool) -> github::ReleaseVersion {
        github::ReleaseVersion {
            tag_name: tag.into(),
            released_at: Some(format!("2026-01-{day:02}T00:00:00Z")),
            prerelease,
            has_assets: false,
        }
    }

    fn select(query: &str, cutoff: Option<u8>, in_use: Option<&str>) -> Result<String> {
        // newest first, as GitHub lists them
        let releases = [
            release("v3.0.0-rc.1", 9, true),
            release("v2.1.0", 8, false),
            release("v1.5.1", 6, false),
            release("v2.0.0", 4, false),
            release("v1.5.0", 2, false),
        ];
        let cutoff = cutoff.map(|day| {
            format!("2026-01-{day:02}T00:00:00Z")
                .parse::<Timestamp>()
                .unwrap()
        });
        UnifiedGitBackend::from_arg(BackendArg::from("github:o/r")).select_release_tag(
            &releases,
            query,
            cutoff,
            in_use,
            Some("v2.1.0"),
        )
    }

    #[test]
    fn a_version_selects_a_release() {
        assert_eq!(select("latest", None, None).unwrap(), "v2.1.0");
        assert_eq!(select("2", None, None).unwrap(), "v2.1.0");
        assert_eq!(select("1", None, None).unwrap(), "v1.5.1");
        assert_eq!(select("1.5.0", None, None).unwrap(), "v1.5.0");
        assert_eq!(select("3.0.0-rc.1", None, None).unwrap(), "v3.0.0-rc.1");
        assert!(select("4", None, None).is_err());
    }

    #[test]
    fn latest_does_not_name_a_release_tagged_latest() {
        let releases = [
            release("latest", 9, false),
            release("v2.0.0", 4, false),
            release("v1.0.0", 2, false),
        ];
        let select = |cutoff: Option<&str>, marked| {
            UnifiedGitBackend::from_arg(BackendArg::from("github:o/r")).select_release_tag(
                &releases,
                "latest",
                cutoff.map(|c| c.parse::<Timestamp>().unwrap()),
                None,
                marked,
            )
        };
        assert_eq!(select(None, Some("v2.0.0")).unwrap(), "v2.0.0");
        assert_eq!(select(None, None).unwrap(), "v2.0.0");
        assert_eq!(
            select(Some("2026-01-03T00:00:00Z"), None).unwrap(),
            "v1.0.0"
        );
        // the repository's own choice stands, once old enough
        assert_eq!(select(None, Some("latest")).unwrap(), "latest");
        let held = select(Some("2026-01-05T00:00:00Z"), Some("latest"));
        assert_eq!(held.unwrap(), "v2.0.0");
    }

    #[test]
    fn latest_follows_a_marked_release_without_a_number() {
        let releases = [
            release("dev-2026-01a", 9, false),
            release("v1.0.0", 2, false),
        ];
        let select = |cutoff: Option<&str>| {
            UnifiedGitBackend::from_arg(BackendArg::from("github:o/r")).select_release_tag(
                &releases,
                "latest",
                cutoff.map(|c| c.parse::<Timestamp>().unwrap()),
                None,
                Some("dev-2026-01a"),
            )
        };
        assert_eq!(select(None).unwrap(), "dev-2026-01a");
        assert_eq!(select(Some("2026-01-05T00:00:00Z")).unwrap(), "v1.0.0");
    }

    #[test]
    fn latest_keeps_a_release_in_use_while_the_new_mark_is_too_new() {
        let releases = [
            release("dev-2026-01b", 9, false),
            release("dev-2026-01a", 4, false),
            release("v1.0.0", 2, false),
        ];
        let select = |cutoff: &str| {
            UnifiedGitBackend::from_arg(BackendArg::from("github:o/r")).select_release_tag(
                &releases,
                "latest",
                Some(cutoff.parse::<Timestamp>().unwrap()),
                Some("dev-2026-01a"),
                Some("dev-2026-01b"),
            )
        };
        assert_eq!(select("2026-01-05T00:00:00Z").unwrap(), "dev-2026-01a");
        // even where the one in use is itself too new
        assert_eq!(select("2026-01-03T00:00:00Z").unwrap(), "dev-2026-01a");
        assert_eq!(select("2026-01-10T00:00:00Z").unwrap(), "dev-2026-01b");
    }

    #[test]
    fn an_older_exact_release_wins_over_a_newer_longer_one() {
        // as on a list long enough to put `v2` pages back
        let releases = [release("v2.1.0", 8, false), release("v2", 2, false)];
        let tag = UnifiedGitBackend::from_arg(BackendArg::from("github:o/r"))
            .select_release_tag(&releases, "2", None, None, None);
        assert_eq!(tag.unwrap(), "v2");
    }

    #[test]
    fn releases_a_cut_short_listing_lacks_are_asked_for() {
        let mut releases = vec![release("v2.1.0", 8, false)];
        let tags = unlisted_tags("o/r", &releases, true, "2", Some("v1.9.0"));
        assert_eq!(tags, ["2", "v2", "r@2", "o/r@2", "v1.9.0"]);
        // what is found there then wins over the newer longer matches
        list_release(&mut releases, release("v2", 2, false));
        let tag = UnifiedGitBackend::from_arg(BackendArg::from("github:o/r"))
            .select_release_tag(&releases, "2", None, None, None);
        assert_eq!(tag.unwrap(), "v2");
        let others = unlisted_tags("o/r", &releases, true, "2", Some("v2"));
        assert_eq!(others, ["2", "r@2", "o/r@2"]);
    }

    #[test]
    fn latest_keeps_a_release_in_use_that_the_listing_lacks() {
        let mut releases = vec![release("v1.0.0", 2, false)];
        let tags = unlisted_tags("o/r", &releases, false, "latest", Some("dev-a"));
        assert_eq!(tags, ["dev-a"]);
        list_release(&mut releases, release("dev-a", 6, false));
        // the marked release is older, and the one in use too new to take
        let cutoff = "2026-01-03T00:00:00Z".parse::<Timestamp>().unwrap();
        let tag = UnifiedGitBackend::from_arg(BackendArg::from("github:o/r")).select_release_tag(
            &releases,
            "latest",
            Some(cutoff),
            Some("dev-a"),
            Some("v1.0.0"),
        );
        assert_eq!(tag.unwrap(), "dev-a");
    }

    #[test]
    fn a_version_written_with_a_v_names_the_same_releases() {
        let releases = [release("r@2.1.0", 8, false), release("r@2", 2, false)];
        let tag = UnifiedGitBackend::from_arg(BackendArg::from("github:o/r"))
            .select_release_tag(&releases, "v2", None, None, None);
        assert_eq!(tag.unwrap(), "r@2");
        assert_eq!(select("v1", None, None).unwrap(), "v1.5.1");
        let tags = unlisted_tags("o/r", &[], true, "v2", None);
        assert_eq!(tags, ["2", "v2", "r@2", "o/r@2"]);
    }

    #[test]
    fn a_release_in_use_stays_however_the_list_is_ordered() {
        // listed in an order its dates don't follow
        let mut releases = vec![release("v2", 2, false), release("v3", 8, false)];
        list_release(&mut releases, release("v1", 3, false));
        let cutoff = "2026-01-05T00:00:00Z".parse::<Timestamp>().unwrap();
        let tag = UnifiedGitBackend::from_arg(BackendArg::from("github:o/r")).select_release_tag(
            &releases,
            "latest",
            Some(cutoff),
            Some("v3"),
            Some("v1"),
        );
        assert_eq!(tag.unwrap(), "v3");
    }

    #[test]
    fn a_whole_listing_names_every_release() {
        let releases = [release("v2.1.0", 8, false)];
        assert!(unlisted_tags("o/r", &releases, false, "2", Some("v2.1.0")).is_empty());
    }

    #[test]
    fn an_added_release_goes_where_its_date_puts_it() {
        let mut releases = vec![release("v2", 4, false), release("v1", 2, false)];
        for (tag, day) in [("v3", 8), ("v0", 1), ("v1.5", 3), ("v2", 4)] {
            list_release(&mut releases, release(tag, day, false));
        }
        let tags = releases.iter().map(|r| r.tag_name.as_str());
        assert_eq!(tags.collect::<Vec<_>>(), ["v3", "v2", "v1.5", "v1", "v0"]);
    }

    #[test]
    fn a_cutoff_holds_back_new_releases() {
        assert_eq!(select("2", Some(5), None).unwrap(), "v2.0.0");
        assert!(select("2", Some(3), None).is_err());
        // named in full
        assert_eq!(select("2.1.0", Some(3), None).unwrap(), "v2.1.0");
    }

    #[test]
    fn a_cutoff_never_moves_back_past_the_release_in_use() {
        assert_eq!(select("2", Some(5), Some("v2.1.0")).unwrap(), "v2.1.0");
        assert_eq!(select("2", Some(3), Some("v2.1.0")).unwrap(), "v2.1.0");
        // an older one in use still moves up to what is old enough
        assert_eq!(select("2", Some(5), Some("v2.0.0")).unwrap(), "v2.0.0");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::static_helpers::try_release_tags;
    use crate::toolset::ToolSource;

    /// An install recording an asset it downloaded through a login keeps its
    /// md5 pin from mise.lock through `record_release_asset`; the pin taken
    /// after the download replaces it by the archive's sha256, as aqua's does,
    /// for the main asset and an additional one, since `mise lock` could not
    /// fetch the URL recorded without the login.
    #[test]
    fn test_install_pins_a_weak_checksum_downloaded_through_a_login() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("t.tar.gz");
        std::fs::write(&archive, b"artifact").unwrap();
        let sha256 = format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&archive, None).unwrap()
        );
        let md5 = "md5:8e5b948a454515dbabfc7eb718daa52f";
        let login = "https://ci:token@ghe.example/o/t/releases/download/v1/t.tar.gz";
        let plain = "https://ghe.example/o/t/releases/download/v1/t.tar.gz";
        let asset = ReleaseAsset {
            name: "t.tar.gz".to_string(),
            url: login.to_string(),
            url_api: String::new(),
            digest: None,
            release_tag: None,
        };

        let mut info = PlatformInfo {
            checksum: Some(md5.to_string()),
            checksum_source: Some(ChecksumSource::VersionsHost),
            ..Default::default()
        };
        record_release_asset(&mut info, &asset, None);
        assert_eq!(info.checksum.as_deref(), Some(md5));
        forget_locked_login(&mut info, login, &archive).unwrap();
        assert_eq!(info.url.as_deref(), Some(plain));
        assert_eq!(info.checksum.as_deref(), Some(sha256.as_str()));
        assert_eq!(info.checksum_source, None);

        let mut artifact = ArtifactInfo {
            url: plain.to_string(),
            checksum: Some(md5.to_string()),
            ..Default::default()
        };
        pin_download_with_login(
            &mut artifact.checksum,
            &mut artifact.checksum_source,
            login,
            &archive,
        )
        .unwrap();
        assert_eq!(artifact.checksum.as_deref(), Some(sha256.as_str()));
        // A download without a login keeps the pin it was checked against.
        let mut checksum = Some(md5.to_string());
        pin_download_with_login(&mut checksum, &mut None, plain, &archive).unwrap();
        assert_eq!(checksum.as_deref(), Some(md5));
    }

    /// A Forgejo attachment URL is built from `api_url`, login included. The
    /// lockfile records it without the login, and a locked install puts the
    /// login back only on the configured API's server.
    #[tokio::test]
    async fn test_forgejo_lockfile_url_api_has_no_login() {
        let api_url = "https://user:pass@forgejo.example/api/v1";
        let asset = ReleaseAsset {
            name: "t.tar.gz".to_string(),
            url: "https://forgejo.example/o/t/releases/download/v1/t.tar.gz".to_string(),
            url_api: format!("{}/attachments/1234", api_url.replace("/api/v1", "")),
            digest: Some("sha256:aaaa".to_string()),
            release_tag: None,
        };
        let locked = "https://forgejo.example/attachments/1234";

        // `mise install`
        let mut info = PlatformInfo::default();
        record_release_asset(&mut info, &asset, None);
        assert_eq!(info.url_api.as_deref(), Some(locked));
        assert_eq!(info.url.as_deref(), Some(asset.url.as_str()));

        // `mise lock`, with a digest so nothing is downloaded
        let (url, url_api, checksum) =
            lock_urls_of(&asset, |_| unreachable!("nothing is downloaded"))
                .await
                .unwrap();
        assert_eq!(url_api.as_deref(), Some(locked));
        assert_eq!(url, asset.url);
        assert_eq!(checksum.as_deref(), Some("sha256:aaaa"));

        let logins = ConfiguredLogins {
            direct: None,
            api: Some(url::Url::parse(api_url).unwrap()),
        };
        assert_eq!(logins.additional_api(locked), asset.url_api);
        assert_eq!(
            logins.primary(&asset.url, locked),
            (asset.url.clone(), asset.url_api.clone())
        );
        for other in [
            "https://other.example/attachments/1234",
            "http://forgejo.example/attachments/1234",
            "https://forgejo.example:8443/attachments/1234",
            "https://own:login@forgejo.example/attachments/1234",
        ] {
            assert_eq!(logins.additional_api(other), other);
        }
        assert_eq!(logins.additional_api(""), "");
    }

    /// `api_url` and the direct `url` option can hold different logins on one
    /// server. A URL from mise.lock gets back only the login of the configured
    /// URL of its own role.
    #[test]
    fn test_locked_urls_get_the_login_of_their_own_role() {
        let logins = ConfiguredLogins {
            direct: Some(url::Url::parse("https://dl:one@forge.example/files/t-1.tar.gz").unwrap()),
            api: Some(url::Url::parse("https://api:two@forge.example/api/v1").unwrap()),
        };
        // A direct `url` asset records that URL as its `url` and `url_api`.
        let direct = "https://forge.example/files/t-1.tar.gz";
        let with_direct_login = "https://dl:one@forge.example/files/t-1.tar.gz";
        assert_eq!(
            logins.primary(direct, direct),
            (with_direct_login.to_string(), with_direct_login.to_string())
        );
        // A release asset's API URL gets the API login, never the direct one.
        let attachment = "https://forge.example/attachments/1";
        assert_eq!(
            logins.additional_api(attachment),
            "https://api:two@forge.example/attachments/1"
        );
        let release = "https://forge.example/o/t/releases/download/v1/t.tar.gz";
        assert_eq!(
            logins.primary(release, attachment).1,
            "https://api:two@forge.example/attachments/1"
        );
        // Without a direct `url`, a download URL gets no login.
        let api_only = ConfiguredLogins {
            direct: None,
            ..logins
        };
        assert_eq!(api_only.primary(direct, direct).0, direct);
    }

    /// `mise lock` hashes an asset with no digest whose URLs hold a login when it
    /// resolves it, since the URLs it records have no login. It downloads it as the
    /// install does: from the URL the install picks, with the forge headers for that
    /// URL. Only the recorded URLs leave the login out.
    #[test]
    fn test_lock_hashes_a_login_asset_with_the_install_headers() {
        let _guard = crate::test::SettingsGuard::lock();
        for mode in ["generate", "merge"] {
            let mut settings =
                <crate::config::settings::SettingsPartial as confique::Layer>::empty();
            settings.lockfile_mode = Some(mode.to_string());
            Settings::reset(Some(settings));
            lock_hashes_a_login_asset_with_the_install_headers();
        }
    }

    fn lock_hashes_a_login_asset_with_the_install_headers() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut server = mockito::Server::new_async().await;
                let mock = server
                    .mock("GET", "/attachments/1")
                    .match_header("private-token", "secret")
                    .with_body("artifact")
                    .create_async()
                    .await;
                let base = server.url();
                let with_login = base.replace("http://", "http://user:pass@");
                let asset = ReleaseAsset {
                    name: "t.tar.gz".to_string(),
                    url: format!("{base}/o/t/releases/download/v1/t.tar.gz"),
                    url_api: format!("{with_login}/attachments/1"),
                    digest: None,
                    release_tag: None,
                };
                let asked = std::sync::Mutex::new(Vec::new());
                let (url, url_api, checksum) = lock_urls_of(&asset, |url| {
                    asked.lock().unwrap().push(url.to_string());
                    let mut headers = reqwest::header::HeaderMap::new();
                    headers.insert("private-token", "secret".parse().unwrap());
                    Ok(headers)
                })
                .await
                .unwrap();
                mock.assert_async().await;
                assert_eq!(*asked.lock().unwrap(), vec![asset.url_api.clone()]);
                assert_eq!(
                    checksum.as_deref(),
                    Some("sha256:c7c5c1d70c5dec4416ab6158afd0b223ef40c29b1dc1f97ed9428b94d4cadb1c")
                );
                assert_eq!(url, asset.url);
                assert_eq!(url_api, Some(format!("{base}/attachments/1")));
            });
    }

    #[test]
    fn test_mirrored_digest_is_recorded_but_not_a_download_pin() {
        let asset = |url_api: &str| ReleaseAsset {
            name: "b.tar.gz".to_string(),
            url: "https://github.com/acme/b/releases/download/v1/b.tar.gz".to_string(),
            url_api: url_api.to_string(),
            digest: Some("sha256:aaaa".to_string()),
            release_tag: Some("v1".to_string()),
        };

        // mise-versions supplied this asset, digest included: the digest is
        // still compared after the download, but a kept file is not served by it.
        let mirrored = "https://api.github.com/repos/acme/b/releases/assets/9001";
        crate::versions_host::remember_mirrored_asset_api_url(mirrored);
        let mut info = PlatformInfo::default();
        assert_eq!(
            record_release_asset(&mut info, &asset(mirrored), None),
            None
        );
        assert_eq!(info.checksum.as_deref(), Some("sha256:aaaa"));

        // GitHub's own digest (private repos, `use_versions_host = false`) is.
        let direct = "https://api.github.com/repos/acme/b/releases/assets/9002";
        let mut info = PlatformInfo::default();
        assert_eq!(
            record_release_asset(&mut info, &asset(direct), None).as_deref(),
            Some("sha256:aaaa")
        );

        // A tool option or lockfile checksum wins, and the lockfile's is kept.
        let mut info = PlatformInfo {
            checksum: Some("sha256:bbbb".to_string()),
            ..Default::default()
        };
        assert_eq!(
            record_release_asset(&mut info, &asset(mirrored), Some("sha256:bbbb".into()))
                .as_deref(),
            Some("sha256:bbbb")
        );
        assert_eq!(info.checksum.as_deref(), Some("sha256:bbbb"));
    }

    #[test]
    fn test_lock_marks_a_mise_versions_digest() {
        let asset = |url_api: &str| ReleaseAsset {
            name: "c.tar.gz".to_string(),
            url: "https://github.com/acme/c/releases/download/v1/c.tar.gz".to_string(),
            url_api: url_api.to_string(),
            digest: Some("sha256:cccc".to_string()),
            release_tag: Some("v1".to_string()),
        };
        let mirrored = "https://api.github.com/repos/acme/c/releases/assets/9101";
        crate::versions_host::remember_mirrored_asset_api_url(mirrored);
        assert_eq!(
            locked_digest_source(&asset(mirrored), false),
            Some(ChecksumSource::VersionsHost)
        );
        // Lock-time provenance verification downloaded it and checked it.
        assert_eq!(locked_digest_source(&asset(mirrored), true), None);
        // GitHub's own digest.
        let direct = "https://api.github.com/repos/acme/c/releases/assets/9102";
        assert_eq!(locked_digest_source(&asset(direct), false), None);
    }

    /// `mise lock` hashes and checks an asset on a custom API where a locked
    /// install of the entry it writes downloads it: the same URL, with the same
    /// login and forge headers. That holds for the asset `mise lock` works with
    /// (the one it downloads to hash or verify), and for the old md5 or sha1
    /// pin check. Each case is checked for the primary asset and for an
    /// additional artifact:
    /// - the old entry held a login only in its browser URL: the API
    ///   attachment is checked, not the browser URL;
    /// - the old entry recorded a login of its own: it is not sent, the
    ///   configured `api_url` login is;
    /// - the release gives the API URL without the login of `api_url`: it is
    ///   put back, as the locked install puts it back;
    /// - `api_url` is on another port: its login is not added;
    /// - a GitLab release link holds a login of its own, which no
    ///   configuration puts back: it is downloaded without it, as the install
    ///   downloads it, and pinned by what that download returned.
    #[tokio::test]
    async fn test_lock_downloads_what_the_locked_install_downloads() {
        use crate::lockfile::generate::{api_only_download_url, old_pin_download};
        let mut server = mockito::Server::new_async().await;
        // The release link's own login is never sent: a request with it gets
        // mockito's 501. A path of its own keeps a download kept by an earlier
        // run from answering the first request. The second can be answered
        // from the first, as it would be for the install.
        let path = unique_mock_path("t.tar.gz");
        let link = server
            .mock("GET", path.as_str())
            .match_header("authorization", mockito::Matcher::Missing)
            .with_body("artifact")
            .expect_at_least(1)
            .create_async()
            .await;
        let link_url = format!("{}{path}", server.url());
        let link_with_login = link_url.replace("http://", "http://link:secret@");
        let artifact = "sha256:c7c5c1d70c5dec4416ab6158afd0b223ef40c29b1dc1f97ed9428b94d4cadb1c";
        struct Case {
            backend: &'static str,
            api_url: &'static str,
            url: String,
            url_api: String,
            old_url: String,
            old_api: String,
            expected: String,
            digest: &'static str,
        }
        let case = |backend, api_url, [url, url_api, old_url, old_api, expected]: [&str; 5]| Case {
            backend,
            api_url,
            url: url.to_string(),
            url_api: url_api.to_string(),
            old_url: old_url.to_string(),
            old_api: old_api.to_string(),
            expected: expected.to_string(),
            digest: "sha256:aaaa",
        };
        let cases = [
            case(
                "github:o/r",
                "https://ghe.example/api/v3",
                [
                    "https://ghe.example/o/r/releases/download/v1/t.tar.gz",
                    "https://ghe.example/api/v3/repos/o/r/releases/assets/1",
                    "https://ci:old@ghe.example/o/r/releases/download/v1/t.tar.gz",
                    "https://ghe.example/api/v3/repos/o/r/releases/assets/1",
                    "https://ghe.example/api/v3/repos/o/r/releases/assets/1",
                ],
            ),
            case(
                "forgejo:o/r",
                "https://ci:token@forge.example/api/v1",
                [
                    "https://forge.example/o/r/releases/download/v1/t.tar.gz",
                    "https://ci:token@forge.example/api/v1/repos/o/r/releases/1/assets/2",
                    "https://forge.example/o/r/releases/download/v1/t.tar.gz",
                    "https://ci:old@forge.example/api/v1/repos/o/r/releases/1/assets/2",
                    "https://ci:token@forge.example/api/v1/repos/o/r/releases/1/assets/2",
                ],
            ),
            case(
                "github:o/r",
                "https://ci:token@ghe.example/api/v3",
                [
                    "https://ghe.example/o/r/releases/download/v1/t.tar.gz",
                    "https://ghe.example/api/v3/repos/o/r/releases/assets/1",
                    "https://ghe.example/o/r/releases/download/v1/t.tar.gz",
                    "https://ci:old@ghe.example/api/v3/repos/o/r/releases/assets/1",
                    "https://ci:token@ghe.example/api/v3/repos/o/r/releases/assets/1",
                ],
            ),
            case(
                "gitlab:o/r",
                "https://ci:token@gitlab.example/api/v4",
                [
                    "https://gitlab.example/o/r/-/releases/v1/downloads/t.tar.gz",
                    "https://gitlab.example/api/v4/projects/1/packages/generic/t/v1/t.tar.gz",
                    "https://ci:old@gitlab.example/o/r/-/releases/v1/downloads/t.tar.gz",
                    "https://gitlab.example/api/v4/projects/1/packages/generic/t/v1/t.tar.gz",
                    "https://ci:token@gitlab.example/api/v4/projects/1/packages/generic/t/v1/t.tar.gz",
                ],
            ),
            case(
                "github:o/r",
                "https://ci:token@ghe.example:8443/api/v3",
                [
                    "https://ghe.example/o/r/releases/download/v1/t.tar.gz",
                    "https://ghe.example/api/v3/repos/o/r/releases/assets/1",
                    "https://ghe.example/o/r/releases/download/v1/t.tar.gz",
                    "https://ci:old@ghe.example/api/v3/repos/o/r/releases/assets/1",
                    "https://ghe.example/api/v3/repos/o/r/releases/assets/1",
                ],
            ),
            Case {
                digest: artifact,
                ..case(
                    "gitlab:o/r",
                    "https://gitlab.example/api/v4",
                    [
                        "https://gitlab.example/o/r/-/releases/v1/downloads/t.tar.gz",
                        &link_with_login,
                        "https://gitlab.example/o/r/-/releases/v1/downloads/t.tar.gz",
                        &link_with_login,
                        &link_url,
                    ],
                )
            },
        ];
        for case in cases {
            let backend = UnifiedGitBackend::from_arg(BackendArg::from(case.backend));
            let logins = ConfiguredLogins {
                direct: None,
                api: url::Url::parse(case.api_url)
                    .ok()
                    .filter(|url| !url.username().is_empty()),
            };
            let headers_for = |url: &str| backend.forge_headers(url, case.api_url);
            for primary in [true, false] {
                // `mise lock` resolves the asset from the release. Its digest
                // keeps `lock_urls_of` from downloading it.
                let asset = ReleaseAsset {
                    name: "t.tar.gz".to_string(),
                    url: case.url.clone(),
                    url_api: case.url_api.clone(),
                    digest: Some(case.digest.to_string()),
                    release_tag: None,
                };
                let (locked, probed) = locked_lock_asset(asset, &logins, primary, headers_for)
                    .await
                    .unwrap();
                assert_eq!(probed, case.digest == artifact, "{}", case.backend);
                assert_eq!(locked.digest.as_deref(), Some(case.digest));
                let (url, url_api, _) = lock_urls_of(&locked, |_| unreachable!("not downloaded"))
                    .await
                    .unwrap();
                let url_api = url_api.unwrap_or_default();
                let (download_url, download_url_api, download_headers) =
                    backend.lock_download(&locked, case.api_url).unwrap();

                // A locked install of the entry `mise lock` wrote.
                let installed = if primary {
                    logins.locked_primary(&url, &url_api)
                } else {
                    logins.locked_additional(&url, &url_api)
                };
                let (install_url, install_headers) =
                    asset_download(&installed, headers_for).await.unwrap();
                assert_eq!(install_url, case.expected, "{}", case.backend);
                // `mise lock` downloads the asset the install downloads.
                assert_eq!(
                    asset_download(&locked, headers_for).await.unwrap(),
                    (install_url.clone(), install_headers.clone())
                );

                // `mise lock` checking an old pin.
                let (check_url, check_api, check_headers) = old_pin_download(
                    (&case.old_url, Some(&case.old_api)),
                    api_only_download_url(download_url.as_ref(), download_url_api.as_ref()),
                    (Some(&url), Some(&url_api)),
                    download_headers.as_ref(),
                );
                assert_eq!(check_url, install_url, "{}", case.backend);
                assert_eq!(check_api.as_deref(), Some(install_url.as_str()));
                assert_eq!(
                    check_headers,
                    Some(&crate::lockfile::DownloadHeaders::Client(install_headers))
                );
            }
        }
        link.assert_async().await;
    }

    /// A release link whose server needs the login only the release gives
    /// fails `mise lock`, before the entry is written: a locked install would
    /// download it without that login. The error does not show the login.
    #[tokio::test]
    async fn test_lock_fails_for_a_login_no_locked_install_has() {
        let mut server = mockito::Server::new_async().await;
        let path = unique_mock_path("t.tar.gz");
        let link = server
            .mock("GET", path.as_str())
            .match_header("authorization", mockito::Matcher::Missing)
            .with_status(401)
            .expect(1)
            .create_async()
            .await;
        let link_with_login =
            format!("{}{path}", server.url()).replace("http://", "http://link:secret@");
        let asset = ReleaseAsset {
            name: "t.tar.gz".to_string(),
            url: "https://gitlab.example/o/r/-/releases/v1/downloads/t.tar.gz".to_string(),
            url_api: link_with_login,
            digest: None,
            release_tag: None,
        };
        let err = locked_lock_asset(asset, &ConfiguredLogins::default(), true, |_| {
            Ok(reqwest::header::HeaderMap::new())
        })
        .await
        .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("mise.lock does not record"), "{err}");
        assert!(!err.contains("secret"), "{err}");
        link.assert_async().await;
    }

    /// An install downloads a release asset as the release gives it, login
    /// included. When a URL holds a login nothing in the configuration puts
    /// back (a GitLab release link's), its entry is marked with what a locked
    /// install of it downloads: the URLs without that login, and the forge
    /// and `api_url` whose token goes with them. A login `api_url` gives back,
    /// or an asset with none, leaves no mark.
    #[test]
    fn test_install_marks_a_release_login_asset_with_the_locked_download() {
        let link = ReleaseAsset {
            name: "t.tar.gz".to_string(),
            url: "https://gitlab.example/o/r/-/releases/v1/downloads/t.tar.gz".to_string(),
            url_api: "https://link:secret@files.example/t.tar.gz".to_string(),
            digest: Some("sha256:aaaa".to_string()),
            release_tag: Some("v1".to_string()),
        };
        let api_url = "https://gitlab.example/api/v4";
        let none = ConfiguredLogins::default();
        for primary in [true, false] {
            let download = locked_download_of(&link, &none, primary, &BackendType::Gitlab, api_url)
                .expect("marked with the locked download");
            assert_eq!(download.name, link.name);
            assert_eq!(download.url.as_str(), link.url);
            assert_eq!(download.url_api.as_str(), "https://files.example/t.tar.gz");
            assert_eq!(download.api_url.as_str(), api_url);
            assert_eq!(download.forge, BackendType::Gitlab);
        }

        let api = ConfiguredLogins {
            direct: None,
            api: Some(url::Url::parse("https://link:secret@files.example/api/v4").unwrap()),
        };
        for primary in [true, false] {
            assert!(
                locked_download_of(&link, &api, primary, &BackendType::Gitlab, api_url).is_none()
            );
        }
        let plain = ReleaseAsset {
            url_api: "https://files.example/t.tar.gz".to_string(),
            ..link.clone()
        };
        assert!(locked_download_of(&plain, &none, true, &BackendType::Gitlab, api_url).is_none());
    }

    /// Marking an install's entry sends no request, so an install whose entry
    /// no lockfile records (`lockfile = false`, or no `mise.lock` to update)
    /// downloads only what it installs. The lockfile update sends the locked
    /// install's request when it writes the entry, and pins what it served.
    #[tokio::test]
    async fn test_release_login_asset_is_requested_only_when_its_entry_is_written() {
        let mut server = mockito::Server::new_async().await;
        let path = unique_mock_path("t.tar.gz");
        let locked = server
            .mock("GET", path.as_str())
            .match_header("authorization", mockito::Matcher::Missing)
            .with_body("artifact")
            .expect(1)
            .create_async()
            .await;
        let plain = format!("{}{path}", server.url());
        let asset = ReleaseAsset {
            name: "t.tar.gz".to_string(),
            url: plain.replacen("http://", "http://ci:t0ken@", 1),
            url_api: String::new(),
            digest: None,
            release_tag: None,
        };
        let mut info = PlatformInfo {
            url: Some(plain.clone()),
            locked_download: locked_download_of(
                &asset,
                &ConfiguredLogins::default(),
                true,
                &BackendType::Github,
                "https://api.github.com",
            ),
            ..Default::default()
        };
        assert!(info.locked_download.is_some());
        assert!(!locked.matched_async().await, "marking sent a request");

        crate::lockfile::check_locked_downloads("t", "1.0", &mut info)
            .await
            .unwrap();
        locked.assert_async().await;
        assert!(info.locked_download.is_none());
        assert_eq!(
            info.checksum.as_deref(),
            Some("sha256:c7c5c1d70c5dec4416ab6158afd0b223ef40c29b1dc1f97ed9428b94d4cadb1c")
        );
    }

    /// A mock path no other test or earlier run requests, ending in `file`.
    /// Downloads are kept by request, so a path used before can be answered
    /// without reaching the server.
    fn unique_mock_path(file: &str) -> String {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("/files/{}-{nanos}-{n}/{file}", std::process::id())
    }

    /// A public github.com release asset is downloaded with the forge
    /// headers for its API URL, as every install sends them. Those do not keep
    /// `mise lock` from asking mise-versions for its list; a login or headers
    /// of an artifact's own do.
    #[test]
    fn test_a_public_release_asset_may_be_listed() {
        use crate::lockfile::generate::may_ask_for_lists;
        use crate::lockfile::{ArtifactInfo, DownloadHeaders, LoginUrl};

        let backend = UnifiedGitBackend::from_arg(BackendArg::from("github:o/r"));
        let asset = ReleaseAsset {
            name: "t.tar.gz".to_string(),
            url: "https://github.com/o/r/releases/download/v1/t.tar.gz".to_string(),
            url_api: "https://api.github.com/repos/o/r/releases/assets/1".to_string(),
            digest: None,
            release_tag: None,
        };
        let (download_url, download_url_api, download_headers) = backend
            .lock_download(&asset, DEFAULT_GITHUB_API_BASE_URL)
            .unwrap();
        assert!(download_headers.is_some());
        let info = PlatformInfo {
            url: Some(asset.url.clone()),
            url_api: Some(asset.url_api.clone()),
            checksum: Some(format!("sha256:{}", "0".repeat(64))),
            download_url,
            download_url_api,
            download_headers: download_headers.clone(),
            ..Default::default()
        };
        assert!(may_ask_for_lists(&info));

        // An http backend's `headers` option: the artifact may need them.
        let own_headers = PlatformInfo {
            url_api: None,
            ..info.clone()
        };
        assert!(!may_ask_for_lists(&own_headers));
        let plugin = PlatformInfo {
            download_headers: Some(DownloadHeaders::Plugin(Default::default())),
            ..info.clone()
        };
        assert!(!may_ask_for_lists(&plugin));
        let login = PlatformInfo {
            download_url: Some(LoginUrl::new(
                "https://ci:token@github.com/o/r/releases/download/v1/t.tar.gz",
            )),
            ..info.clone()
        };
        assert!(!may_ask_for_lists(&login));

        // Additional artifacts follow the same rule.
        let additional = |url_api: Option<&str>| PlatformInfo {
            additional_artifacts: vec![ArtifactInfo {
                url: "https://github.com/o/r/releases/download/v1/extra.tar.gz".to_string(),
                url_api: url_api.map(str::to_string),
                download_headers: download_headers.clone(),
                ..Default::default()
            }],
            ..info.clone()
        };
        assert!(may_ask_for_lists(&additional(Some(
            "https://api.github.com/repos/o/r/releases/assets/2"
        ))));
        assert!(!may_ask_for_lists(&additional(None)));
    }

    /// `mise lock` checks a replaced weak pin, or completes a checksum, by
    /// downloading the file the install downloads: on a custom API the API
    /// URL, even with no login to add; on github.com the browser URL first.
    #[test]
    fn test_lock_download_urls_name_the_file_the_install_downloads() {
        let asset = |url: &str, url_api: &str| ReleaseAsset {
            name: "c.tar.gz".to_string(),
            url: url.to_string(),
            url_api: url_api.to_string(),
            digest: None,
            release_tag: None,
        };
        let urls = |asset: &ReleaseAsset| {
            let (url, url_api) = lock_download_urls(asset);
            (
                url.map(|u| u.as_str().to_string()),
                url_api.map(|u| u.as_str().to_string()),
            )
        };
        let some = |url: &str| Some(url.to_string());

        let forgejo_api = "https://forge.example/api/v1/repos/o/r/releases/1/assets/2";
        let custom = asset(
            "https://forge.example/o/r/releases/download/v1/c",
            forgejo_api,
        );
        assert_eq!(urls(&custom), (some(forgejo_api), some(forgejo_api)));
        let with_login = "https://ci:token@forge.example/api/v1/repos/o/r/releases/1/assets/2";
        let custom = asset(
            "https://forge.example/o/r/releases/download/v1/c",
            with_login,
        );
        assert_eq!(urls(&custom), (some(with_login), some(with_login)));

        let public = asset(
            "https://github.com/o/r/releases/download/v1/c",
            "https://api.github.com/repos/o/r/releases/assets/3",
        );
        assert_eq!(urls(&public), (None, None));
        let public_login = asset(
            "https://github.com/o/r/releases/download/v1/c",
            "https://x-access-token:t@api.github.com/repos/o/r/releases/assets/3",
        );
        assert_eq!(
            urls(&public_login),
            (
                None,
                some("https://x-access-token:t@api.github.com/repos/o/r/releases/assets/3")
            )
        );
        let direct = asset("https://ci:token@files.example/c.tar.gz", "");
        assert_eq!(
            urls(&direct),
            (some("https://ci:token@files.example/c.tar.gz"), None)
        );
    }

    #[test]
    fn test_public_forge_api_url_is_compared_parsed() {
        for url in [
            "https://api.github.com/repos/o/r/releases/assets/1",
            "HTTPS://api.github.com/repos/o/r/releases/assets/1",
            " https://api.github.com/repos/o/r/releases/assets/1",
            "https://API.github.com/repos/o/r/releases/assets/1",
            "https://x@api.github.com/repos/o/r/releases/assets/1",
            "https://gitlab.com/api/v4/projects/1/packages/generic/x",
            "https://codeberg.org/api/v1/repos/o/r/releases/assets/1",
        ] {
            assert!(is_public_forge_api_url(url), "{url:?}");
        }
        for url in [
            "https://github.example.com/api/v3/repos/o/r/releases/assets/1",
            "https://api.github.com.evil.example/repos/o/r/releases/assets/1",
            "http://api.github.com/repos/o/r/releases/assets/1",
            "https://gitlab.com/o/r/-/releases",
            "not a url",
        ] {
            assert!(!is_public_forge_api_url(url), "{url:?}");
        }
    }

    #[test]
    fn test_registry_required_provenance_overrides_the_lockfile() {
        use crate::lockfile::ProvenanceType as P;
        let slsa = || P::Slsa { url: None };
        let required = Some(P::GithubAttestations);

        // What an install verifies: the registry's requirement wins over a
        // lockfile that recorded something weaker, or nothing.
        assert_eq!(
            expected_install_provenance(Some(slsa()), required.clone()),
            required
        );
        assert_eq!(
            expected_install_provenance(None, required.clone()),
            required
        );
        assert_eq!(
            expected_install_provenance(Some(slsa()), None),
            Some(slsa())
        );

        // Whether a locked entry may skip verification.
        assert!(locked_provenance_satisfies(Some(&slsa()), None));
        assert!(locked_provenance_satisfies(
            Some(&P::GithubAttestations),
            required.as_ref()
        ));
        assert!(!locked_provenance_satisfies(
            Some(&slsa()),
            required.as_ref()
        ));
        assert!(!locked_provenance_satisfies(None, required.as_ref()));
    }

    #[test]
    fn test_attested_files_of_a_workflow_artifact() {
        use std::io::Write;
        let backend = UnifiedGitBackend::from_arg(BackendArg::from("github:example/unlisted"));
        let api = "https://api.github.com/repos/o/r/actions/artifacts/1/zip#extras";
        let names = |workflow: bool, url: &str, download: &str, inner: &str| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(download);
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            zip.start_file(inner, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"x").unwrap();
            zip.finish().unwrap();
            let mut raw = ToolVersionOptions::default();
            if workflow {
                let file = toml::Value::String("build.yml".into());
                raw.opts.insert("workflow".into(), file);
            }
            // The main download of the tool does not decide about its other ones.
            let direct = toml::Value::String("https://example.com/tool.tar.gz".into());
            raw.opts.insert("url".into(), direct);
            let asset = ReleaseAsset {
                name: download.into(),
                url: url.into(),
                url_api: String::new(),
                digest: None,
                release_tag: None,
            };
            let files = attested_files(&path, &backend.options(&raw), &asset).unwrap();
            files
                .files
                .iter()
                .map(|f| f.file_name().unwrap().to_string_lossy().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(true, api, "extras", "extras.tar.gz"),
            ["extras", "extras.tar.gz"]
        );
        // This zip is what gets unpacked, but the program in it can be what is attested.
        assert_eq!(names(true, api, "tool.zip", "tool"), ["tool.zip", "tool"]);
        assert_eq!(names(false, api, "tool.zip", "tool"), ["tool.zip"]);
        let release = "https://example.com/tool.zip";
        assert_eq!(names(true, release, "tool.zip", "tool"), ["tool.zip"]);
    }

    #[test]
    fn test_attestation_lookup_failure_does_not_block_a_pinned_download() {
        let required = Some(crate::lockfile::ProvenanceType::GithubAttestations);
        for verification in [
            AssetVerification::primary(false),
            AssetVerification::ADDITIONAL,
        ] {
            assert!(verification.lookup_failure_is_fatal(None, true));
            assert!(!verification.lookup_failure_is_fatal(None, false));
            let pinned = verification.with_pinned(true);
            assert!(!pinned.lookup_failure_is_fatal(None, true));
            assert!(pinned.lookup_failure_is_fatal(required.as_ref(), false));
        }
    }

    #[test]
    fn test_attestations_since_option_requires_attestations() {
        let tv = |since: toml::Value, request: &str, version: &str| {
            let mut request = crate::toolset::ToolRequest::new(
                std::sync::Arc::new(BackendArg::from("github:example/unlisted")),
                request,
                crate::toolset::ToolSource::Argument,
            )
            .unwrap();
            let mut opts = ToolVersionOptions::default();
            opts.opts.insert("attestations_since".into(), since);
            request.set_options(opts);
            ToolVersion::new(request, version.into())
        };
        let required = |tv: &ToolVersion| {
            let backend = UnifiedGitBackend::from_arg(BackendArg::from("github:example/unlisted"));
            let raw = tv.request.options();
            backend.required_provenance(tv, &backend.options(&raw))
        };
        let since = || toml::Value::String("1.0.1".into());
        for (request, version) in [("latest", "1.0.1"), ("latest", "1.2"), ("1.0.1", "0.9.0")] {
            assert_eq!(
                required(&tv(since(), request, version)).unwrap(),
                Some(crate::lockfile::ProvenanceType::GithubAttestations),
                "{request} {version}"
            );
        }
        for (request, version) in [("1.0.0", "1.0.0"), ("latest", "nightly")] {
            assert_eq!(
                required(&tv(since(), request, version)).unwrap(),
                None,
                "{request} {version}"
            );
        }
        for invalid in [
            toml::Value::String("1.0".into()),
            toml::Value::String("v1.0.1".into()),
            toml::Value::String("".into()),
            toml::Value::Float(1.0),
        ] {
            let err = required(&tv(invalid.clone(), "1.0.1", "1.0.1")).unwrap_err();
            assert!(
                err.to_string().contains("invalid attestations_since"),
                "{invalid}: {err}"
            );
        }
    }

    #[test]
    fn test_attestations_since_is_a_github_only_install_time_key() {
        let is_key = |backend_type| {
            crate::backend::is_install_time_option_key_for_type(&backend_type, "attestations_since")
        };
        assert!(is_key(BackendType::Github));
        // Listed for gitlab or forgejo, it would count as an option they read
        // and the requirement would be ignored without a word.
        assert!(!is_key(BackendType::Gitlab));
        assert!(!is_key(BackendType::Forgejo));
        for full in ["gitlab:example/tool", "forgejo:example/tool"] {
            let backend = UnifiedGitBackend::from_arg(BackendArg::from(full));
            let mut opts = ToolVersionOptions::default();
            opts.opts.insert(
                "attestations_since".into(),
                toml::Value::String("1.0.0".into()),
            );
            assert_eq!(
                backend
                    .option_spec()
                    .unwrap()
                    .unknown_keys(&backend.ba.backend_type(), &opts),
                ["attestations_since"],
                "{full}"
            );
        }
    }

    #[test]
    fn test_lock_rejects_anything_but_the_required_provenance() {
        use crate::lockfile::ProvenanceType as P;
        let tv = ToolVersion::new(
            crate::toolset::ToolRequest::new(
                std::sync::Arc::new(BackendArg::from("github:example/tool")),
                "2.3.0",
                crate::toolset::ToolSource::Argument,
            )
            .unwrap(),
            "2.3.0".into(),
        );
        let required = Some(P::GithubAttestations);
        assert!(
            ensure_required_provenance(&tv, required.as_ref(), Some(&P::GithubAttestations))
                .is_ok()
        );
        let slsa = ensure_required_provenance(&tv, required.as_ref(), Some(&P::Slsa { url: None }))
            .unwrap_err()
            .to_string();
        assert!(slsa.contains("only slsa was verified"), "{slsa}");
        let none = ensure_required_provenance(&tv, required.as_ref(), None)
            .unwrap_err()
            .to_string();
        assert!(none.contains("none was verified"), "{none}");
        assert!(ensure_required_provenance(&tv, None, None).is_ok());
    }

    #[test]
    fn test_registry_attestation_requirement_comes_from_declared_backends() {
        // registry/aube.toml: github:aubepkg/aube, attestations_since = 2.2.5
        assert!(crate::registry::requires_github_attestations(
            "github:aubepkg/aube",
            "2.3.0"
        ));
        assert!(!crate::registry::requires_github_attestations(
            "github:aubepkg/aube",
            "2.2.4"
        ));
        assert!(!crate::registry::requires_github_attestations(
            "github:example/unlisted",
            "9.9.9"
        ));
        // GitHub repository names are case-insensitive.
        assert!(crate::registry::requires_github_attestations(
            "github:Aubepkg/Aube",
            "2.3.0"
        ));
    }

    #[test]
    fn test_registry_attestation_requirement_follows_the_requested_version() {
        // registry/aube.toml: github:aubepkg/aube, attestations_since = 2.2.5
        let tv = |request: &str, version: &str| {
            ToolVersion::new(
                crate::toolset::ToolRequest::new(
                    std::sync::Arc::new(BackendArg::from("github:aubepkg/aube")),
                    request,
                    crate::toolset::ToolSource::Argument,
                )
                .unwrap(),
                version.into(),
            )
        };
        let required = |tv: &ToolVersion| {
            crate::registry::tool_version_requires_github_attestations("github:aubepkg/aube", tv)
        };
        // A release lookup that renames the request to an older or unplaceable
        // version keeps the requirement the request meets.
        assert!(required(&tv("2.3.0", "2.0.0")));
        assert!(required(&tv("2.3.0", "2.3.0.1")));
        // Legitimate requests are judged as before.
        assert!(required(&tv("2.3.0", "2.3.0")));
        assert!(required(&tv("latest", "2.3.0")));
        assert!(!required(&tv("2.2.4", "2.2.4")));
        assert!(!required(&tv("latest", "2.2.4")));
    }
    use crate::args::BackendArg;

    fn release_json(tag: &str, asset: &str) -> String {
        serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "created_at": "2026-01-01T00:00:00Z",
            "assets": [{
                "name": asset,
                "browser_download_url": format!("https://example.com/{tag}/{asset}"),
                "url": format!("https://example.com/assets/{asset}"),
            }],
        })
        .to_string()
    }

    #[tokio::test]
    async fn test_install_never_resolves_a_tag_version_regex_excludes() {
        // `v1.2.3` and `1.2.3` both name version 1.2.3. With a regex that lists
        // only the bare tag, installing 1.2.3 must not pick `v1.2.3`, which
        // mise would otherwise try first.
        let mut server = mockito::Server::new_async().await;
        let repo = "owner/two-tags-regex";
        let v_tag = server
            .mock(
                "GET",
                format!("/repos/{repo}/releases/tags/v1.2.3").as_str(),
            )
            .with_header("content-type", "application/json")
            .with_body(release_json("v1.2.3", "tool-darwin.tar.gz"))
            .expect(0)
            .create_async()
            .await;
        let bare_tag = server
            .mock("GET", format!("/repos/{repo}/releases/tags/1.2.3").as_str())
            .with_header("content-type", "application/json")
            .with_body(release_json("1.2.3", "tool-linux.tar.gz"))
            .expect_at_least(1)
            .create_async()
            .await;
        let api_url = server.url();

        let backend = create_test_backend();
        let mut raw = ToolVersionOptions::default();
        raw.opts
            .insert("version_regex".into(), toml::Value::String("^[0-9]".into()));
        let opts = backend.options(&raw);
        let tags = opts.tag_filter().unwrap();

        let release = try_allowed_release_tags(
            "1.2.3",
            None,
            Some(repo),
            Some(&api_url),
            None,
            |tag| tags.allows(tag),
            |candidate| {
                let api_url = api_url.clone();
                async move {
                    github::get_release_for_url_with_versions_host(&api_url, repo, &candidate, true)
                        .await
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(release.tag_name, "1.2.3");

        let unplaced = ReleaseAsset {
            name: "tool-linux.tar.gz".to_string(),
            url: "https://example.com/tool-linux.tar.gz".to_string(),
            url_api: String::new(),
            digest: None,
            release_tag: None,
        };
        let release = backend
            .release_for_asset(&api_url, repo, "1.2.3", &opts, &unplaced)
            .await
            .unwrap();
        assert_eq!(release.tag_name, "1.2.3");

        v_tag.assert_async().await;
        bare_tag.assert_async().await;
    }

    #[tokio::test]
    async fn test_provenance_release_is_the_one_the_asset_came_from() {
        // `1.2.3` and `v1.2.3` both name version 1.2.3, with different assets,
        // and `v1.2.3` is the tag remembered for the version. An asset from
        // `1.2.3` must have its provenance looked up on `1.2.3`, whether it
        // was just selected, reused from a lockfile URL, or can't be placed.
        let mut server = mockito::Server::new_async().await;
        let repo = "owner/two-tags-provenance";
        let v_tag = server
            .mock(
                "GET",
                format!("/repos/{repo}/releases/tags/v1.2.3").as_str(),
            )
            .with_header("content-type", "application/json")
            .with_body(release_json("v1.2.3", "tool-darwin.tar.gz"))
            .expect(1)
            .create_async()
            .await;
        let bare_tag = server
            .mock("GET", format!("/repos/{repo}/releases/tags/1.2.3").as_str())
            .with_header("content-type", "application/json")
            .with_body(release_json("1.2.3", "tool-linux.tar.gz"))
            .expect(1)
            .create_async()
            .await;
        let api_url = server.url();

        let remembered = try_release_tags(
            "1.2.3",
            None,
            Some(repo),
            Some(&api_url),
            None,
            |candidate| {
                let api_url = api_url.clone();
                async move {
                    github::get_release_for_url_with_versions_host(&api_url, repo, &candidate, true)
                        .await
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(remembered.tag_name, "v1.2.3");

        let backend = create_test_backend();
        let linux_asset = |url: String, release_tag: Option<&str>| ReleaseAsset {
            name: "tool-linux.tar.gz".to_string(),
            url,
            url_api: String::new(),
            digest: None,
            release_tag: release_tag.map(str::to_string),
        };
        for (case, asset) in [
            (
                "selected",
                linux_asset(
                    "https://example.com/tool-linux.tar.gz".into(),
                    Some("1.2.3"),
                ),
            ),
            (
                "lockfile URL",
                linux_asset(
                    format!("{api_url}/{repo}/releases/download/1.2.3/tool-linux.tar.gz"),
                    None,
                ),
            ),
            (
                "unplaced",
                linux_asset("https://example.com/tool-linux.tar.gz".into(), None),
            ),
        ] {
            let release = backend
                .release_for_asset(
                    &api_url,
                    repo,
                    "1.2.3",
                    &backend.options(&ToolVersionOptions::default()),
                    &asset,
                )
                .await
                .unwrap();
            assert_eq!(release.tag_name, "1.2.3", "{case}");
        }
        v_tag.assert_async().await;
        bare_tag.assert_async().await;
    }

    #[tokio::test]
    async fn test_version_chosen_under_the_release_age_cutoff_is_not_installed_from_a_newer_twin_tag()
     {
        // `2.0.0` is years old and `v2.0.0` was published after the cutoff.
        // Both list as version 2.0.0, and `v2.0.0` is the spelling tried first.
        // `v3.0.0` is the only release of 3.0.0 and is also too new.
        let asset_url = |tag: &str| format!("https://example.com/{tag}/tool-linux-x64.tar.gz");
        let gitlab_release = |tag: &str, date: &str| {
            serde_json::json!({
                "tag_name": tag,
                "description": null,
                "created_at": date,
                "released_at": date,
                "assets": { "sources": [], "links": [{
                    "id": 1,
                    "name": "tool-linux-x64.tar.gz",
                    "url": asset_url(tag),
                    "direct_asset_url": asset_url(tag),
                    "link_type": "package",
                }] },
            })
        };
        let forgejo_release = |tag: &str, date: &str| {
            serde_json::json!({
                "id": 1,
                "tag_name": tag,
                "draft": false,
                "prerelease": false,
                "created_at": date,
                "assets": [{
                    "id": 1,
                    "name": "tool-linux-x64.tar.gz",
                    "uuid": "0",
                    "browser_download_url": asset_url(tag),
                }],
            })
        };
        let releases = [
            ("2.0.0", Some("2021-01-10T00:00:00Z")),
            ("v2.0.0", Some("2025-06-02T00:00:00Z")),
            ("v3.0.0", Some("2025-06-02T00:00:00Z")),
            ("3.0.0", None),
        ];
        let before = crate::duration::parse_into_timestamp("2025-06-01").unwrap();
        let target = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());

        for forge in ["gitlab", "forgejo"] {
            let mut server = mockito::Server::new_async().await;
            for (tag, date) in releases {
                let path = if forge == "gitlab" {
                    format!(r"^/projects/.+/releases/{}$", regex::escape(tag))
                } else {
                    format!(r"^/repos/.+/releases/tags/{}$", regex::escape(tag))
                };
                let mock = server.mock("GET", mockito::Matcher::Regex(path));
                match date {
                    Some(date) => {
                        let body = if forge == "gitlab" {
                            gitlab_release(tag, date)
                        } else {
                            forgejo_release(tag, date)
                        };
                        mock.with_header("content-type", "application/json")
                            .with_body(body.to_string())
                    }
                    None => mock.with_status(404),
                }
                .create_async()
                .await;
            }
            let backend = if forge == "gitlab" {
                create_test_gitlab_backend()
            } else {
                create_test_forgejo_backend()
            };
            let mut raw = ToolVersionOptions::default();
            raw.opts
                .insert("api_url".into(), toml::Value::String(server.url()));
            let opts = backend.options(&raw);
            let repo = format!("test/twin-tags-under-cutoff-{forge}");
            let installed_from = async |requested: &str, version: &str| {
                let request = ToolRequest::new(
                    backend.ba.clone(),
                    requested,
                    crate::toolset::ToolSource::Argument,
                )
                .unwrap();
                let mut tv = ToolVersion::new(request, version.to_string());
                tv.before_date = Some(before);
                backend
                    .resolve_asset_url_for_target(&tv, &opts, &repo, &target)
                    .await
                    .map(|asset| asset.url)
            };

            // The cutoff chose 2.0.0 by the old release, so that one is installed.
            for requested in ["latest", "2"] {
                assert_eq!(
                    installed_from(requested, "2.0.0").await.unwrap(),
                    asset_url("2.0.0"),
                    "{forge} {requested}"
                );
            }
            // A request that names the version is not subject to the cutoff.
            assert_eq!(
                installed_from("2.0.0", "2.0.0").await.unwrap(),
                asset_url("v2.0.0"),
                "{forge} exact"
            );
            assert_eq!(
                installed_from("3.0.0", "3.0.0").await.unwrap(),
                asset_url("v3.0.0"),
                "{forge} exact"
            );
            // A version whose only release is too new is refused, not installed.
            let err = installed_from("latest", "3.0.0").await.unwrap_err();
            assert!(
                err.to_string().contains("refusing to install")
                    && err.to_string().contains("release v3.0.0 was published"),
                "{forge}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn test_release_hidden_by_the_cutoff_does_not_stop_the_search_with_its_checksum_file() {
        // `v2.0.0` is tried first and is newer than the cutoff, and its checksum
        // file cannot be downloaded. The cutoff chose 2.0.0 by the old `2.0.0`
        // release, which must still be found.
        let asset = "tool-linux-x64.tar.gz";
        let sidecar = format!("{asset}.sha256");
        let before = crate::duration::parse_into_timestamp("2025-06-01").unwrap();
        let target = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        for forge in ["gitlab", "forgejo"] {
            let mut server = mockito::Server::new_async().await;
            let server_url = server.url();
            let file_url = |tag: &str, name: &str| format!("{server_url}/files/{tag}/{name}");
            let release = |tag: &str, date: &str, files: &[&str]| {
                if forge == "gitlab" {
                    serde_json::json!({
                        "tag_name": tag,
                        "description": null,
                        "created_at": date,
                        "released_at": date,
                        "assets": { "sources": [], "links": files.iter().map(|name| serde_json::json!({
                            "id": 1,
                            "name": name,
                            "url": file_url(tag, name),
                            "direct_asset_url": file_url(tag, name),
                            "link_type": "package",
                        })).collect::<Vec<_>>() },
                    })
                } else {
                    serde_json::json!({
                        "id": 1,
                        "tag_name": tag,
                        "draft": false,
                        "prerelease": false,
                        "created_at": date,
                        "assets": files.iter().map(|name| serde_json::json!({
                            "id": 1,
                            "name": name,
                            "uuid": name,
                            "browser_download_url": file_url(tag, name),
                        })).collect::<Vec<_>>(),
                    })
                }
            };
            for (tag, date, files) in [
                ("2.0.0", "2021-01-10T00:00:00Z", vec![asset]),
                (
                    "v2.0.0",
                    "2025-06-02T00:00:00Z",
                    vec![asset, sidecar.as_str()],
                ),
            ] {
                let path = if forge == "gitlab" {
                    format!(r"^/projects/.+/releases/{}$", regex::escape(tag))
                } else {
                    format!(r"^/repos/.+/releases/tags/{}$", regex::escape(tag))
                };
                server
                    .mock("GET", mockito::Matcher::Regex(path))
                    .with_header("content-type", "application/json")
                    .with_body(release(tag, date, &files).to_string())
                    .create_async()
                    .await;
            }
            server
                .mock("GET", mockito::Matcher::Regex(r"\.sha256$".into()))
                .with_status(500)
                .create_async()
                .await;
            let backend = if forge == "gitlab" {
                create_test_gitlab_backend()
            } else {
                create_test_forgejo_backend()
            };
            let mut raw = ToolVersionOptions::default();
            raw.opts
                .insert("api_url".into(), toml::Value::String(server.url()));
            let opts = backend.options(&raw);
            let repo = format!("test/hidden-twin-checksum-{forge}");
            let installed_from = async |requested: &str| {
                let request = ToolRequest::new(
                    backend.ba.clone(),
                    requested,
                    crate::toolset::ToolSource::Argument,
                )
                .unwrap();
                let mut tv = ToolVersion::new(request, "2.0.0".to_string());
                tv.before_date = Some(before);
                backend
                    .resolve_asset_url_for_target(&tv, &opts, &repo, &target)
                    .await
                    .map(|asset| asset.url)
            };

            assert_eq!(
                installed_from("latest")
                    .await
                    .unwrap_or_else(|e| panic!("{forge}: {e:#}")),
                file_url("2.0.0", asset),
                "{forge}"
            );
            // Named exactly, the version is installed from `v2.0.0`, and its
            // unreadable checksum file still fails the install.
            let err = installed_from("2.0.0").await.unwrap_err();
            assert!(
                format!("{err:#}").contains("cannot verify tool-linux-x64.tar.gz"),
                "{forge}: {err:#}"
            );
        }
    }

    #[tokio::test]
    async fn test_pinned_checksum_installs_when_the_release_checksum_file_cannot_be_read() {
        let pin = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let target = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        for forge in ["gitlab", "forgejo"] {
            let mut server = mockito::Server::new_async().await;
            let asset = "tool-linux-x64.tar.gz";
            let sidecar = format!("{asset}.sha256");
            let server_url = server.url();
            let file_url = |name: &str| format!("{server_url}/files/{forge}/{name}");
            let release = if forge == "gitlab" {
                serde_json::json!({
                    "tag_name": "v1.0.0",
                    "description": null,
                    "created_at": "2024-01-01T00:00:00Z",
                    "released_at": "2024-01-01T00:00:00Z",
                    "assets": { "sources": [], "links": ([asset, sidecar.as_str()].map(|name| serde_json::json!({
                        "id": 1,
                        "name": name,
                        "url": file_url(name),
                        "direct_asset_url": file_url(name),
                        "link_type": "package",
                    }))) },
                })
            } else {
                serde_json::json!({
                    "id": 1,
                    "tag_name": "v1.0.0",
                    "draft": false,
                    "prerelease": false,
                    "created_at": "2024-01-01T00:00:00Z",
                    "assets": ([(asset, "a"), (sidecar.as_str(), "s")].map(|(name, uuid)| serde_json::json!({
                        "id": 1,
                        "name": name,
                        "uuid": uuid,
                        "browser_download_url": file_url(name),
                    }))),
                })
            };
            let path = if forge == "gitlab" {
                r"^/projects/.+/releases/v1\.0\.0$"
            } else {
                r"^/repos/.+/releases/tags/v1\.0\.0$"
            };
            server
                .mock("GET", mockito::Matcher::Regex(path.into()))
                .with_header("content-type", "application/json")
                .with_body(release.to_string())
                .create_async()
                .await;
            server
                .mock("GET", mockito::Matcher::Regex(path.replace(r"/v1", "/1")))
                .with_status(404)
                .create_async()
                .await;
            // Every download of the checksum file fails, however it is asked for.
            server
                .mock(
                    "GET",
                    mockito::Matcher::Regex(r"\.sha256$|/attachments/s$".into()),
                )
                .with_status(404)
                .create_async()
                .await;
            let backend = if forge == "gitlab" {
                create_test_gitlab_backend()
            } else {
                create_test_forgejo_backend()
            };
            let repo = format!("test/unreadable-checksum-file-{forge}");
            let resolve = async |checksum_option: Option<&str>, lock_pin: Option<&str>| {
                let mut raw = ToolVersionOptions::default();
                raw.opts
                    .insert("api_url".into(), toml::Value::String(server.url()));
                if let Some(checksum) = checksum_option {
                    raw.opts
                        .insert("checksum".into(), toml::Value::String(checksum.into()));
                }
                let opts = backend.options(&raw);
                let request = ToolRequest::new(
                    backend.ba.clone(),
                    "1.0.0",
                    crate::toolset::ToolSource::Argument,
                )
                .unwrap();
                let mut tv = ToolVersion::new(request, "1.0.0".to_string());
                if let Some(checksum) = lock_pin {
                    tv.lock_platforms.insert(
                        target.to_key(),
                        crate::lockfile::PlatformInfo {
                            checksum: Some(checksum.to_string()),
                            ..Default::default()
                        },
                    );
                }
                backend
                    .resolve_asset_url_for_target(&tv, &opts, &repo, &target)
                    .await
            };

            let err = resolve(None, None).await.unwrap_err();
            assert!(
                format!("{err:#}").contains("cannot verify tool-linux-x64.tar.gz"),
                "{forge}: {err:#}"
            );
            for (option, lock) in [(Some(pin), None), (None, Some(pin))] {
                let asset = resolve(option, lock)
                    .await
                    .unwrap_or_else(|e| panic!("{forge} {option:?} {lock:?}: {e:#}"));
                assert_eq!(asset.url, file_url("tool-linux-x64.tar.gz"), "{forge}");
                assert_eq!(asset.digest, None, "{forge}");
            }

            // An additional asset is pinned by the checksum mise.lock keeps at
            // its pattern's position, with no URL as in an untrusted lockfile.
            let resolve_additional = async |lock_pin: Option<&str>| {
                let mut raw = ToolVersionOptions::default();
                raw.opts
                    .insert("api_url".into(), toml::Value::String(server.url()));
                raw.opts.insert(
                    "additional_asset_patterns".into(),
                    toml::Value::String(asset.into()),
                );
                let opts = backend.options(&raw);
                let request = ToolRequest::new(
                    backend.ba.clone(),
                    "1.0.0",
                    crate::toolset::ToolSource::Argument,
                )
                .unwrap();
                let mut tv = ToolVersion::new(request, "1.0.0".to_string());
                tv.lock_platforms.insert(
                    target.to_key(),
                    crate::lockfile::PlatformInfo {
                        additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                            checksum: lock_pin.map(str::to_string),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                );
                backend
                    .resolve_asset_url_for_target_with_pattern(
                        &tv,
                        &opts,
                        &repo,
                        &target,
                        Some(asset),
                    )
                    .await
            };
            let err = resolve_additional(None).await.unwrap_err();
            assert!(
                format!("{err:#}").contains("cannot verify tool-linux-x64.tar.gz"),
                "{forge}: {err:#}"
            );
            let additional = resolve_additional(Some(pin))
                .await
                .unwrap_or_else(|e| panic!("{forge} additional: {e:#}"));
            assert_eq!(additional.url, file_url(asset), "{forge}");
            assert_eq!(additional.digest, None, "{forge}");
        }
    }

    #[test]
    fn test_release_tag_from_download_url() {
        let repo = "https://github.com/kubernetes-sigs/kustomize";
        assert_eq!(
            crate::backend::release_tag_from_download_url(
                "https://github.com/kubernetes-sigs/kustomize/releases/download/kustomize/v5.8.1/kustomize_v5.8.1_linux_amd64.tar.gz",
                repo
            )
            .as_deref(),
            Some("kustomize/v5.8.1")
        );
        assert_eq!(
            crate::backend::release_tag_from_download_url(
                "https://github.com/kubernetes-sigs/kustomize/releases/download/kustomize%2Fv5.8.1/k.tar.gz",
                repo
            )
            .as_deref(),
            Some("kustomize/v5.8.1")
        );
        for url in [
            "https://github.com/someone/kustomize/releases/download/v1/k.tar.gz",
            "https://github.com/kubernetes-sigs/kustomize/releases/download/k.tar.gz",
            "https://api.github.com/repos/kubernetes-sigs/kustomize/releases/assets/1",
        ] {
            assert_eq!(
                crate::backend::release_tag_from_download_url(url, repo),
                None,
                "{url}"
            );
        }
    }

    #[test]
    fn test_web_url_base_drops_api_url_credentials() {
        for (backend, api_url, expected) in [
            (
                create_test_backend(),
                "https://ci:s3cret@ghe.example.com/api/v3",
                "https://ghe.example.com/test/repo",
            ),
            (
                create_test_backend(),
                "https://ci:s3cret@api.github.com",
                "https://github.com/test/repo",
            ),
            (
                create_test_gitlab_backend(),
                "https://ci:s3cret@gitlab.example.com/api/v4",
                "https://gitlab.example.com/test/repo",
            ),
            (
                create_test_forgejo_backend(),
                "https://ci:s3cret@forgejo.example.com/api/v1",
                "https://forgejo.example.com/test/repo",
            ),
            (
                create_test_backend(),
                "https://ghe.example.com/api/v3",
                "https://ghe.example.com/test/repo",
            ),
        ] {
            assert_eq!(backend.web_url_base(api_url, "test/repo"), expected);
        }
    }

    fn create_test_backend() -> UnifiedGitBackend {
        UnifiedGitBackend::from_arg(BackendArg::new(
            "github:test/repo".to_string(),
            Some("github:test/repo".to_string()),
        ))
    }

    #[tokio::test]
    async fn test_installed_advisory_queries_use_the_recorded_host() {
        let backend = create_test_backend();
        let request = ToolRequest::new(backend.ba().clone(), "1.0.0", ToolSource::Unknown).unwrap();
        let tv = ToolVersion::new(request, "1.0.0".to_string());
        let config = Config::get().await.unwrap();
        for (options, public) in [
            (vec![], true),
            (
                vec![("api_url", "https://github.example.com/api/v3")],
                false,
            ),
            (vec![("workflow", "build.yml")], false),
        ] {
            let options = options
                .iter()
                .map(|(key, value): &(&str, &str)| (key.to_string(), value.to_string()))
                .collect();
            let queries = backend
                .installed_advisory_queries(&config, &tv, &options)
                .await;
            assert_eq!(!queries.is_empty(), public, "{options:?}");
        }
    }

    /// Legacy `{placeholder}`s in a pattern whose text the config-load render escaped are
    /// substituted, and the escaped text renders back to the data it was.
    #[test]
    fn test_legacy_placeholders_render_escaped_data_back() {
        let tv = ToolVersion::new(
            crate::toolset::ToolRequest::new(
                std::sync::Arc::new(BackendArg::from("github:example/tool")),
                "2.3.0",
                crate::toolset::ToolSource::Argument,
            )
            .unwrap(),
            "2.3.0".into(),
        );
        let target = PlatformTarget::new(crate::platform::Platform::parse("macos-x64").unwrap());
        let data = crate::tera::escape_template_syntax("a{{b{%c");
        assert_eq!(
            template_string_for_target(
                &format!("{data}/tool-{{version}}-{{darwin_os}}-{{x86_64_arch}}.tgz"),
                &tv,
                &target
            ),
            "a{{b{%c/tool-2.3.0-darwin-x86_64.tgz"
        );
        assert_eq!(
            template_string_for_target("tool-{version}-{os}-{amd64_arch}", &tv, &target),
            "tool-2.3.0-macos-amd64"
        );
    }

    /// The GitHub backend renders its patterns with Tera 2 whatever `tera_v1` says, so the
    /// legacy placeholder scan reads a `\"` in a string as Tera 2 does, as an escaped quote.
    #[test]
    fn test_legacy_placeholder_scan_follows_tera_2_under_tera_v1() {
        let _settings = crate::test::SettingsGuard::lock();
        Settings::override_with(|settings| settings.tera_v1 = Some(true)).unwrap();
        let tv = ToolVersion::new(
            crate::toolset::ToolRequest::new(
                std::sync::Arc::new(BackendArg::from("github:example/tool")),
                "2.3.0",
                crate::toolset::ToolSource::Argument,
            )
            .unwrap(),
            "2.3.0".into(),
        );
        let target = PlatformTarget::new(crate::platform::Platform::parse("macos-x64").unwrap());
        assert_eq!(
            template_string_for_target(r#"{{ "a\" }}{version}" }}-{version}"#, &tv, &target),
            r#"a" }}{version}-2.3.0"#
        );
    }

    fn create_test_gitlab_backend() -> UnifiedGitBackend {
        UnifiedGitBackend::from_arg(BackendArg::new(
            "gitlab:test/repo".to_string(),
            Some("gitlab:test/repo".to_string()),
        ))
    }

    fn create_test_forgejo_backend() -> UnifiedGitBackend {
        UnifiedGitBackend::from_arg(BackendArg::new(
            "forgejo:test/repo".to_string(),
            Some("forgejo:test/repo".to_string()),
        ))
    }

    #[tokio::test]
    async fn test_direct_url_templates_use_resolved_version() {
        use crate::config::config_file::{ConfigFile, mise_toml::MiseToml};

        crate::toolset::install_state::init().await.unwrap();
        for backend in [
            create_test_backend(),
            create_test_gitlab_backend(),
            create_test_forgejo_backend(),
        ] {
            let config = MiseToml::from_str(
                &format!(
                    "[tools.\"{}\"]\n{}",
                    backend.ba.full(),
                    r#"
version = "latest"
platform_linux_x64_url = 'https://example.com/{{ version }}/tool-linux-amd64.tar.gz'
platform_linux_arm64_url = 'https://example.com/{{ version }}/tool-{% if arch() == "arm64" %}aarch64{% else %}x86_64{% endif %}.tar.gz'
platforms_windows_x64_url = 'https://example.com/fixed.zip?download=1'
platforms.macos-arm64.url = 'https://example.com/{{ version }}/tool-darwin-arm64.tar.gz'
"#,
                ),
                Path::new("mise.toml"),
            )
            .unwrap();
            let requests = config.to_tool_request_set().unwrap();
            let (_, requests, _) = requests.iter().next().unwrap();
            let tv = ToolVersion::new(requests[0].clone(), "2026.09-preview".to_string());
            let raw_opts = tv.request.options();
            let opts = backend.options(&raw_opts);
            let conditional_url = format!(
                "https://example.com/2026.09-preview/tool-{}.tar.gz",
                if PlatformTarget::from_current().arch_name() == "arm64" {
                    "aarch64"
                } else {
                    "x86_64"
                }
            );

            for (platform, expected) in [
                (
                    "linux-x64",
                    "https://example.com/2026.09-preview/tool-linux-amd64.tar.gz",
                ),
                (
                    "macos-arm64",
                    "https://example.com/2026.09-preview/tool-darwin-arm64.tar.gz",
                ),
                ("windows-x64", "https://example.com/fixed.zip?download=1"),
                ("linux-arm64", conditional_url.as_str()),
            ] {
                let target =
                    PlatformTarget::new(crate::platform::Platform::parse(platform).unwrap());
                let asset = backend
                    .resolve_asset_url_for_target(&tv, &opts, "test/repo", &target)
                    .await
                    .unwrap();

                assert_eq!(asset.url, expected);
                assert_eq!(asset.url_api, expected);
                assert_eq!(asset.name, get_filename_from_url(expected));
                assert!(asset.digest.is_none());
            }
        }
    }

    #[test]
    fn test_filter_bins_accepts_string_or_array() {
        let backend = create_test_backend();

        let mut string_opts = ToolVersionOptions::default();
        string_opts.opts.insert(
            "filter_bins".to_string(),
            toml::Value::String("foo, bar, ".to_string()),
        );
        assert_eq!(
            backend.options(&string_opts).filter_bins(),
            Some(vec!["foo".to_string(), "bar".to_string()])
        );

        let mut array_opts = ToolVersionOptions::default();
        array_opts.opts.insert(
            "filter_bins".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("foo".to_string()),
                toml::Value::String(" bar ".to_string()),
                toml::Value::String("".to_string()),
            ]),
        );
        assert_eq!(
            backend.options(&array_opts).filter_bins(),
            Some(vec!["foo".to_string(), "bar".to_string()])
        );
    }

    #[test]
    fn test_additional_asset_patterns_accept_string_array_and_platform_override() {
        let backend = create_test_backend();
        let linux = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        let macos = PlatformTarget::new(crate::platform::Platform::parse("macos-arm64").unwrap());

        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "additional_asset_patterns".to_string(),
            toml::Value::String("base-extra.tar.gz, symbols.zip".to_string()),
        );
        assert_eq!(
            backend
                .options(&opts)
                .additional_asset_patterns_for_target(&macos),
            vec!["base-extra.tar.gz", "symbols.zip"]
        );

        let mut platforms = toml::Table::new();
        let mut linux_opts = toml::Table::new();
        linux_opts.insert(
            "additional_asset_patterns".to_string(),
            toml::Value::Array(vec![
                toml::Value::String(" rocm.tar.gz ".to_string()),
                toml::Value::String("".to_string()),
            ]),
        );
        platforms.insert("linux-x64".to_string(), toml::Value::Table(linux_opts));
        opts.opts
            .insert("platforms".to_string(), toml::Value::Table(platforms));

        assert_eq!(
            backend
                .options(&opts)
                .additional_asset_patterns_for_target(&linux),
            vec!["rocm.tar.gz"]
        );
        assert_eq!(
            backend
                .options(&opts)
                .lockfile_options(&linux)
                .get("additional_asset_patterns"),
            Some(&"rocm.tar.gz".to_string())
        );
    }

    #[test]
    fn test_tag_filter_lists_tags_matching_prefix_and_regex() {
        let backend = create_test_backend();
        let filter = |options: &[(&str, &str)]| {
            let mut opts = ToolVersionOptions::default();
            for (key, value) in options {
                opts.opts
                    .insert(key.to_string(), toml::Value::String(value.to_string()));
            }
            let tags = backend.options(&opts).tag_filter().unwrap();
            ["v1.2.3", "nightly", "pgo-profiles", "release-1.0.0"]
                .into_iter()
                .filter(|tag| tags.lists(tag))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            filter(&[]),
            ["v1.2.3", "nightly", "pgo-profiles", "release-1.0.0"]
        );
        assert_eq!(
            filter(&[("version_regex", r"^(v\d+\.\d+\.\d+|nightly)$")]),
            ["v1.2.3", "nightly"]
        );
        // Unanchored, the pattern matches anywhere in the tag.
        assert_eq!(
            filter(&[("version_regex", "1")]),
            ["v1.2.3", "release-1.0.0"]
        );
        // With both set, a tag has to pass both.
        assert_eq!(
            filter(&[("version_prefix", "release-"), ("version_regex", r"\.0$")]),
            ["release-1.0.0"]
        );
        assert!(filter(&[("version_prefix", "v"), ("version_regex", "nightly")]).is_empty());
    }

    #[test]
    fn test_invalid_version_regex_is_an_error() {
        let backend = create_test_backend();
        let mut opts = ToolVersionOptions::default();
        opts.opts
            .insert("version_regex".into(), toml::Value::String("(".into()));
        let err = backend.options(&opts).tag_filter().err().unwrap();
        assert!(err.to_string().contains("invalid version_regex"), "{err}");
    }

    #[test]
    fn test_identity_options_keep_the_signer_and_the_release_selection() {
        use crate::backend::static_helpers::test_identity_options;
        let backend = create_test_backend();
        let identity = |options: &[(&str, &str)]| test_identity_options(&backend, "1.0.0", options);
        let base = identity(&[]);

        // An install verified against one signer is not the install a request with
        // another signer requirement asked for, so the signer is part of the identity.
        assert_ne!(
            identity(&[
                (
                    "slsa_signer_identity",
                    "https://example.com/wf@refs/tags/v1"
                ),
                (
                    "slsa_signer_issuer",
                    "https://token.actions.githubusercontent.com"
                ),
            ]),
            base
        );

        // Each of these selects a different release or a different layout.
        for (key, value) in [
            ("version_prefix", "release-"),
            ("version_regex", "^v"),
            ("api_url", "https://ghe.example.com/api/v3"),
            ("asset_pattern", "tool-*.tar.gz"),
            ("bin_path", "tool/bin"),
            ("filter_bins", "a,b"),
            ("matching", "musl"),
        ] {
            assert_ne!(
                identity(&[(key, value)]),
                base,
                "{key} changes what is installed"
            );
        }
    }

    #[test]
    fn test_additional_assets_install_state_tracks_patterns() {
        let backend = create_test_backend();
        let backend_arg = Arc::new(BackendArg::new(
            "github:test/repo".to_string(),
            Some("github:test/repo".to_string()),
        ));
        let request =
            ToolRequest::new(backend_arg, "1.0.0", crate::toolset::ToolSource::Unknown).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("install");
        file::create_dir_all(&install_path).unwrap();
        let mut tv = ToolVersion::new(request, "1.0.0".to_string());
        tv.install_path = Some(install_path);
        let patterns = vec!["base-*.tar.gz".to_string(), "extra-*.tar.gz".to_string()];

        assert!(backend.additional_assets_install_state_matches(&tv, &[]));
        assert!(!backend.additional_assets_install_state_matches(&tv, &patterns));

        backend
            .write_additional_assets_install_state(&tv, &patterns)
            .unwrap();
        assert!(backend.additional_assets_install_state_matches(&tv, &patterns));
        assert!(!backend.additional_assets_install_state_matches(
            &tv,
            &["extra-*.tar.gz".to_string(), "base-*.tar.gz".to_string()],
        ));
        assert!(!backend.additional_assets_install_state_matches(&tv, &[]));

        backend
            .write_additional_assets_install_state(&tv, &[])
            .unwrap();
        assert!(backend.additional_assets_install_state_matches(&tv, &[]));
    }

    fn install_options_tv(dir: &Path, source: ToolSource, options: &str) -> ToolVersion {
        let request = ToolRequest::new_with_options(
            Arc::new(BackendArg::new(
                "github:test/repo".to_string(),
                Some("github:test/repo".to_string()),
            )),
            "1.0.0",
            ToolVersionOptions {
                opts: toml::from_str::<indexmap::IndexMap<String, toml::Value>>(options)
                    .unwrap()
                    .into(),
                ..Default::default()
            },
            source,
        )
        .unwrap();
        let mut tv = ToolVersion::new(request, "1.0.0".to_string());
        tv.install_path = Some(dir.to_path_buf());
        tv
    }

    #[test]
    fn test_changed_install_options_do_not_match_the_install() {
        let backend = create_test_backend();
        let tmp = tempfile::tempdir().unwrap();
        let config = |options: &str| {
            install_options_tv(
                tmp.path(),
                ToolSource::MiseToml("/tmp/mise.toml".into()),
                options,
            )
        };
        let matches = |options: &str| backend.recorded_install_options_match(&config(options));

        // An install an older mise made has no record.
        assert!(matches("bin = 'tool'"));

        // Adding, changing and removing each option is noticed.
        for (one, other) in [
            ("bin = 'tool'", "bin = 'other'"),
            ("rename_exe = 'tool'", "rename_exe = { 'a-*' = 'a' }"),
            ("filter_bins = ['a']", "filter_bins = ['a', 'b']"),
            ("filter_bins = ['a,b']", "filter_bins = ['a', 'b']"),
            ("strip_components = 1", "strip_components = 0"),
            ("format = 'raw'", "format = 'zip'"),
            ("bin_path = 'bin'", "bin_path = 'sbin'"),
            ("asset_pattern = 'a-*'", "asset_pattern = 'b-*'"),
            ("matching = 'a'", "matching = 'b'"),
            // Picks between the tags `1.0.0` and `v1.0.0` of one version.
            ("version_regex = '^v'", "version_regex = '^[0-9]'"),
            ("libc = 'musl'", "libc = 'glibc'"),
        ] {
            backend.record_install_options(&config("")).unwrap();
            assert!(matches(""));
            assert!(!matches(one), "{one} was added");
            backend.record_install_options(&config(one)).unwrap();
            assert!(matches(one), "{one} did not change");
            assert!(!matches(other), "{one} became {other}");
            assert!(!matches(""), "{one} was removed");
        }

        // Another spelling of a value is not a change, nor is an option that
        // leaves the installed files alone.
        for (one, other) in [
            ("filter_bins = ['a', 'b']", "filter_bins = 'a, b'"),
            ("strip_components = 1", "strip_components = '1'"),
            ("libc = 'gnu'", "libc = 'glibc'"),
            ("bin = 'tool'", "bin = 'tool'\nprerelease = true"),
            // These choose a run of a `workflow`, and there is none.
            (
                "asset_pattern = 'a-*'",
                "asset_pattern = 'a-*'\nbranch = 'main'\nartifact_version_regex = 'a'",
            ),
            // `asset_pattern` picks the asset without these.
            (
                "asset_pattern = 'a-*'",
                "asset_pattern = 'a-*'\nmatching = 'a'\nmatching_regex = 'a'\nlibc = 'musl'\nno_app = true",
            ),
        ] {
            backend.record_install_options(&config(one)).unwrap();
            assert!(matches(other), "{one} and {other} are the same install");
        }
        backend
            .record_install_options(&config("workflow = 'build.yml'\nbranch = 'main'"))
            .unwrap();
        assert!(!matches("workflow = 'build.yml'\nbranch = 'dev'"));
        // A run has no tag for these to choose by.
        assert!(matches(
            "workflow = 'build.yml'\nbranch = 'main'\nversion_prefix = 'v'\nversion_regex = '^v'"
        ));
        // The default API with a login is the default API.
        backend
            .record_install_options(&config("api_url = 'https://user:hunter2@api.github.com'"))
            .unwrap();
        assert!(matches(""));
        assert!(matches("api_url = 'https://api.github.com'"));
        assert!(!matches("api_url = 'https://ghe.example/api/v3'"));
        // Nor is one that a `url` makes mise ignore.
        let platform = PlatformTarget::from_current().to_key();
        let url = format!("platforms.{platform}.url = 'https://example.com/tool.gz'");
        backend.record_install_options(&config(&url)).unwrap();
        assert!(matches(&format!(
            "asset_pattern = 'a-*'\nmatching = 'a'\nlibc = 'musl'\n{url}"
        )));
        let release = "version_regex = '^v'\nversion_prefix = 'v'\nworkflow = 'build.yml'";
        assert!(matches(&format!("{release}\n{url}")));
        // Additional assets are picked from the release, whatever the `url`.
        let url = format!("additional_asset_patterns = ['b-*']\n{url}");
        backend.record_install_options(&config(&url)).unwrap();
        assert!(matches(&url));
        assert!(!matches(&format!("{release}\n{url}")));

        file::write(tmp.path().join(INSTALL_OPTIONS_FILENAME), "not toml").unwrap();
        assert!(!matches(""));
    }

    #[test]
    fn test_install_options_of_stubs_and_bare_versions_are_not_compared() {
        let backend = create_test_backend();
        let tmp = tempfile::tempdir().unwrap();
        let tv =
            |source: ToolSource, options: &str| install_options_tv(tmp.path(), source, options);
        let stub = || ToolSource::ToolStub("/tmp/stub".into());
        let config = || ToolSource::MiseToml("/tmp/mise.toml".into());

        backend
            .record_install_options(&tv(stub(), "bin = 'stub'"))
            .unwrap();
        assert!(backend.recorded_install_options_match(&tv(config(), "bin = 'tool'")));

        backend
            .record_install_options(&tv(config(), "bin = 'tool'"))
            .unwrap();
        assert!(backend.recorded_install_options_match(&tv(stub(), "bin = 'stub'")));
        assert!(backend.recorded_install_options_match(&tv(ToolSource::Argument, "")));
        assert!(
            !backend.recorded_install_options_match(&tv(ToolSource::Argument, "bin = 'other'"))
        );

        // An option set to its default on the command line still asks for it.
        for (installed, default) in [
            ("no_app = true", "no_app = false"),
            ("filter_bins = ['a']", "filter_bins = []"),
            (
                "api_url = 'https://ghe.example/api/v3'",
                "api_url = 'https://api.github.com'",
            ),
        ] {
            backend
                .record_install_options(&tv(config(), installed))
                .unwrap();
            assert!(backend.recorded_install_options_match(&tv(ToolSource::Argument, "")));
            let asked = tv(ToolSource::Argument, default);
            assert!(!backend.recorded_install_options_match(&asked), "{default}");
        }
        // mise does not read an `api_url` for one platform.
        let platform = PlatformTarget::from_current().to_key();
        let unread = format!("platforms.{platform}.api_url = 'https://ghe.example/api/v3'");
        assert!(backend.recorded_install_options_match(&tv(ToolSource::Argument, &unread)));
    }

    #[test]
    fn test_registry_defaults_do_not_make_a_bare_version_ask_for_options() {
        let tmp = tempfile::tempdir().unwrap();
        let ba = Arc::new(BackendArg::from("rebar"));
        let backend = UnifiedGitBackend::from_arg((*ba).clone());
        let tv = |request: ToolRequest| {
            let mut tv = ToolVersion::new(request, "3.27.1".to_string());
            tv.install_path = Some(tmp.path().to_path_buf());
            tv
        };
        let with_option = |source: ToolSource, key: &str, value: &str| {
            let mut options = ToolVersionOptions::default();
            options.opts.insert(key.into(), value.into());
            tv(ToolRequest::new_with_options(ba.clone(), "3.27.1", options, source).unwrap())
        };
        let with_bin = |source: ToolSource, bin: &str| with_option(source, "bin", bin);
        let config = with_bin(ToolSource::MiseToml("/tmp/mise.toml".into()), "rb");
        let bare = tv(ToolRequest::new(ba.clone(), "3.27.1", ToolSource::Argument).unwrap());
        assert_eq!(
            bare.request
                .options()
                .get_string("asset_pattern")
                .as_deref(),
            Some("rebar3"),
            "the registry entry this test relies on sets no option any more"
        );

        backend.record_install_options(&config).unwrap();
        assert!(backend.recorded_install_options_match(&config));
        assert!(backend.recorded_install_options_match(&bare));
        assert!(!backend.recorded_install_options_match(&with_bin(ToolSource::Argument, "other")));
        // The registry's `asset_pattern` makes mise ignore `matching`.
        let ignored = with_option(ToolSource::Argument, "matching", "rebar");
        assert!(backend.recorded_install_options_match(&ignored));
        let ignored = with_option(ToolSource::Argument, "no_app", "false");
        assert!(backend.recorded_install_options_match(&ignored));
    }

    #[test]
    fn test_install_options_record_holds_no_credentials() {
        let backend = create_test_backend();
        let tmp = tempfile::tempdir().unwrap();
        let platform = PlatformTarget::from_current().to_key();
        let tv = |login: &str, id: &str, token: &str| {
            let url = format!("https://{login}@example.com/tool.gz?id={id}&private_token={token}");
            install_options_tv(
                tmp.path(),
                ToolSource::MiseToml("/tmp/mise.toml".into()),
                &format!("platforms.{platform}.url = '{url}'"),
            )
        };
        let installed = tv("user:hunter2", "1", "s3cret");
        backend.record_install_options(&installed).unwrap();
        let body = file::read_to_string(tmp.path().join(INSTALL_OPTIONS_FILENAME)).unwrap();
        assert!(body.contains("example.com/tool.gz?id=1"), "{body}");
        assert!(!body.contains("hunter2"), "{body}");
        assert!(!body.contains("s3cret"), "{body}");
        assert!(backend.recorded_install_options_match(&installed));
        // Another credential downloads the same file; another file does not match.
        assert!(backend.recorded_install_options_match(&tv("user:new", "1", "rotated")));
        assert!(!backend.recorded_install_options_match(&tv("user:hunter2", "2", "s3cret")));
    }

    #[test]
    fn test_additional_archive_overlays_existing_install() {
        use std::io::Write;

        let backend = create_test_backend();
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("install");
        std::fs::create_dir_all(&install_path).unwrap();
        std::fs::write(install_path.join("ollama"), b"base").unwrap();
        std::fs::write(install_path.join("README"), b"keep").unwrap();

        let archive_path = tmp.path().join("ollama-rocm.zip");
        let archive = std::fs::File::create(&archive_path).unwrap();
        let mut zip = zip::ZipWriter::new(archive);
        zip.start_file(
            "lib/ollama/rocm/libhip.so",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"rocm").unwrap();
        zip.start_file("ollama", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"overlaid").unwrap();
        zip.finish().unwrap();

        backend
            .install_additional_archive(&install_path, &archive_path, None)
            .unwrap();

        assert_eq!(
            std::fs::read(install_path.join("ollama")).unwrap(),
            b"overlaid"
        );
        assert_eq!(std::fs::read(install_path.join("README")).unwrap(), b"keep");
        assert_eq!(
            std::fs::read(install_path.join("lib/ollama/rocm/libhip.so")).unwrap(),
            b"rocm"
        );
    }

    #[test]
    fn test_filter_bins_falls_back_to_base_when_platform_value_is_empty() {
        use crate::backend::static_helpers::platform_aliases;

        let backend = create_test_backend();
        let (os, arch) = platform_aliases().into_iter().next().unwrap();
        let mut linux = toml::Table::new();
        linux.insert("filter_bins".into(), toml::Value::Array(vec![]));
        let mut platforms = toml::Table::new();
        platforms.insert(format!("{os}-{arch}"), toml::Value::Table(linux));

        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "filter_bins".to_string(),
            toml::Value::String("base-bin".to_string()),
        );
        opts.opts
            .insert("platforms".to_string(), toml::Value::Table(platforms));

        assert_eq!(
            backend.options(&opts).filter_bins(),
            Some(vec!["base-bin".to_string()])
        );
    }

    #[test]
    fn test_pick_by_pattern_basic() {
        // Single-match cases that the old `matches_pattern` test covered.
        let backend = create_test_backend();
        let matches = |asset: &str, pat: &str| {
            backend
                .pick_by_pattern(vec![asset.to_string()], pat, |s| s.as_str())
                .is_some()
        };
        assert!(matches("test-v1.0.0.zip", "test-*"));
        assert!(!matches("other-v1.0.0.zip", "test-*"));
    }

    #[test]
    fn test_additional_artifacts_must_match_pattern_order() {
        let backend = create_test_backend();
        let backend_arg = Arc::new(BackendArg::new(
            "github:test/repo".to_string(),
            Some("github:test/repo".to_string()),
        ));
        let request =
            ToolRequest::new(backend_arg, "1.0.0", crate::toolset::ToolSource::Unknown).unwrap();
        let tv = ToolVersion::new(request, "1.0.0".to_string());
        let target = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        let patterns = vec!["base-*.tar.gz".to_string(), "extra-*.tar.gz".to_string()];
        let artifacts = vec![
            ArtifactInfo {
                url: "https://example.com/base-1.0.0.tar.gz".to_string(),
                ..Default::default()
            },
            ArtifactInfo {
                url: "https://example.com/extra-1.0.0.tar.gz".to_string(),
                ..Default::default()
            },
        ];

        assert!(backend.additional_artifacts_match_patterns(&tv, &target, &patterns, &artifacts));
        assert!(!backend.additional_artifacts_match_patterns(
            &tv,
            &target,
            &patterns,
            &[artifacts[1].clone(), artifacts[0].clone()],
        ));
        assert!(!backend.additional_artifacts_match_patterns(&tv, &target, &[], &artifacts));
    }

    #[test]
    fn test_pick_by_pattern_shortest_match_wins() {
        // When asset_pattern matches more than one asset, prefer the shortest
        // (then lexicographic for determinism). Mirrors the auto-detection
        // tiebreaker so users don't get the GitHub-API-order asset on a
        // broad pattern like `*linux*64`.
        // See: https://github.com/jdx/mise/discussions/9358
        let backend = create_test_backend();
        let assets = vec![
            "cloudflared-fips-linux-amd64".to_string(),
            "cloudflared-linux-amd64".to_string(),
        ];
        let picked = backend.pick_by_pattern(assets.clone(), "*linux*64", |s| s.as_str());
        assert_eq!(picked.as_deref(), Some("cloudflared-linux-amd64"));

        // Order-independent.
        let assets_reordered = vec![
            "cloudflared-linux-amd64".to_string(),
            "cloudflared-fips-linux-amd64".to_string(),
        ];
        let picked = backend.pick_by_pattern(assets_reordered, "*linux*64", |s| s.as_str());
        assert_eq!(picked.as_deref(), Some("cloudflared-linux-amd64"));
    }

    #[test]
    fn test_pick_by_pattern_no_match() {
        let backend = create_test_backend();
        let assets = vec!["a.zip".to_string(), "b.zip".to_string()];
        let picked = backend.pick_by_pattern(assets, "c.zip", |s| s.as_str());
        assert!(picked.is_none());
    }

    #[test]
    fn test_pick_by_pattern_exact_match() {
        // Anchored pattern with no wildcards only matches one asset.
        let backend = create_test_backend();
        let assets = vec![
            "cloudflared-fips-linux-amd64".to_string(),
            "cloudflared-linux-amd64".to_string(),
        ];
        let picked = backend.pick_by_pattern(assets, "cloudflared-linux-amd64", |s| s.as_str());
        assert_eq!(picked.as_deref(), Some("cloudflared-linux-amd64"));
    }

    #[test]
    fn test_pick_slsa_provenance_follows_selected_foreign_platform_asset() {
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let assets = vec![
            "wsl-secret-service-linux-amd64".to_string(),
            "wsl-secret-service-linux-amd64.intoto.jsonl".to_string(),
            "wincred-helper-windows-amd64.exe".to_string(),
            "wincred-helper-windows-amd64.exe.intoto.jsonl".to_string(),
        ];

        assert_eq!(
            pick_slsa_provenance(&picker, &assets, "wincred-helper-windows-amd64.exe").as_deref(),
            Some("wincred-helper-windows-amd64.exe.intoto.jsonl")
        );
    }

    #[test]
    fn test_pick_slsa_provenance_falls_back_to_platform_picker() {
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let assets = vec![
            "tool-windows-amd64.provenance.json".to_string(),
            "tool-linux-amd64.provenance.json".to_string(),
        ];

        assert_eq!(
            pick_slsa_provenance(&picker, &assets, "tool-linux-amd64").as_deref(),
            Some("tool-linux-amd64.provenance.json")
        );
    }

    /// A libc token in the tool's own name must not rank the provenance files, in either
    /// listing order, when no sidecar is named after the archive.
    #[test]
    fn test_slsa_provenance_ignores_libc_in_the_tool_name() {
        let picker = AssetPicker::with_libc(
            "linux".to_string(),
            "x86_64".to_string(),
            Some("musl".to_string()),
        )
        .with_preferred_name("gnu-tool");
        let gnu = "gnu-tool-linux-x64-gnu.intoto.jsonl".to_string();
        let musl = "gnu-tool-linux-x64-musl.intoto.jsonl".to_string();
        for assets in [
            vec![gnu.clone(), musl.clone()],
            vec![musl.clone(), gnu.clone()],
        ] {
            assert_eq!(
                pick_slsa_provenance(&picker, &assets, "gnu-tool-linux-x64-musl.tar.gz").as_deref(),
                Some(musl.as_str())
            );
        }
    }

    /// An artifact whose name looks like provenance must not be offered as its own
    /// provenance: downloading it a second time would replace the verified file.
    #[test]
    fn test_pick_slsa_provenance_never_returns_selected_asset() {
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), None);
        let assets = vec!["tool-linux-x64-provenance".to_string()];
        assert_eq!(
            pick_slsa_provenance(&picker, &assets, "tool-linux-x64-provenance"),
            None
        );

        let assets = vec![
            "tool-linux-x64-provenance".to_string(),
            "tool-linux-x64.provenance.json".to_string(),
        ];
        assert_eq!(
            pick_slsa_provenance(&picker, &assets, "tool-linux-x64-provenance").as_deref(),
            Some("tool-linux-x64.provenance.json")
        );
    }

    fn github_release(assets: Vec<&str>) -> github::GithubRelease {
        github::GithubRelease {
            tag_name: "v1.0.0".into(),
            draft: false,
            prerelease: false,
            created_at: "2026-01-01T00:00:00Z".into(),
            published_at: None,
            assets: assets
                .into_iter()
                .map(|name| github::GithubAsset {
                    from_versions_host: false,
                    name: name.into(),
                    browser_download_url: format!("https://example.com/{name}"),
                    url: format!("https://api.example.com/{name}"),
                    digest: None,
                    updated_at: None,
                })
                .collect(),
        }
    }

    fn gitlab_release(sources: Vec<&str>, links: Vec<&str>) -> gitlab::GitlabRelease {
        gitlab::GitlabRelease {
            tag_name: "v1.0.0".into(),
            description: None,
            created_at: None,
            released_at: None,
            assets: gitlab::GitlabAssets {
                sources: sources
                    .into_iter()
                    .map(|format| gitlab::GitlabAssetSource {
                        format: format.into(),
                        url: "https://example.com/source".into(),
                    })
                    .collect(),
                links: links
                    .into_iter()
                    .enumerate()
                    .map(|(i, name)| gitlab::GitlabAssetLink {
                        id: i as i64,
                        name: name.into(),
                        url: format!("https://example.com/{name}"),
                        direct_asset_url: format!("https://example.com/d/{name}"),
                        link_type: "other".into(),
                    })
                    .collect(),
            },
        }
    }

    fn forgejo_release(assets: Vec<&str>) -> forgejo::ForgejoRelease {
        forgejo::ForgejoRelease {
            id: 1,
            tag_name: "v1.0.0".into(),
            draft: false,
            prerelease: false,
            created_at: "2026-01-01T00:00:00Z".into(),
            assets: assets
                .into_iter()
                .enumerate()
                .map(|(i, name)| forgejo::ForgejoAsset {
                    id: i as u64,
                    name: name.into(),
                    uuid: format!("uuid-{i}"),
                    browser_download_url: format!("https://example.com/{name}"),
                })
                .collect(),
        }
    }

    #[test]
    fn test_a_release_with_no_assets_is_not_listable() {
        // Nothing is attached, so every asset-selection path would end in
        // "No matching asset found" -- there is no source archive fallback.
        // Measured cases: pypa/hatch hatch-v1.7.0 and kitlangton/ghui v0.3.3.
        assert!(!github_release_has_assets(&github_release(vec![])));
        assert!(github_release_has_assets(&github_release(vec![
            "tool-x86_64-unknown-linux-gnu.tar.gz"
        ])));

        assert!(!forgejo_release_has_assets(&forgejo_release(vec![])));
        assert!(forgejo_release_has_assets(&forgejo_release(vec![
            "tool-linux.tar.gz"
        ])));
    }

    #[test]
    fn test_a_configured_url_exempts_a_tool_from_the_asset_check() {
        // `url` short-circuits asset selection during install
        // (`resolve_asset_for_target` returns before any picker runs), so those
        // releases install without carrying an asset and must stay listed.
        let backend = create_test_backend();
        let has_url = |opts: &ToolVersionOptions| backend.options(opts).has_direct_url();

        assert!(!has_url(&ToolVersionOptions::default()));

        // A bare top-level `url` is *not* an exemption: install reads the
        // option through `platform_string_for_target_without_base`, which
        // resolves only the platform-scoped spellings and never falls back to
        // this one. Exempting it would keep asset-less releases listed for a
        // tool that still runs asset selection and still fails.
        let mut base = ToolVersionOptions::default();
        base.opts.insert(
            "url".into(),
            toml::Value::String("https://example.com/tool.tar.gz".into()),
        );
        assert!(!has_url(&base));

        // Platform-scoped, which is how the option has to be written to take
        // effect. The check has to see it without a target, because one version
        // list is shared across platforms.
        let mut scoped = ToolVersionOptions::default();
        let mut linux = toml::Table::new();
        linux.insert(
            "url".into(),
            toml::Value::String("https://example.com/tool-linux.tar.gz".into()),
        );
        let mut platforms = toml::Table::new();
        platforms.insert("linux-x64".into(), toml::Value::Table(linux));
        scoped
            .opts
            .insert("platforms".into(), toml::Value::Table(platforms));
        assert!(has_url(&scoped));

        // The flat spelling of the same thing.
        let mut flat = ToolVersionOptions::default();
        flat.opts.insert(
            "platform_linux_x64_url".into(),
            toml::Value::String("https://example.com/tool-linux.tar.gz".into()),
        );
        assert!(has_url(&flat));

        // An arch that contains an underscore still resolves: the split takes
        // the first underscore only.
        let mut underscored_arch = ToolVersionOptions::default();
        underscored_arch.opts.insert(
            "platform_linux_x86_64_url".into(),
            toml::Value::String("https://example.com/tool-linux.tar.gz".into()),
        );
        assert!(has_url(&underscored_arch));

        // Shapes that *look* platform-scoped but name no platform the install
        // path ever asks for. `lookup_platform_value_for_aliases` only builds
        // `{os}-{arch}` keys, so neither of these is ever read, and counting
        // them would list releases that cannot be installed.
        let mut nested_without_platform = ToolVersionOptions::default();
        let mut bare = toml::Table::new();
        bare.insert(
            "url".into(),
            toml::Value::String("https://example.com/tool.tar.gz".into()),
        );
        nested_without_platform
            .opts
            .insert("platforms".into(), toml::Value::Table(bare));
        assert!(!has_url(&nested_without_platform));

        let mut os_only_nested = ToolVersionOptions::default();
        let mut linux_only = toml::Table::new();
        linux_only.insert(
            "url".into(),
            toml::Value::String("https://example.com/tool.tar.gz".into()),
        );
        let mut os_only_platforms = toml::Table::new();
        os_only_platforms.insert("linux".into(), toml::Value::Table(linux_only));
        os_only_nested
            .opts
            .insert("platforms".into(), toml::Value::Table(os_only_platforms));
        assert!(!has_url(&os_only_nested));

        let mut os_only_flat = ToolVersionOptions::default();
        os_only_flat.opts.insert(
            "platform_linux_url".into(),
            toml::Value::String("https://example.com/tool.tar.gz".into()),
        );
        assert!(!has_url(&os_only_flat));

        // Values are judged by the two lookups the install path uses, not by a
        // separate rule here. A table has no scalar reading, so
        // `get_nested_string` returns `None` and asset selection still runs.
        let mut table_valued = ToolVersionOptions::default();
        let mut inner = toml::Table::new();
        inner.insert("href".into(), toml::Value::String("https://x".into()));
        let mut linux_table = toml::Table::new();
        linux_table.insert("url".into(), toml::Value::Table(inner));
        let mut table_platforms = toml::Table::new();
        table_platforms.insert("linux-x64".into(), toml::Value::Table(linux_table));
        table_valued
            .opts
            .insert("platforms".into(), toml::Value::Table(table_platforms));
        assert!(!has_url(&table_valued));

        // A non-string scalar *is* read: `get_nested_string` renders it, so
        // install short-circuits asset selection with the string "false" and
        // fails on the download rather than on asset matching. Rejecting it
        // here would filter releases out of a listing for a tool whose install
        // path never runs asset selection -- the direction that hides
        // installable versions.
        let mut boolean_valued = ToolVersionOptions::default();
        let mut linux_bool = toml::Table::new();
        linux_bool.insert("url".into(), toml::Value::Boolean(false));
        let mut bool_platforms = toml::Table::new();
        bool_platforms.insert("linux-x64".into(), toml::Value::Table(linux_bool));
        boolean_valued
            .opts
            .insert("platforms".into(), toml::Value::Table(bool_platforms));
        assert!(has_url(&boolean_valued));

        // A neighbouring option that merely ends in `url` is not one.
        let mut unrelated = ToolVersionOptions::default();
        unrelated.opts.insert(
            "api_url".into(),
            toml::Value::String("https://api.github.example".into()),
        );
        assert!(!has_url(&unrelated));

        // The two platform-scoped spellings of the same thing must agree, so
        // they cannot land in different cache partitions.
        assert_eq!(
            backend.options(&scoped).has_direct_url(),
            backend.options(&flat).has_direct_url()
        );
    }

    #[test]
    fn test_direct_url_cache_context_isolates_only_departures_from_the_registry() {
        // Both cases where the tool agrees with the registry share the default
        // partition — which is what keeps mise-versions usable. That matters
        // most for the second one: a registry entry that ships platform URLs
        // gives every client the same exemption, and mise-versions is built
        // from that same configuration.
        assert_eq!(direct_url_cache_context(false, false), None);
        assert_eq!(direct_url_cache_context(true, true), None);

        // A local config that adds an exemption the registry does not have, and
        // one that takes away an exemption the registry does have, are both
        // departures and both need their own entry.
        let added = direct_url_cache_context(true, false);
        let removed = direct_url_cache_context(false, true);
        assert!(added.is_some());
        assert!(removed.is_some());

        // ...and they are not the same entry: the two produce different lists.
        assert_ne!(added, removed);
    }

    #[test]
    fn test_a_local_platforms_table_cannot_erase_the_registry_url_baseline() {
        use crate::toolset::{ResolvedToolOptions, ToolOptionSource};

        let backend = create_test_backend();
        let has_url = |opts: &ToolVersionOptions| backend.options(opts).has_direct_url();

        // `platforms.<os>-<arch>.url`, the shape the install path reads.
        let platforms_url = |platform: &str| {
            let mut entry = toml::Table::new();
            entry.insert(
                "url".into(),
                toml::Value::String("https://example.com/tool.tar.gz".into()),
            );
            let mut platforms = toml::Table::new();
            platforms.insert(platform.into(), toml::Value::Table(entry));
            let mut opts = ToolVersionOptions::default();
            opts.opts
                .insert("platforms".into(), toml::Value::Table(platforms));
            opts
        };

        // The registry entry declares a platform URL, so every client gets the
        // exemption and the canonical listing is the unfiltered one.
        let registry = platforms_url("linux-x64");
        let baseline = has_url(&registry);
        assert!(baseline);

        // A local `[platforms]` table carrying no `url` replaces it wholesale.
        // This tool therefore *does* filter asset-less releases and must not
        // read the canonical listing.
        let mut local = ToolVersionOptions::default();
        let mut entry = toml::Table::new();
        entry.insert("checksum".into(), toml::Value::String("sha256:abc".into()));
        let mut platforms = toml::Table::new();
        platforms.insert("linux-x64".into(), toml::Value::Table(entry));
        local
            .opts
            .insert("platforms".into(), toml::Value::Table(platforms));

        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(&registry, ToolOptionSource::Registry);
        resolved.apply_overrides(&local, ToolOptionSource::Config);
        let effective = has_url(resolved.effective());
        assert!(!effective);

        // Reading the registry entry itself keeps the baseline, so the
        // departure is seen and the listing gets its own partition.
        assert!(direct_url_cache_context(effective, baseline).is_some());

        // The provenance reconstruction this replaces loses it: `platforms` is
        // one top-level key, so the local table takes the attribution with it
        // and the registry-filtered view is empty. Both sides then read
        // `false`, no context is produced, and the filtered configuration lands
        // on the shared unfiltered partition.
        let reconstructed = resolved.options_from_sources(&[ToolOptionSource::Registry]);
        let lost_baseline = has_url(&reconstructed);
        assert!(!lost_baseline);
        assert_eq!(direct_url_cache_context(effective, lost_baseline), None);

        // The mirror case: a local table that moves the `url` to another
        // platform still matches the registry baseline, so it stays on the
        // shared partition rather than being isolated for nothing.
        let mut mirrored = ResolvedToolOptions::default();
        mirrored.apply_overrides(&registry, ToolOptionSource::Registry);
        mirrored.apply_overrides(&platforms_url("macos-arm64"), ToolOptionSource::Config);
        let moved_url = has_url(mirrored.effective());
        assert!(moved_url);
        assert_eq!(direct_url_cache_context(moved_url, baseline), None);
    }

    #[test]
    fn test_forge_download_name_is_the_url_filename() {
        let gitlab = "https://gitlab.com/o/r/-/releases/1.0/downloads";
        assert_eq!(
            forge_download_name(&format!("{gitlab}/tool-linux.tar.gz")),
            "tool-linux.tar.gz"
        );
        assert_eq!(
            forge_download_name(&format!("{gitlab}/download.tar.gz")),
            "download.tar.gz"
        );
        assert_eq!(
            forge_download_name(&format!("{gitlab}/tool-linux-amd64")),
            "tool-linux-amd64"
        );
        assert_eq!(
            forge_download_name(
                "https://codeberg.org/o/r/releases/download/v1.0.0/hello-world-1.0.0.tar.gz"
            ),
            "hello-world-1.0.0.tar.gz"
        );
    }

    #[test]
    fn gitlab_and_forgejo_record_install_trees() {
        for full in ["github:o/r", "gitlab:o/r", "forgejo:o/r"] {
            let backend = UnifiedGitBackend::from_arg(BackendArg::from(full));
            let tv = crate::backend::static_helpers::test_tool_version(&backend, "1.0.0", &[]);
            assert!(backend.records_install_tree(&tv), "{full}");
        }
    }

    #[test]
    fn test_gitlab_auto_generated_sources_do_not_count_as_assets() {
        // The case that makes GitLab need its own predicate: `assets.sources`
        // is the auto-generated zip/tar.gz of the tag and is always populated,
        // so testing the whole `assets` struct would never exclude anything.
        // Only `links` is read by the install path.
        let sources_only = gitlab_release(vec!["zip", "tar.gz"], vec![]);
        assert!(!gitlab_release_has_assets(&sources_only));

        let with_link = gitlab_release(vec!["zip", "tar.gz"], vec!["tool-linux.tar.gz"]);
        assert!(gitlab_release_has_assets(&with_link));
    }

    #[test]
    fn test_version_prefix_functionality() {
        let backend = create_test_backend();
        let default_raw_opts = ToolVersionOptions::default();
        let default_opts = backend.options(&default_raw_opts);

        // Test with no version prefix configured
        assert_eq!(
            backend.strip_version_prefix("v1.0.0", &default_opts),
            "1.0.0"
        );
        assert_eq!(
            backend.strip_version_prefix("1.0.0", &default_opts),
            "1.0.0"
        );

        // Test projectname@version format - only strips if prefix matches repo name
        // Backend uses "github:test/repo" so repo short name is "repo", full name is "test/repo"
        assert_eq!(
            backend.strip_version_prefix("repo@0.15.0", &default_opts),
            "0.15.0"
        );
        assert_eq!(
            backend.strip_version_prefix("repo@1.2.3", &default_opts),
            "1.2.3"
        );
        // Also accepts full repo name as prefix
        assert_eq!(
            backend.strip_version_prefix("test/repo@2.0.0", &default_opts),
            "2.0.0"
        );
        // Should NOT strip if prefix doesn't match repo name (prevents listing
        // versions that can't be installed)
        assert_eq!(
            backend.strip_version_prefix("other_package@0.15.0", &default_opts),
            "other_package@0.15.0"
        );
        // Should not match if part after @ doesn't start with a digit
        assert_eq!(
            backend.strip_version_prefix("repo@beta", &default_opts),
            "repo@beta"
        );

        // Test with custom version prefix
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "version_prefix".to_string(),
            toml::Value::String("release-".to_string()),
        );
        let opts = backend.options(&opts);

        assert_eq!(
            backend.strip_version_prefix("release-1.0.0", &opts),
            "1.0.0"
        );
        assert_eq!(backend.strip_version_prefix("1.0.0", &opts), "1.0.0");
        // A tag that repeats the prefix keeps one copy in the listed version.
        // The listed version is still installable: the install path prefixes it
        // again to get back to the tag. See `tag_candidates` in static_helpers.
        assert_eq!(
            backend.strip_version_prefix("release-release-1.0.0", &opts),
            "release-1.0.0"
        );
    }

    #[test]
    fn test_slsa_source_tag_must_name_the_version() {
        let backend = create_test_backend();
        let backend_arg = Arc::new(BackendArg::new(
            "github:test/repo".to_string(),
            Some("github:test/repo".to_string()),
        ));
        let request =
            ToolRequest::new(backend_arg, "1.0.0", crate::toolset::ToolSource::Unknown).unwrap();
        let tv = ToolVersion::new(request, "1.0.0".to_string());
        let raw_opts = ToolVersionOptions::default();
        let opts = backend.options(&raw_opts);
        let release = |tag: &str| github::GithubRelease {
            tag_name: tag.into(),
            ..github_release(vec![])
        };

        for tag in ["v1.0.0", "1.0.0", "repo@1.0.0"] {
            assert_eq!(
                backend.slsa_source_tag(&tv, &opts, &release(tag)),
                Some(tag)
            );
        }
        // A release tagged for another version names no tag for 1.0.0:
        // checking against it would let 0.9.0's provenance pass.
        assert_eq!(
            backend.slsa_source_tag(&tv, &opts, &release("v0.9.0")),
            None
        );
    }

    #[test]
    fn test_attestation_tags_must_name_the_version() {
        let backend = create_test_backend();
        let tv = |version: &str| {
            let backend_arg = Arc::new(BackendArg::new(
                "github:test/repo".to_string(),
                Some("github:test/repo".to_string()),
            ));
            let source = crate::toolset::ToolSource::Unknown;
            let request = ToolRequest::new(backend_arg, version, source).unwrap();
            ToolVersion::new(request, version.to_string())
        };
        let asset = |tag: &str| ReleaseAsset {
            name: "tool-linux.tar.gz".to_string(),
            url: format!("https://github.com/test/repo/releases/download/{tag}/tool-linux.tar.gz"),
            url_api: String::new(),
            digest: None,
            release_tag: None,
        };
        let target = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        let tags = |options: &[(&str, &str)], version: &str, tag: &str| {
            let mut opts = ToolVersionOptions::default();
            for (key, value) in options {
                opts.opts
                    .insert(key.to_string(), toml::Value::String(value.to_string()));
            }
            let opts = backend.options(&opts);
            let api_url = opts.api_url();
            backend.attestation_tags(&tv(version), &opts, &api_url, &asset(tag), &target)
        };
        let spellings = ["v1.0.0", "1.0.0", "repo@1.0.0", "test/repo@1.0.0"];

        assert_eq!(tags(&[], "1.0.0", "v1.0.0"), spellings);
        // A URL that names another version adds no tag for 1.0.0: accepting
        // it would let 0.9.0's attestation pass.
        assert_eq!(tags(&[], "1.0.0", "v0.9.0"), spellings);
        assert_eq!(tags(&[], "1.0.0", "build-42"), spellings);
        // A tag that spells the version another way is added.
        let prefixed = tags(&[("version_prefix", "release-")], "1.0.0", "v1.0.0");
        assert_eq!(prefixed.last().unwrap(), "v1.0.0");
        // So is the tag in a URL that the tool's options wrote for the platform.
        let url = asset("build-42").url;
        let with_url = tags(&[("platform_linux_x64_url", &url)], "1.0.0", "build-42");
        assert_eq!(with_url.last().unwrap(), "build-42");
        // That option vouches for its own URL only: an asset URL from a
        // lockfile or a release listing that names another tag adds nothing.
        let elsewhere = tags(&[("platform_linux_x64_url", &url)], "1.0.0", "v0.9.0");
        assert!(
            !elsewhere.iter().any(|i: &String| i == "v0.9.0"),
            "{elsewhere:?}"
        );
        assert_eq!(elsewhere.last().unwrap(), "build-42");
        // The option's tag is read after rendering it for the version.
        let templated =
            "https://github.com/test/repo/releases/download/nightly-{{ version }}/tool.tar.gz";
        let rendered = tags(&[("platform_linux_x64_url", templated)], "1.0.0", "v0.9.0");
        assert_eq!(rendered.last().unwrap(), "nightly-1.0.0");
        // Nothing spells `latest`.
        assert!(tags(&[], "latest", "v1.0.0").is_empty());
    }

    #[test]
    fn test_matching_options_are_install_time_keys() {
        // `matching`/`matching_regex` must be install-time-only keys so a stale
        // cached filter from a prior install can't silently override what's in
        // mise.toml now. They are deliberately NOT folded into the install path
        // (that stays keyed by tool name + version) — `tool_alias` is the way to
        // install multiple binaries from one repo into distinct dirs.
        let keys = install_time_option_keys();
        assert!(keys.iter().any(|i| i == "matching"));
        assert!(keys.iter().any(|i| i == "matching_regex"));
    }

    #[test]
    fn test_additional_asset_patterns_is_an_install_time_key() {
        assert!(
            install_time_option_keys()
                .iter()
                .any(|i| i == "additional_asset_patterns")
        );
    }

    #[test]
    fn test_discover_bin_paths_keeps_bin_path_in_install_dir() {
        use crate::backend::static_helpers::test_tool_version;
        let backend = create_test_backend();

        let tv = test_tool_version(&backend, "1.0.0", &[("bin_path", "t-{{ version }}/bin")]);
        assert_eq!(
            backend.discover_bin_paths(&tv).unwrap(),
            vec![tv.install_path().join("t-1.0.0/bin")]
        );

        // The rendered value is what gets checked, not the template.
        for bin_path in ["/proc/self/cwd/evil", "../../evil", "{{ '..' }}/evil"] {
            let tv = test_tool_version(&backend, "1.0.0", &[("bin_path", bin_path)]);
            let err = backend.discover_bin_paths(&tv).unwrap_err();
            assert!(
                err.to_string().contains("inside the install directory"),
                "unexpected error for {bin_path:?}: {err}"
            );
        }
    }

    #[test]
    fn test_layout_options_are_install_time_keys() {
        for backend_type in [
            BackendType::Github,
            BackendType::Gitlab,
            BackendType::Forgejo,
        ] {
            for key in ["bin", "rename_exe", "bin_path"] {
                assert!(
                    crate::backend::is_install_time_option_key_for_type(&backend_type, key),
                    "{key} must be an install-time key for {backend_type:?}"
                );
            }
        }
    }

    #[test]
    fn test_libc_option_is_validated_and_locked() {
        let linux = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        let libc_opts = |value: &str| {
            let mut opts = ToolVersionOptions::default();
            opts.opts
                .insert("libc".to_string(), toml::Value::String(value.to_string()));
            opts
        };
        let backend = create_test_backend();
        let glibc = libc_opts("glibc");
        assert_eq!(backend.options(&glibc).libc().unwrap(), Some("gnu"));
        assert_eq!(
            backend.options(&glibc).lockfile_options(&linux).get("libc"),
            Some(&"gnu".to_string())
        );
        let musl = libc_opts("musl");
        assert_eq!(
            backend.options(&musl).lockfile_options(&linux).get("libc"),
            Some(&"musl".to_string())
        );
        let unset = ToolVersionOptions::default();
        assert!(
            !backend
                .options(&unset)
                .lockfile_options(&linux)
                .contains_key("libc")
        );

        let bad = libc_opts("uclibc");
        let err = backend.options(&bad).libc().unwrap_err();
        assert!(
            err.to_string().contains("invalid github `libc` option"),
            "{err}"
        );
        let gitlab = UnifiedGitBackend::from_arg(BackendArg::from("gitlab:o/r"));
        let err = gitlab.options(&bad).libc().unwrap_err();
        assert!(
            err.to_string().contains("invalid gitlab `libc` option"),
            "{err}"
        );
        // Locking fails rather than dropping the option, so an older entry without it
        // cannot match and hand the install its URL.
        let mut request = ToolRequest::new(
            backend.ba().clone(),
            "1.0.0",
            crate::toolset::ToolSource::Unknown,
        )
        .unwrap();
        request.set_options(bad.clone());
        let err = backend
            .resolve_lockfile_options(&request, &linux)
            .unwrap_err();
        assert!(
            err.to_string().contains("invalid github `libc` option"),
            "{err}"
        );
        assert!(
            !backend
                .options(&bad)
                .lockfile_options(&linux)
                .contains_key("libc")
        );

        // Provenance follows the libc the picked archive names. When it names none, the
        // tool's libc applies, except when `asset_pattern` or a `url` picked the binary.
        let provenance_libc = |opts: &ToolVersionOptions, explicit: bool, asset: &str| {
            backend
                .options(opts)
                .libc_for_provenance(&linux, explicit, asset, &backend.preferred_asset_name())
                .unwrap()
        };
        assert_eq!(
            provenance_libc(&musl, false, "tool-linux-musl.tar.gz").as_deref(),
            Some("musl")
        );
        assert_eq!(
            provenance_libc(&musl, true, "tool-linux-gnu.tar.gz").as_deref(),
            Some("gnu")
        );
        assert_eq!(provenance_libc(&musl, true, "tool-linux.tar.gz"), None);
        assert_eq!(
            provenance_libc(&musl, false, "tool-linux.tar.gz").as_deref(),
            Some("musl")
        );
        // A direct platform `url` to a musl archive on a glibc host, with no sidecar named after
        // it: the musl provenance still outranks the gnu one.
        let mut direct = ToolVersionOptions::default();
        direct.opts.insert(
            "platform_linux_x64_url".to_string(),
            toml::Value::String("https://example.com/tool-linux-musl.tar.gz".to_string()),
        );
        let libc = provenance_libc(&direct, false, "tool-linux-musl.tar.gz");
        assert_eq!(libc.as_deref(), Some("musl"));
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), libc);
        let assets = vec![
            "tool-linux-gnu.intoto.jsonl".to_string(),
            "tool-linux-musl.intoto.jsonl".to_string(),
        ];
        assert_eq!(
            pick_slsa_provenance(&picker, &assets, "tool-linux-musl.tar.gz").as_deref(),
            Some("tool-linux-musl.intoto.jsonl")
        );
        let mut direct_plain = libc_opts("musl");
        direct_plain.opts.insert(
            "platform_linux_x64_url".to_string(),
            toml::Value::String("https://example.com/tool.tar.gz".to_string()),
        );
        assert_eq!(provenance_libc(&direct_plain, false, "tool.tar.gz"), None);
        let mut patterned = libc_opts("musl");
        patterned.opts.insert(
            "asset_pattern".to_string(),
            toml::Value::String("tool-linux-gnu.tar.gz".to_string()),
        );
        assert_eq!(
            provenance_libc(&patterned, false, "tool-linux-gnu.tar.gz").as_deref(),
            Some("gnu")
        );
        // Without the option, an `asset_pattern` that picks the musl archive on a glibc
        // host ranks the musl provenance first.
        let mut musl_pattern = ToolVersionOptions::default();
        musl_pattern.opts.insert(
            "asset_pattern".to_string(),
            toml::Value::String("tool-linux-musl.tar.gz".to_string()),
        );
        let libc = provenance_libc(&musl_pattern, false, "tool-linux-musl.tar.gz");
        assert_eq!(libc.as_deref(), Some("musl"));
        let picker = AssetPicker::with_libc("linux".to_string(), "x86_64".to_string(), libc);
        let assets = vec![
            "tool-linux-gnu.tar.gz".to_string(),
            "tool-linux-gnu.tar.gz.intoto.jsonl".to_string(),
            "tool-linux-musl.tar.gz".to_string(),
            "tool-linux-musl.tar.gz.intoto.jsonl".to_string(),
        ];
        assert_eq!(
            pick_slsa_provenance(&picker, &assets, "tool-linux-musl.tar.gz").as_deref(),
            Some("tool-linux-musl.tar.gz.intoto.jsonl")
        );
    }

    #[test]
    fn test_lockfile_options_use_target_artifact_inputs() {
        let backend = create_test_backend();
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "api_url".to_string(),
            toml::Value::String("https://github.example.com/api/v3".to_string()),
        );
        opts.opts.insert(
            "version_prefix".to_string(),
            toml::Value::String("release-".to_string()),
        );
        opts.opts.insert(
            "version_regex".to_string(),
            toml::Value::String(r"^release-\d".to_string()),
        );
        // matching/matching_regex are top-level (not per-platform) options; they
        // must round-trip into lockfile_options for every target so a relock on
        // another OS reproduces the same asset selection.
        opts.opts.insert(
            "matching".to_string(),
            toml::Value::String("tool".to_string()),
        );
        opts.opts.insert(
            "matching_regex".to_string(),
            toml::Value::String("^tool-".to_string()),
        );
        let mut platforms = toml::Table::new();
        let mut linux = toml::Table::new();
        linux.insert(
            "asset_pattern".to_string(),
            toml::Value::String("tool-*-linux.tar.gz".to_string()),
        );
        let mut windows = toml::Table::new();
        windows.insert(
            "asset_pattern".to_string(),
            toml::Value::String("tool-*-windows.zip".to_string()),
        );
        windows.insert("no_app".to_string(), toml::Value::Boolean(true));
        platforms.insert("linux-x64".to_string(), toml::Value::Table(linux));
        platforms.insert("windows-x64".to_string(), toml::Value::Table(windows));
        opts.opts
            .insert("platforms".to_string(), toml::Value::Table(platforms));

        let linux = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        let windows = PlatformTarget::new(crate::platform::Platform::parse("windows-x64").unwrap());

        assert_eq!(
            backend.options(&opts).lockfile_options(&linux),
            BTreeMap::from([
                (
                    "api_url".to_string(),
                    "https://github.example.com/api/v3".to_string()
                ),
                (
                    "asset_pattern".to_string(),
                    "tool-*-linux.tar.gz".to_string()
                ),
                ("matching".to_string(), "tool".to_string()),
                ("matching_regex".to_string(), "^tool-".to_string()),
                ("version_prefix".to_string(), "release-".to_string()),
                ("version_regex".to_string(), r"^release-\d".to_string()),
            ])
        );
        assert_eq!(
            backend.options(&opts).lockfile_options(&windows),
            BTreeMap::from([
                (
                    "api_url".to_string(),
                    "https://github.example.com/api/v3".to_string()
                ),
                (
                    "asset_pattern".to_string(),
                    "tool-*-windows.zip".to_string()
                ),
                ("matching".to_string(), "tool".to_string()),
                ("matching_regex".to_string(), "^tool-".to_string()),
                ("no_app".to_string(), "true".to_string()),
                ("version_prefix".to_string(), "release-".to_string()),
                ("version_regex".to_string(), r"^release-\d".to_string()),
            ])
        );
    }

    #[test]
    fn test_github_attestations_option_defaults_enabled() {
        let backend = create_test_backend();
        let opts = ToolVersionOptions::default();

        assert!(backend.options(&opts).github_attestations());
    }

    #[test]
    fn test_github_attestations_option_can_disable() {
        let backend = create_test_backend();
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "github_attestations".to_string(),
            toml::Value::Boolean(false),
        );

        assert!(!backend.options(&opts).github_attestations());
    }

    #[test]
    fn test_slsa_requires_both_signer_options() {
        let backend = create_test_backend();
        let mut opts = ToolVersionOptions::default();
        assert!(backend.options(&opts).slsa_signer().is_none());
        opts.opts.insert(
            "slsa_signer_identity".to_string(),
            toml::Value::String("https://github.com/example/workflow@refs/heads/main".to_string()),
        );
        assert!(backend.options(&opts).slsa_signer().is_none());
        opts.opts.insert(
            "slsa_signer_issuer".to_string(),
            toml::Value::String("https://token.actions.githubusercontent.com".to_string()),
        );
        let signer = backend.options(&opts).slsa_signer().unwrap();
        assert_eq!(signer.issuer, "https://token.actions.githubusercontent.com");
    }

    #[test]
    fn test_slsa_signer_identity_renders_resolved_version() {
        let backend = create_test_backend();
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "slsa_signer_identity".to_string(),
            toml::Value::String(
                "https://github.com/example/release.yml@refs/tags/v{{version}}".to_string(),
            ),
        );
        opts.opts.insert(
            "slsa_signer_issuer".to_string(),
            toml::Value::String("https://token.actions.githubusercontent.com".to_string()),
        );
        let ba = Arc::new(BackendArg::new(
            "github:test/repo".to_string(),
            Some("github:test/repo".to_string()),
        ));
        let request = ToolRequest::new(ba, "1.2.3", crate::toolset::ToolSource::Unknown).unwrap();
        let tv = ToolVersion::new(request, "1.2.3".to_string());
        let (identity, issuer) = backend.options(&opts).slsa_signer_for(&tv).unwrap();
        assert_eq!(
            identity,
            "https://github.com/example/release.yml@refs/tags/v1.2.3"
        );
        assert_eq!(issuer, "https://token.actions.githubusercontent.com");
    }

    #[test]
    fn test_github_attestations_disabled_error_is_actionable() {
        let backend = Arc::new(BackendArg::new(
            "github:test/repo".to_string(),
            Some("github:test/repo".to_string()),
        ));
        let request =
            ToolRequest::new(backend, "1.0.0", crate::toolset::ToolSource::Unknown).unwrap();
        let tv = ToolVersion::new(request, "1.0.0".to_string());

        let msg = github_attestations_disabled_for_tool_error(&tv).to_string();

        assert!(msg.contains("github_attestations is disabled for this tool"));
        assert!(msg.contains("mise lock"));
        assert!(msg.contains("remove github_attestations = false"));
    }

    #[test]
    fn test_matching_for_provenance_suppressed_when_asset_pattern_set() {
        // `asset_pattern` selects the binary directly and ignores `matching`, so
        // provenance must NOT be narrowed by `matching` on that path — otherwise a
        // self-contradictory config could attach a *different* binary's provenance
        // than `asset_pattern` picked, and an invalid `matching_regex` (never
        // validated on the asset_pattern path) could silently skip verification.
        let backend = create_test_backend();
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "matching".to_string(),
            toml::Value::String("oxlint".to_string()),
        );
        opts.opts.insert(
            "matching_regex".to_string(),
            toml::Value::String("^oxlint-".to_string()),
        );
        // asset_pattern set for linux only, not for macos.
        let mut platforms = toml::Table::new();
        let mut linux = toml::Table::new();
        linux.insert(
            "asset_pattern".to_string(),
            toml::Value::String("oxlint-*-linux.tar.gz".to_string()),
        );
        platforms.insert("linux-x64".to_string(), toml::Value::Table(linux));
        opts.opts
            .insert("platforms".to_string(), toml::Value::Table(platforms));

        let linux = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        let macos = PlatformTarget::new(crate::platform::Platform::parse("macos-arm64").unwrap());

        // asset_pattern set for this target -> matching suppressed for provenance.
        assert_eq!(
            backend
                .options(&opts)
                .matching_for_provenance(&linux, false),
            (None, None)
        );
        // No asset_pattern for this target -> matching flows through to provenance.
        assert_eq!(
            backend
                .options(&opts)
                .matching_for_provenance(&macos, false),
            (Some("oxlint".into()), Some("^oxlint-".into()))
        );
    }

    #[test]
    fn test_matching_plumbing_parity_across_git_backends() {
        // The github/gitlab/forgejo backends share one option struct
        // (`GitBackendOptions`) and one `AssetMatcher`, but each has its OWN
        // `resolve_*_asset_url_for_target` function that threads
        // `matching`/`matching_regex` separately (copy-paste identical today, with
        // only backend-specific asset/digest plumbing differing). This test guards
        // the shared seams those three paths depend on from drifting per backend
        // type: the option accessors, lockfile serialization, and install-time-key
        // inheritance must behave identically for all three. The resolve functions
        // themselves are covered end-to-end for github by
        // e2e/backend/test_github_matching, and the matcher all three feed is
        // covered by the asset_matcher unit tests.
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "matching".to_string(),
            toml::Value::String("oxlint".to_string()),
        );
        opts.opts.insert(
            "matching_regex".to_string(),
            toml::Value::String("^oxlint-".to_string()),
        );
        let target = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());

        // Guard that the helpers really build distinct backend types, so the loop
        // below genuinely exercises gitlab/forgejo and isn't three githubs.
        assert!(create_test_gitlab_backend().is_gitlab());
        assert!(create_test_forgejo_backend().is_forgejo());

        for backend in [
            create_test_backend(),
            create_test_gitlab_backend(),
            create_test_forgejo_backend(),
        ] {
            let backend_type = backend.ba.backend_type();
            let resolved = backend.options(&opts);

            // Accessors the three resolve_*_asset_url_for_target functions read.
            assert_eq!(
                resolved.matching().as_deref(),
                Some("oxlint"),
                "matching() must be readable for {backend_type:?}"
            );
            assert_eq!(
                resolved.matching_regex().as_deref(),
                Some("^oxlint-"),
                "matching_regex() must be readable for {backend_type:?}"
            );

            // Both keys must round-trip to the lockfile for every git backend so a
            // relock on another platform reproduces the same asset selection.
            let lf = resolved.lockfile_options(&target);
            assert_eq!(
                lf.get("matching").map(String::as_str),
                Some("oxlint"),
                "matching must round-trip to lockfile for {backend_type:?}"
            );
            assert_eq!(
                lf.get("matching_regex").map(String::as_str),
                Some("^oxlint-"),
                "matching_regex must round-trip to lockfile for {backend_type:?}"
            );

            // Cache-keying: a stale cached filter must never silently override
            // mise.toml, so both keys must be install-time keys for every type
            // (gitlab/forgejo inherit github's list via the routing in mod.rs).
            let itk = crate::backend::option_spec::install_time_option_keys_for_type(&backend_type);
            assert!(
                itk.iter().any(|i| i == "matching") && itk.iter().any(|i| i == "matching_regex"),
                "matching/matching_regex must be install-time keys for {backend_type:?}"
            );
            // ...including the per-platform `platforms.<target>.matching` form the
            // stale-cache check uses.
            assert!(
                crate::backend::is_install_time_option_key_for_type(&backend_type, "matching")
                    && crate::backend::is_install_time_option_key_for_type(
                        &backend_type,
                        "platforms.linux-x64.matching"
                    ),
                "is_install_time_option_key_for_type must report matching for {backend_type:?}"
            );
        }
    }

    #[test]
    fn test_find_asset_case_insensitive() {
        let backend = create_test_backend();

        // Mock asset structs for testing
        struct TestAsset {
            name: String,
        }

        let assets = vec![
            TestAsset {
                name: "tool-1.0.0-linux-x86_64.tar.gz".to_string(),
            },
            TestAsset {
                name: "tool-1.0.0-Darwin-x86_64.tar.gz".to_string(),
            },
            TestAsset {
                name: "tool-1.0.0-Windows-x86_64.zip".to_string(),
            },
        ];

        // Test exact match (should find immediately)
        let result =
            backend.find_asset_case_insensitive(&assets, "tool-1.0.0-linux-x86_64.tar.gz", |a| {
                &a.name
            });
        assert!(result.is_some());
        assert_eq!(result.unwrap().name, "tool-1.0.0-linux-x86_64.tar.gz");

        // Test case-insensitive match for Darwin (capital D)
        let result = backend.find_asset_case_insensitive(
            &assets,
            "tool-1.0.0-darwin-x86_64.tar.gz", // lowercase 'd'
            |a| &a.name,
        );
        assert!(result.is_some());
        assert_eq!(result.unwrap().name, "tool-1.0.0-Darwin-x86_64.tar.gz");

        // Test case-insensitive match for Windows (capital W)
        let result = backend.find_asset_case_insensitive(
            &assets,
            "tool-1.0.0-windows-x86_64.zip", // lowercase 'w'
            |a| &a.name,
        );
        assert!(result.is_some());
        assert_eq!(result.unwrap().name, "tool-1.0.0-Windows-x86_64.zip");

        // Test no match
        let result =
            backend.find_asset_case_insensitive(&assets, "nonexistent-asset.tar.gz", |a| &a.name);
        assert!(result.is_none());
    }

    #[test]
    fn test_is_slsa_format_issue_no_attestations() {
        let err = crate::github::sigstore::AttestationError::NoAttestations;
        assert!(is_slsa_format_issue(&err));
    }

    #[test]
    fn test_is_slsa_format_issue_invalid_format() {
        // This is the exact error from BuildKit raw provenance files parsed line-by-line
        let err = crate::github::sigstore::AttestationError::Verification(
            "File does not contain valid attestations or SLSA provenance".to_string(),
        );
        assert!(is_slsa_format_issue(&err));
    }

    #[test]
    fn test_is_slsa_format_issue_no_certificate() {
        let err = crate::github::sigstore::AttestationError::Verification(
            "No certificate found in attestation bundle".to_string(),
        );
        assert!(is_slsa_format_issue(&err));
    }

    #[test]
    fn test_is_slsa_format_issue_no_dsse_envelope() {
        let err = crate::github::sigstore::AttestationError::Verification(
            "Bundle has neither DSSE envelope nor message signature".to_string(),
        );
        assert!(is_slsa_format_issue(&err));
    }

    #[test]
    fn test_is_slsa_format_issue_real_verification_failure() {
        // Digest mismatch = real verification failure, NOT a format issue
        let err = crate::github::sigstore::AttestationError::Verification(
            "Artifact digest mismatch: expected abc123".to_string(),
        );
        assert!(!is_slsa_format_issue(&err));
    }

    #[test]
    fn test_is_slsa_format_issue_signature_failure() {
        // Signature verification failure = real failure, NOT a format issue
        let err = crate::github::sigstore::AttestationError::Verification(
            "P-256 signature verification failed: invalid signature".to_string(),
        );
        assert!(!is_slsa_format_issue(&err));
    }

    #[test]
    fn test_is_slsa_format_issue_api_error() {
        let err = crate::github::sigstore::AttestationError::Api("connection refused".to_string());
        assert!(!is_slsa_format_issue(&err));
    }

    #[test]
    fn test_is_slsa_format_issue_sigstore_missing_field() {
        // mise-sigstore maps sigstore-verify's "missing field …" JSON parse
        // failures into the Sigstore variant. Treat those as format issues.
        let err = crate::github::sigstore::AttestationError::Sigstore(
            "JSON error: missing field `verificationMaterial` at line 1 column 8480".to_string(),
        );
        assert!(is_slsa_format_issue(&err));
    }

    #[test]
    fn test_is_slsa_format_issue_unsupported_format() {
        let err = crate::github::sigstore::AttestationError::UnsupportedFormat(
            "Not an SLSA provenance predicate: https://in-toto.io/Statement/v1".to_string(),
        );
        assert!(is_slsa_format_issue(&err));
    }

    #[test]
    fn test_attestations_supported_default_api() {
        assert!(attestations_supported("https://api.github.com"));
        // Trailing slashes are common when users hand-write api_url
        assert!(attestations_supported("https://api.github.com/"));
    }

    #[test]
    fn test_attestations_supported_custom_api_url() {
        assert!(!attestations_supported("https://ghe.example.com/api/v3"));
        assert!(!attestations_supported("https://gitlab.com/api/v4"));
        assert!(!attestations_supported("https://codeberg.org/api/v1"));
    }

    /// Seeds a GitLab token for 127.0.0.1 for the lifetime of the guard.
    struct GitlabTokenGuard;

    impl GitlabTokenGuard {
        fn set(token: &str) -> Self {
            let tokens = std::collections::HashMap::from([("127.0.0.1".to_string(), token.into())]);
            *gitlab::test_support::TOKENS_FILE_OVERRIDE.write().unwrap() = Some(tokens);
            Self
        }
    }

    impl Drop for GitlabTokenGuard {
        fn drop(&mut self) {
            *gitlab::test_support::TOKENS_FILE_OVERRIDE.write().unwrap() = None;
        }
    }

    /// A private GitLab project answers its browser URL with a login page, so
    /// the checksum file must come from the API URL with the token. Otherwise
    /// `mise lock` gets a 401 and downloads every archive just to hash it.
    #[tokio::test]
    async fn test_checksum_file_is_fetched_from_the_api_url_with_the_token() {
        let _token = GitlabTokenGuard::set("glpat_checksum_test");
        let mut server = mockito::Server::new_async().await;
        let browser = server
            .mock("GET", "/browser/SHA256SUMS")
            .with_status(401)
            .expect(0)
            .create_async()
            .await;
        let api = server
            .mock("GET", "/api/v4/files/SHA256SUMS")
            .match_header("authorization", "Bearer glpat_checksum_test")
            .with_body(format!("{} tool-linux.tar.gz\n", "a".repeat(64)))
            .expect(1)
            .create_async()
            .await;
        let assets = vec![
            Asset::new(
                "tool-linux.tar.gz",
                format!("{}/browser/tool", server.url()),
            )
            .with_api_url(format!("{}/api/v4/files/tool", server.url())),
            Asset::new("SHA256SUMS", format!("{}/browser/SHA256SUMS", server.url()))
                .with_api_url(format!("{}/api/v4/files/SHA256SUMS", server.url())),
        ];
        let source = ForgeChecksumSource {
            backend: &create_test_gitlab_backend(),
            api_url: format!("{}/api/v4", server.url()),
        };
        let result = ChecksumFetcher::new(&assets)
            .fetch_checksum_for("tool-linux.tar.gz", &source)
            .await
            .unwrap()
            .expect("checksum is found");
        assert_eq!(
            result.to_string_formatted(),
            format!("sha256:{}", "a".repeat(64))
        );
        api.assert_async().await;
        browser.assert_async().await;
    }

    /// A GitLab release link can point anywhere, such as at the contents API of
    /// a GitHub Enterprise Server, where the GitHub token reads by host alone.
    /// The checksum file ends up in `mise.lock`, so it is fetched with the
    /// release forge's own headers only.
    #[test]
    fn test_checksum_file_a_release_links_elsewhere_gets_no_github_token() {
        use crate::config::settings::SettingsPartial;
        use confique::Layer;

        struct GithubTokenGuard;
        impl Drop for GithubTokenGuard {
            fn drop(&mut self) {
                *crate::github::test_support::TOKENS_FILE_OVERRIDE
                    .write()
                    .unwrap() = None;
            }
        }

        let _settings = crate::test::SettingsGuard::lock();
        let mut partial = SettingsPartial::empty();
        partial.github.enterprise_hosts = Some(vec!["127.0.0.1".to_string()]);
        Settings::reset(Some(partial));
        let tokens = std::collections::HashMap::from([(
            "127.0.0.1".to_string(),
            "ghp_operator".to_string(),
        )]);
        *crate::github::test_support::TOKENS_FILE_OVERRIDE
            .write()
            .unwrap() = Some(tokens);
        let _token = GithubTokenGuard;

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut server = mockito::Server::new_async().await;
                let path = "/api/v3/repos/owner/private/contents/SHA256SUMS";
                let linked = server
                    .mock("GET", path)
                    .match_header("authorization", mockito::Matcher::Missing)
                    .with_body(format!("{} tool-linux.tar.gz\n", "c".repeat(64)))
                    .expect(1)
                    .create_async()
                    .await;
                let assets = vec![
                    Asset::new("tool-linux.tar.gz", "https://gitlab.example/tool"),
                    Asset::new("SHA256SUMS", format!("{}{path}", server.url())),
                ];
                let source = ForgeChecksumSource {
                    backend: &create_test_gitlab_backend(),
                    api_url: "https://gitlab.example/api/v4".to_string(),
                };
                // A project tool's scope, so a developer's netrc entry for
                // 127.0.0.1 cannot add an Authorization header of its own.
                let fetch = ChecksumFetcher::new(&assets);
                let result = mise_util::untrusted_hosts::with_tool_scope(
                    false,
                    fetch.fetch_checksum_for("tool-linux.tar.gz", &source),
                )
                .await
                .unwrap()
                .expect("checksum is found");
                assert_eq!(
                    result.to_string_formatted(),
                    format!("sha256:{}", "c".repeat(64))
                );
                linked.assert_async().await;
            });
    }

    /// An asset with no API URL, such as one on a public project's release
    /// page, is fetched from its browser URL as before.
    #[tokio::test]
    async fn test_checksum_file_without_an_api_url_uses_the_browser_url() {
        let mut server = mockito::Server::new_async().await;
        let browser = server
            .mock("GET", "/browser/SHA256SUMS")
            .with_body(format!("{} tool-linux.tar.gz\n", "b".repeat(64)))
            .expect(1)
            .create_async()
            .await;
        let assets = vec![
            Asset::new(
                "tool-linux.tar.gz",
                format!("{}/browser/tool", server.url()),
            ),
            Asset::new("SHA256SUMS", format!("{}/browser/SHA256SUMS", server.url())),
        ];
        let source = ForgeChecksumSource {
            backend: &create_test_gitlab_backend(),
            api_url: format!("{}/api/v4", server.url()),
        };
        let result = ChecksumFetcher::new(&assets)
            .fetch_checksum_for("tool-linux.tar.gz", &source)
            .await
            .unwrap()
            .expect("checksum is found");
        assert_eq!(
            result.to_string_formatted(),
            format!("sha256:{}", "b".repeat(64))
        );
        browser.assert_async().await;
    }
}

/// `mise lock` takes a tree digest from mise-versions' lists of an artifact's
/// entries by installing stand-ins with placeholder contents
/// (`listed_install_tree` in `src/lockfile/generate.rs`). Each case installs a
/// real artifact and its stand-in with the same code, and the two digests must
/// agree. For a Windows target, both must also agree with the digest of the
/// files an install on Windows leaves, which copies what is linked here.
#[cfg(all(test, unix))]
mod listed_tree_tests {
    use super::*;
    use crate::backend::static_helpers::test_tool_version;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    enum Item<'a> {
        File(&'a str, &'a [u8], u32),
        Dir(&'a str),
        Link(&'a str, &'a str),
    }
    use Item::{Dir, File, Link};

    const APPLEDOUBLE: &[u8] = b"\x00\x05\x16\x07appledouble";

    fn tar(items: &[Item]) -> Vec<u8> {
        let mut builder = jdx_tar::Builder::new(Vec::new());
        for item in items {
            match item {
                File(path, data, mode) => {
                    let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::File);
                    header.set_mode(*mode);
                    header.set_size(data.len() as u64);
                    builder.append_data(&mut header, path, *data).unwrap();
                }
                Dir(path) => {
                    let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::Directory);
                    header.set_mode(0o755);
                    header.set_size(0);
                    builder
                        .append_data(&mut header, format!("{path}/"), std::io::empty())
                        .unwrap();
                }
                Link(path, target) => {
                    let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::Symlink);
                    header.set_mode(0o777);
                    header.set_size(0);
                    builder.append_link(&mut header, path, target).unwrap();
                }
            }
        }
        builder.into_inner().unwrap()
    }

    fn gz(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn zip(items: &[Item]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for item in items {
            match item {
                File(path, data, mode) => {
                    let options = zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated)
                        .unix_permissions(*mode);
                    writer.start_file(*path, options).unwrap();
                    writer.write_all(data).unwrap();
                }
                Dir(path) => writer
                    .add_directory(*path, zip::write::SimpleFileOptions::default())
                    .unwrap(),
                Link(path, target) => writer
                    .add_symlink(*path, *target, zip::write::SimpleFileOptions::default())
                    .unwrap(),
            }
        }
        writer.finish().unwrap().into_inner()
    }

    /// The digest of `artifacts` (file name, bytes) installed for `target`
    /// with `options`, from the files and from their stand-ins.
    fn digests(
        target: &str,
        options: &[(&str, &str)],
        artifacts: &[(&str, Vec<u8>)],
    ) -> (String, String) {
        let backend = UnifiedGitBackend::from_arg(BackendArg::from("github:test/repo"));
        let tv = test_tool_version(&backend, "1.0.0", options);
        let target = PlatformTarget::new(crate::platform::Platform::parse(target).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let write = |root: &str, index: usize, name: &str, bytes: &[u8]| -> PathBuf {
            let path = dir.path().join(root).join(index.to_string()).join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let real: Vec<PathBuf> = artifacts
            .iter()
            .enumerate()
            .map(|(index, (name, bytes))| write("real", index, name, bytes))
            .collect();
        let formats = backend.artifact_formats(&tv, &target, &real);
        let mut lists = vec![];
        let mut stand_ins = vec![];
        for (index, ((name, bytes), format)) in artifacts.iter().zip(formats).enumerate() {
            let format = mise_archive_list::Format::from_name(&format.to_string()).unwrap();
            let list = mise_archive_list::list(format, bytes).unwrap();
            let stand_in = mise_archive_list::stand_in(index, &list).unwrap();
            stand_ins.push(write("stand-in", index, name, &stand_in));
            lists.push(list);
        }
        let real_dest = dir.path().join("real-install");
        backend
            .unpack_artifacts(&tv, &target, &real, &real_dest)
            .unwrap();
        let listed_dest = dir.path().join("listed-install");
        backend
            .unpack_artifacts(&tv, &target, &stand_ins, &listed_dest)
            .unwrap();
        let rule = crate::install_tree::Rule::for_target(&target);
        (
            crate::install_tree::digest(&real_dest, rule).unwrap(),
            crate::install_tree::digest_listed(&listed_dest, &lists, rule).unwrap(),
        )
    }

    fn assert_same(target: &str, options: &[(&str, &str)], artifacts: &[(&str, Vec<u8>)]) {
        let (real, listed) = digests(target, options, artifacts);
        assert_eq!(real, listed, "{target} {options:?}");
    }

    fn release() -> Vec<Item<'static>> {
        vec![
            Dir("tool-1.0.0"),
            Dir("tool-1.0.0/bin"),
            File("tool-1.0.0/bin/tool", b"#!/bin/sh\necho tool\n", 0o755),
            // The digest records each execute bit, so the stand-ins must
            // keep the owner's, the group's and everyone else's apart.
            File("tool-1.0.0/bin/owner-only", b"#!/bin/sh\n", 0o700),
            File("tool-1.0.0/bin/group-too", b"#!/bin/sh\n", 0o750),
            File("tool-1.0.0/bin/not-the-owner", b"#!/bin/sh\n", 0o645),
            File("tool-1.0.0/README.md", b"read me", 0o644),
            Link("tool-1.0.0/bin/tl", "tool"),
        ]
    }

    #[test]
    fn a_tarball_with_one_top_directory() {
        let bytes = gz(&tar(&release()));
        assert_same(
            "linux-x64",
            &[],
            &[("tool-1.0.0-linux-x64.tar.gz", bytes.clone())],
        );
        assert_same(
            "macos-arm64",
            &[],
            &[("tool-1.0.0-darwin-arm64.tar.gz", bytes)],
        );
    }

    #[test]
    fn a_zip_holding_a_lone_binary() {
        let bytes = zip(&[File("tool-linux-amd64", b"\x7fELF binary", 0o755)]);
        assert_same("linux-x64", &[], &[("tool-linux-amd64.zip", bytes)]);
    }

    #[test]
    fn a_zip_with_one_top_directory() {
        assert_same("windows-x64", &[], &[("tool.zip", zip(&release()))]);
    }

    #[test]
    fn a_bare_binary() {
        assert_same(
            "linux-x64",
            &[],
            &[("tool-linux-amd64", b"\x7fELF".to_vec())],
        );
        assert_same(
            "linux-x64",
            &[("bin", "tool")],
            &[("tool-linux-amd64", b"\x7fELF".to_vec())],
        );
    }

    #[test]
    fn a_compressed_binary() {
        assert_same("linux-x64", &[], &[("tool-linux-amd64.gz", gz(b"\x7fELF"))]);
    }

    #[test]
    fn layout_options() {
        let bytes = gz(&tar(&release()));
        let artifact = [("tool.tar.gz", bytes)];
        assert_same("linux-x64", &[("strip_components", "0")], &artifact);
        assert_same("linux-x64", &[("bin_path", "bin")], &artifact);
        assert_same("linux-x64", &[("filter_bins", "tool")], &artifact);
        assert_same(
            "linux-x64",
            &[("format", "tar.gz")],
            &[("tool", artifact[0].1.clone())],
        );
    }

    #[test]
    fn appledouble_sidecars_are_left_out_on_every_target() {
        let mut items = release();
        items.push(File("tool-1.0.0/bin/._tool", APPLEDOUBLE, 0o644));
        // Not a sidecar: no AppleDouble magic.
        items.push(File("tool-1.0.0/._README.md", b"plain", 0o644));
        let artifact = [("tool.tar.gz", gz(&tar(&items)))];
        let (linux, _) = digests("linux-x64", &[], &artifact);
        let (macos, _) = digests("macos-arm64", &[], &artifact);
        assert_eq!(linux, macos, "the digest leaves the sidecar out");
        let mut without = release();
        without.push(File("tool-1.0.0/._README.md", b"plain", 0o644));
        let (plain, _) = digests("linux-x64", &[], &[("tool.tar.gz", gz(&tar(&without)))]);
        assert_eq!(linux, plain, "only the sidecar with the magic is left out");
        assert_same("linux-x64", &[], &artifact);
        assert_same("macos-arm64", &[], &artifact);
    }

    #[test]
    fn additional_archives() {
        let extra = gz(&tar(&[
            Dir("share"),
            File("share/completions.bash", b"complete -F _tool tool", 0o644),
        ]));
        assert_same(
            "linux-x64",
            &[],
            &[
                ("tool.tar.gz", gz(&tar(&release()))),
                ("completions.tar.gz", extra),
            ],
        );
    }

    /// A zip made on Windows, which stores no modes.
    fn dos_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (path, data) in files {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .system(zip::System::Dos);
            writer.start_file(*path, options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    /// The digest of `files` as an install on Windows has them: plain files,
    /// with no modes and no links.
    fn as_on_windows(files: &[(&str, &[u8])]) -> String {
        let dir = tempfile::tempdir().unwrap();
        for (path, contents) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        crate::install_tree::digest(dir.path(), crate::install_tree::Rule::Windows).unwrap()
    }

    /// `mise lock` here lays a Windows artifact out as an install on Windows
    /// does: the `.mise-bins` entry `filter_bins` makes is a link here and a
    /// copy there, with a record of the file it came from either way.
    #[test]
    fn a_windows_zip_hashes_as_the_files_windows_has() {
        let artifact = [(
            "tool-windows-x64.zip",
            dos_zip(&[
                ("tool-1.0.0/bin/tool.exe", b"MZ tool"),
                ("tool-1.0.0/bin/helper.dll", b"MZ dll"),
                ("tool-1.0.0/README.md", b"read me"),
            ]),
        )];
        let (real, listed) = digests("windows-x64", &[("filter_bins", "tool.exe")], &artifact);
        assert!(real.starts_with("windows-v1-sha256:"), "{real}");
        assert_eq!(real, listed);
        assert_eq!(
            real,
            as_on_windows(&[
                ("bin/tool.exe", b"MZ tool"),
                ("bin/helper.dll", b"MZ dll"),
                ("README.md", b"read me"),
                (".mise-bins/tool.exe", b"MZ tool"),
                (".mise-bins/.tool.exe.source", b"bin/tool.exe"),
            ])
        );
    }

    /// A tarball with modes and a link, for Windows: neither counts, only the
    /// contents a copy of the link would have.
    #[test]
    fn a_tarball_for_windows_drops_modes_and_follows_links() {
        let artifact = [("tool-windows-x64.tar.gz", gz(&tar(&release())))];
        let (real, listed) = digests("windows-x64", &[], &artifact);
        assert_eq!(real, listed);
        let tool = &b"#!/bin/sh\necho tool\n"[..];
        assert_eq!(
            real,
            as_on_windows(&[
                ("bin/tool", tool),
                ("bin/owner-only", b"#!/bin/sh\n"),
                ("bin/group-too", b"#!/bin/sh\n"),
                ("bin/not-the-owner", b"#!/bin/sh\n"),
                ("README.md", b"read me"),
                ("bin/tl", tool),
            ])
        );
    }

    /// `bin` keeps a Windows download's `.exe` for a Windows target, on any
    /// host, as an install on Windows does.
    #[test]
    fn bin_keeps_the_exe_for_a_windows_target() {
        let artifact = [("tool-windows-amd64.exe", b"MZ".to_vec())];
        let (real, listed) = digests("windows-x64", &[("bin", "tool")], &artifact);
        assert_eq!(real, listed);
        assert_eq!(real, as_on_windows(&[("tool.exe", b"MZ")]));
        let (linux, _) = digests("linux-x64", &[("bin", "tool")], &artifact);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("tool"), b"MZ").unwrap();
        std::fs::set_permissions(
            dir.path().join("tool"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(
            linux,
            crate::install_tree::digest(dir.path(), crate::install_tree::Rule::Unix).unwrap()
        );
    }

    /// For a Windows target, whether a file without an executable extension
    /// is a program depends on a shebang, which a stand-in does not have, so
    /// `mise lock` learns that the lists cannot give the digest.
    #[test]
    fn a_layout_that_reads_contents_is_noticed() {
        let backend = UnifiedGitBackend::from_arg(BackendArg::from("github:test/repo"));
        let tv = test_tool_version(&backend, "1.0.0", &[("bin", "tool")]);
        let bytes = dos_zip(&[
            ("tool-1.0.0/bin/tool", b"#!/bin/sh\necho tool\n"),
            ("tool-1.0.0/README.md", b"read me"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0/tool.zip");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        for (key, reads) in [("windows-x64", true), ("linux-x64", false)] {
            let target = PlatformTarget::new(crate::platform::Platform::parse(key).unwrap());
            backend
                .unpack_artifacts(
                    &tv,
                    &target,
                    std::slice::from_ref(&path),
                    &dir.path().join(key),
                )
                .unwrap();
            assert_eq!(
                crate::backend::static_helpers::unpack_read_contents(),
                reads,
                "{key}"
            );
        }
    }

    /// A `.mise-bins/.<name>.source` the artifact brings is one of its files,
    /// counted as the list says, unlike the record a Windows install writes.
    #[test]
    fn a_source_record_from_the_artifact_counts_as_listed() {
        let artifact = [(
            "tool.zip",
            dos_zip(&[
                ("tool-1.0.0/bin/tool.exe", b"MZ tool"),
                (
                    "tool-1.0.0/.mise-bins/.tool.exe.source",
                    b"from the archive",
                ),
            ]),
        )];
        assert_same("windows-x64", &[], &artifact);
        assert_same("linux-x64", &[], &artifact);
    }

    /// A file in a zip: its path and contents.
    type ZipFile<'a> = (&'a str, &'a [u8]);

    /// Windows finds `Bin` when asked for `bin`, and `tool.exe` when asked
    /// for `TOOL.exe`; Linux does not, so a layout that depends on it is
    /// noticed, and `mise lock` records no Windows digest for it.
    #[test]
    fn a_layout_that_depends_on_case_is_noticed() {
        let backend = UnifiedGitBackend::from_arg(BackendArg::from("github:test/repo"));
        // The first ones depend on case, Unicode case too; the rest do not.
        let cases: [(&[ZipFile], &str); 4] = [
            (&[("tool-1.0.0/Bin/tool.exe", b"MZ")], "tool.exe"),
            (&[("tool-1.0.0/bin/tool.exe", b"MZ")], "TOOL.exe"),
            (&[("tool-1.0.0/bin/Ä.exe", b"MZ")], "ä.exe"),
            (&[("tool-1.0.0/bin/tool.exe", b"MZ")], "tool.exe"),
        ];
        for (index, (files, bins)) in cases.into_iter().enumerate() {
            let tv = test_tool_version(&backend, "1.0.0", &[("filter_bins", bins)]);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("0/tool.zip");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, dos_zip(files)).unwrap();
            for key in ["windows-x64", "linux-x64"] {
                let target = PlatformTarget::new(crate::platform::Platform::parse(key).unwrap());
                backend
                    .unpack_artifacts(
                        &tv,
                        &target,
                        std::slice::from_ref(&path),
                        &dir.path().join(key),
                    )
                    .unwrap();
                // A filesystem that ignores case finds the file itself, as
                // Windows does: nothing is missing, so nothing is noticed.
                let expected = key == "windows-x64"
                    && index < 3
                    && crate::backend::static_helpers::case_sensitive(dir.path());
                assert_eq!(
                    crate::backend::static_helpers::unpack_depends_on_case(),
                    expected,
                    "{key} {files:?} {bins}"
                );
            }
        }
    }

    #[test]
    fn a_placeholder_must_come_from_the_lists() {
        let bytes = gz(&tar(&release()));
        let backend = UnifiedGitBackend::from_arg(BackendArg::from("github:test/repo"));
        let tv = test_tool_version(&backend, "1.0.0", &[]);
        let target = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        let dir = tempfile::tempdir().unwrap();
        let list = mise_archive_list::list(mise_archive_list::Format::TarGz, &bytes).unwrap();
        let path = dir.path().join("0/tool.tar.gz");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Numbered as a second artifact, which no list describes.
        std::fs::write(&path, mise_archive_list::stand_in(1, &list).unwrap()).unwrap();
        let dest = dir.path().join("install");
        backend
            .unpack_artifacts(&tv, &target, &[path], &dest)
            .unwrap();
        let rule = crate::install_tree::Rule::Unix;
        assert!(crate::install_tree::digest_listed(&dest, &[list], rule).is_err());
    }
}
