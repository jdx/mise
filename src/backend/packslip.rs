//! The packslip backend: a release described by its vendor's signed
//! manifest, a [packslip](https://packslip.dev).
//!
//! `packslip:github.com/owner/repo` (or `packslip:owner/repo`) reads the
//! repository's releases, keeps the ones carrying a packslip, and verifies
//! the bundle against a workflow of that repository before trusting a byte
//! of it. `packslip:tool.example.com` reads the project's signed release
//! list at its well-known URL and needs a `pubkey` (or `identity` and
//! `issuer`) tool option to pin. Either way the packslip says which
//! artifact fits this host, what its digest and size are, and which
//! executables it holds, so nothing is guessed from file names.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail, err};
use packslip::forge::{Check, ForgePin};
use packslip::model::{
    Artifact, Host, ReleaseListStatement, ReleaseRef, Selection, Statement, is_bare_format,
    repository, repository_subpath, tag_version,
};
use packslip::sigstore::{GITHUB_ISSUER, Policy, Trust};
use serde::{Deserialize, Serialize};

use crate::args::BackendArg;
use crate::backend::options::{BackendOptions, VersionOrder};
use crate::backend::platform_target::PlatformTarget;
use crate::backend::static_helpers::{ArchiveLayout, for_target, install_artifact};
use crate::backend::{
    Backend, BackendType, MISE_BINS_DIR, SecurityFeature, VersionInfo,
    runtime_path_for_install_path,
};
use crate::cache::CacheManagerBuilder;
use crate::config::{Config, Settings, SettingsExt};
use crate::file;
use crate::github;
use crate::http::HTTP_FETCH;
use crate::install_context::InstallContext;
use crate::lockfile::PlatformInfo;
use crate::packslip_forge::{self, ForgeExpect};
use crate::packslip_pins::{self, Observed};
use crate::platform::Platform;
use crate::toolset::{ToolRequest, ToolVersion, ToolVersionOptions, scalar_value_to_string};

/// The backend installs only from a signed manifest, which is a property of
/// the format rather than a rough edge, so nothing is held back by a setting.
pub(crate) const EXPERIMENTAL: bool = false;

/// The verified statement, kept beside the install so the rest of mise can
/// read what the release declared without verifying it again.
pub(crate) const STATEMENT_FILE: &str = ".mise-packslip.json";
pub(crate) const SELECTED_ARTIFACT_FILE: &str = ".mise-packslip-artifact";
/// A nonce an install writes, so that what is generated from one install
/// (completions) is not read for the install that replaces it. Not part of
/// an install's tree digest.
pub(crate) const INSTANCE_FILE: &str = ".mise-packslip-instance";

/// Archive formats mise can unpack, best first. Installers (`deb`, `dmg`,
/// `msi`, ...) are not among them: mise installs into its own directory.
const FORMAT_PREFERENCE: [&str; 13] = [
    "tar.xz", "tar.zst", "tar.gz", "tgz", "tar.bz2", "tar", "zip", "7z", "xz", "zst", "gz", "bz2",
    "raw",
];

#[derive(Debug)]
pub(crate) struct PackslipBackend {
    ba: Arc<BackendArg>,
}

struct PackslipOptions<'a> {
    raw: &'a ToolVersionOptions,
}

impl<'a> PackslipOptions<'a> {
    fn new(raw: &'a ToolVersionOptions) -> Self {
        Self { raw }
    }

    /// Which build to take when the release has several for this platform.
    fn variant(&self) -> Option<String> {
        self.raw.get_string("variant")
    }

    /// The per-tool `libc` option, normalized to `gnu` or `musl`.
    fn libc(&self) -> Result<Option<&'static str>> {
        BackendOptions::new(self.raw).libc("packslip")
    }

    /// This host for this tool: the platform with the tool's `libc` option applied.
    fn host(&self, platform: &Platform) -> Result<HostPlatform> {
        Ok(HostPlatform::for_tool(platform, self.libc()?))
    }

    /// A minisign-format public key line, or the path of a `.pub` file.
    fn pubkey(&self) -> Option<String> {
        self.raw.get_string("pubkey")
    }

    fn identity(&self) -> Option<String> {
        self.raw.get_string("identity")
    }

    fn identity_prefix(&self) -> Option<String> {
        self.raw.get_string("identity_prefix")
    }

    fn issuer(&self) -> Option<String> {
        self.raw.get_string("issuer")
    }

    /// The file names of the repository workflows that may sign releases:
    /// one name, or a list of them when the signing workflow changed.
    fn workflows(&self, project: &str) -> Result<Option<Vec<String>>> {
        let Some(value) = self.raw.opts.get("workflow") else {
            return Ok(None);
        };
        let names: Option<Vec<String>> = match value {
            toml::Value::Array(items) => items
                .iter()
                .map(|item| item.as_str().map(str::to_string))
                .collect(),
            other => scalar_value_to_string(other).map(|name| vec![name]),
        };
        match names {
            Some(names) if !names.is_empty() => Ok(Some(names)),
            _ => bail!(
                "packslip:{project}: `workflow` must be a workflow file name or a list of them"
            ),
        }
    }

    /// The deployment environment the job that signs releases must have run
    /// in. A key-signed bundle has no certificate to name one.
    fn environment(&self, project: &str) -> Result<Option<String>> {
        let Some(value) = self.raw.opts.get("environment") else {
            return Ok(None);
        };
        let Some(name) = value.as_str().filter(|name| !name.trim().is_empty()) else {
            bail!("packslip:{project}: `environment` must be the name of a deployment environment");
        };
        if self.pubkey().is_some() {
            bail!(
                "packslip:{project}: `environment` needs a keyless signer and can't be combined with `pubkey`"
            );
        }
        Ok(Some(name.to_string()))
    }

    /// Accept a key-signed bundle with no transparency log entry.
    fn allow_unlogged(&self) -> bool {
        matches!(self.raw.get("allow_unlogged"), Some("true"))
    }

    /// The path of the Sigstore `trusted_root.json` the vendor's bundles are
    /// checked against, for a vendor that signs with a private Sigstore
    /// instance.
    fn trusted_root(&self) -> Option<String> {
        self.raw.get_string("trusted_root")
    }

    /// The text of the file the `trusted_root` option names.
    ///
    /// The path must be absolute or start with `~/`. A relative one would be
    /// read from wherever mise runs, so a checkout could put its own root in
    /// place of the one global config means, even in safe mode.
    fn trusted_root_text(&self) -> Result<Option<String>> {
        let Some(path) = self.trusted_root() else {
            return Ok(None);
        };
        let expanded = file::replace_path(&path);
        if !expanded.is_absolute() {
            bail!(
                "the trusted_root option must be an absolute path or start with ~/, got {path:?}"
            );
        }
        file::read_to_string(&expanded)
            .map(Some)
            .wrap_err_with(|| format!("reading the trusted_root option's file {path}"))
    }

    /// How the vendor's bundles are checked beyond the signer pin.
    ///
    /// A trust root decides which certificates and log entries are genuine,
    /// so one a project names could vouch for a forged certificate of the
    /// very signer this machine pinned. Safe mode therefore takes the option
    /// only from a `[tools]` entry of global or system config, as it does
    /// `trust = "vendor"`, and refuses a tool whose request sets another.
    async fn checks(&self, project: &str) -> Result<BundleChecks> {
        if let Some(path) = self.trusted_root()
            && Settings::safe_mode()
            && !crate::packslip_stamps::global_config_sets(project, "trusted_root", |opts| {
                opts.get("trusted_root") == Some(path.as_str())
            })
            .await?
        {
            bail!(
                "packslip:{project}: safe mode (MISE_SAFE=1) takes `trusted_root` only from the tool's `[tools]` entry in global config, and that does not set it to {path:?}"
            );
        }
        Ok(BundleChecks {
            require_log: !self.allow_unlogged(),
            trusted_root: self.trusted_root_text()?,
            environment: None,
        })
    }

    /// [`Self::checks`] for the bundle of release `version`, which is also
    /// held to the deployment environment it must have been signed in: the
    /// `environment` option's, or else the mise registry's. A release list is
    /// signed by a job of its own, so it is not.
    async fn release_checks(&self, project: &str, version: &str) -> Result<BundleChecks> {
        let environment = match self.environment(project)? {
            Some(name) => Some(name),
            None => self.registry_environment(project, version),
        };
        Ok(BundleChecks {
            environment,
            ..self.checks(project).await?
        })
    }

    /// The environment the mise registry says `version` was signed in. It is
    /// one of the repository whose workflow the registry names, so a signer
    /// of the user's own retires it.
    fn registry_environment(&self, project: &str, version: &str) -> Option<String> {
        let (name, backend) =
            crate::registry::required_signing_environment(&format!("packslip:{project}"), version)?;
        let own_signer = crate::toolset::SIGNER_OPTION_KEYS.iter().any(|key| {
            self.raw.opts.get(*key).is_some_and(|value| {
                let registered = backend.options.iter().find(|(name, _)| name == key);
                registered
                    .and_then(|(_, value)| value.parse::<toml::Value>().ok())
                    .as_ref()
                    != Some(value)
            })
        });
        (!own_signer).then(|| name.to_string())
    }

    /// `vendor` takes the vendor's own manifest with no stamp from the
    /// hosts `packslip.stampers` names.
    fn trust(&self) -> Option<String> {
        self.raw.get_string("trust")
    }
}

pub(crate) fn install_time_option_keys() -> Vec<String> {
    [
        "variant",
        "libc",
        "pubkey",
        "identity",
        "identity_prefix",
        "list_identity_prefix",
        "issuer",
        "workflow",
        "environment",
        "allow_unlogged",
        "trusted_root",
        "ignore_requirements",
        "trust",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// The packslip project name behind a tool name: `github.com/owner/repo`
/// as given, `owner/repo` with github.com implied, or a vendor's host.
pub fn project_name(tool_name: &str) -> Result<String> {
    let name = tool_name.trim_matches('/');
    let first = name.split('/').next().unwrap_or_default();
    let project = if first.contains('.') {
        name.to_string()
    } else {
        format!("github.com/{name}")
    };
    let forge_without_repo =
        packslip::model::project_host(&project) == "github.com" && repository(&project).is_none();
    if !packslip::model::valid_project(&project) || forge_without_repo {
        bail!(
            "packslip:{tool_name} is not a project name; use github.com/owner/repo, owner/repo, or a host such as tool.example.com"
        );
    }
    Ok(project)
}

/// The release asset a project's packslip is published as.
fn bundle_name(project: &str) -> String {
    match repository_subpath(project) {
        Some(sub) => format!("packslip.{}.sigstore.json", sub.replace('/', "-")),
        None => "packslip.sigstore.json".to_string(),
    }
}

/// The tag in a `https://github.com/{owner}/{repo}/releases/tag/{tag}` URL.
fn release_url_tag(url: &str) -> Option<String> {
    let (_, tag) = url.rsplit_once("/releases/tag/")?;
    let tag = urlencoding::decode(tag).ok()?;
    (!tag.is_empty()).then(|| tag.into_owned())
}

/// Most bytes a signed release list may hold. Like a manifest (see
/// [`crate::packslip::MAX_MANIFEST_BYTES`]) it is read whole into memory and
/// parsed before anything has verified it; a release takes a few hundred bytes
/// of it.
const MAX_RELEASE_LIST_BYTES: usize = 4 * 1024 * 1024;

/// The text of a signed release list at `url` (a vendor's or a stamper's), or
/// `None` when there is none. A resolution reads the list for every release it
/// looks at, so one command would otherwise fetch the same file over and over,
/// and wait on a 404 each time. An answer is reused for a few seconds, which
/// covers a command and no more: a long-running process (`mise mcp`, `mise
/// watch`) reads the list again, so a withdrawal is still noticed.
///
/// Every command asks the host and reads the whole answer: nothing is kept
/// across commands, see [`request_policy_text`].
pub(crate) async fn fetch_policy_text(url: &str) -> Result<Option<String>> {
    fetch_policy_text_via(url, None).await
}

/// [`fetch_policy_text`] for the list of a github.com repository's project
/// (`sub` is its path in the repository, if any), which mise-versions answers
/// before `url` on raw.githubusercontent.com is asked.
async fn fetch_github_policy_text(
    repo: &str,
    sub: Option<&str>,
    url: &str,
) -> Result<Option<String>> {
    fetch_policy_text_via(url, Some((repo, sub))).await
}

/// What mise-versions says about a repository's list: `Some` when it knows,
/// `None` when the caller has to read the file from GitHub. The mirror
/// answers for public repositories, and a list is nearly always absent, so
/// asking raw.githubusercontent.com every time is what a shared CI runner's
/// rate limit fails on. A rule in `url_replacements` for `url` makes the
/// replacement the source, and any trouble with the mirror is the same as it
/// not knowing: GitHub still has the file, and a private repository's is
/// readable only with the user's token.
async fn mirrored_policy_text(url: &str, repo: &str, sub: Option<&str>) -> Option<Option<String>> {
    if crate::versions_host::github_api_url_is_replaced(url) {
        return None;
    }
    match crate::versions_host::github_packslip_list(repo, sub).await {
        Ok(Some(crate::versions_host::PackslipList::Present(text)))
            if text.len() > MAX_RELEASE_LIST_BYTES =>
        {
            // GitHub is asked, and the same limit refuses it there.
            debug!("mise-versions answered with an oversized release list of {repo}");
            None
        }
        Ok(Some(crate::versions_host::PackslipList::Present(text))) => Some(Some(text)),
        // Nothing signs "no list", and a list is what withdraws a release, so
        // paranoid mode has GitHub answer that, failing when it cannot.
        Ok(Some(crate::versions_host::PackslipList::Absent))
            if Settings::get().paranoid.provenance() =>
        {
            None
        }
        Ok(Some(crate::versions_host::PackslipList::Absent)) => Some(None),
        Ok(None) => None,
        Err(err) => {
            debug!("mise-versions did not answer for the release list of {repo}: {err:#}");
            None
        }
    }
}

async fn fetch_policy_text_via(
    url: &str,
    mirror: Option<(&str, Option<&str>)>,
) -> Result<Option<String>> {
    type Fetched = Arc<tokio::sync::OnceCell<(std::time::Instant, Option<String>)>>;
    const REUSE: std::time::Duration = std::time::Duration::from_secs(30);
    static FETCHED: std::sync::LazyLock<std::sync::Mutex<BTreeMap<String, Fetched>>> =
        std::sync::LazyLock::new(Default::default);
    let cell: Fetched = {
        let mut fetched = FETCHED.lock().unwrap();
        let cell = fetched.entry(url.to_string()).or_default();
        // The window opens when a fetch finishes, so a slow one is never
        // replaced while it is still running.
        if cell
            .get()
            .is_some_and(|(fetched_at, _)| fetched_at.elapsed() > REUSE)
        {
            *cell = Fetched::default();
        }
        cell.clone()
    };
    let (_, text) = cell
        .get_or_try_init(|| async {
            let mirrored = match mirror {
                Some((repo, sub)) => mirrored_policy_text(url, repo, sub).await,
                None => None,
            };
            let text = match mirrored {
                Some(text) => text,
                None => request_policy_text(url).await?,
            };
            Ok::<_, jdx_err::Report>((std::time::Instant::now(), text))
        })
        .await?;
    Ok(text.clone())
}

/// One request for the policy file at `url`, with no reuse within the
/// process. It is never conditional, and no copy is kept to make it so: a
/// `304 Not Modified` confirms a validator, and which text a validator belongs
/// to is only what one earlier answer said. An older list of the vendor's,
/// answered once under the current list's `ETag`, would be confirmed by the
/// vendor's own host from then on, and signature, expiry and sequence hold for
/// it as they did when it was current, so a withdrawal would stay unseen.
async fn request_policy_text(url: &str) -> Result<Option<String>> {
    let headers = crate::http::host_auth_headers(&url.parse()?)?;
    let resp = match HTTP_FETCH.get_async_with_headers(url, &headers).await {
        Ok(resp) => resp,
        Err(err) if answered_not_found(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        bail!("{url} answered 304 Not Modified to an unconditional request");
    }
    Ok(Some(
        crate::http::buffer_body_with_limit(resp, MAX_RELEASE_LIST_BYTES)
            .await?
            .text()
            .await?,
    ))
}

/// Whether the host answered `err` with 404, read from the response status
/// alone. A 404 is the one answer that says there is no list, so a timeout or
/// a refused connection, whose message names the URL and so holds `404` for a
/// repository called that, is never taken for one.
fn answered_not_found(err: &jdx_err::Report) -> bool {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
        .find_map(reqwest::Error::status)
        == Some(reqwest::StatusCode::NOT_FOUND)
}

/// The signed release list of a project on its own domain.
fn well_known_url(project: &str) -> String {
    match project.split_once('/') {
        Some((host, path)) => format!("https://{host}/.well-known/packslip/{path}.json"),
        None => format!("https://{project}/.well-known/packslip.json"),
    }
}

/// A listed version, when it is what a packslip requires: semver, whose
/// prerelease part says whether it is a prerelease. A tag that is not
/// semver is skipped, since no packslip can carry it.
fn version_info(
    version: Option<String>,
    created_at: Option<String>,
    release_url: Option<String>,
) -> Option<VersionInfo> {
    let version = version?;
    let parsed = match packslip::model::parse_version(&version) {
        Ok(parsed) => parsed,
        Err(_) => {
            debug!("skipping {version}: not semver, which a packslip requires");
            return None;
        }
    };
    Some(VersionInfo {
        version,
        created_at,
        release_url,
        prerelease: Some(!parsed.pre.is_empty()),
        ..Default::default()
    })
}

/// The versions to try for `latest`, newest first. `order` is the backend's
/// own, never a guess: a packslip version is semver because the
/// specification says so, and [`version_info`] has already dropped every
/// tag that is not. A recommendation changes only which candidate is tried
/// first, not that order.
fn latest_candidates(
    versions: Vec<VersionInfo>,
    preferred: Option<&str>,
    prereleases: bool,
    order: VersionOrder,
) -> Vec<String> {
    let versions = versions
        .into_iter()
        .filter(|v| prereleases || v.prerelease != Some(true))
        .map(|v| v.version)
        .collect();
    let mut versions = order.order(versions);
    versions.reverse();
    if let Some(index) = preferred.and_then(|p| versions.iter().position(|v| v == p)) {
        let preferred = versions.remove(index);
        versions.insert(0, preferred);
    }
    versions
}

/// `listing` with the versions only `catalog` has, both oldest first. Each of
/// those goes after the version it follows in `catalog`, so no order between
/// versions is guessed at; one that follows none `listing` has goes first.
/// A version both have keeps the entry of `listing`, whose release is the one
/// known to carry the packslip.
fn merge_listings(mut listing: Vec<VersionInfo>, catalog: Vec<VersionInfo>) -> Vec<VersionInfo> {
    let mut next = 0;
    for info in catalog {
        match listing.iter().position(|v| v.version == info.version) {
            Some(index) => next = index + 1,
            None => {
                listing.insert(next, info);
                next += 1;
            }
        }
    }
    listing
}

/// `versions` without the ones the listing dates at or after `before`, and the
/// names of those. A version without a date is kept, for its verified time to
/// decide.
fn split_by_listing_date(
    versions: Vec<VersionInfo>,
    before: jiff::Timestamp,
) -> (Vec<VersionInfo>, Vec<String>) {
    let (kept, held_back): (Vec<_>, Vec<_>) =
        versions.into_iter().partition(|v| v.passes_cutoff(before));
    (kept, held_back.into_iter().map(|v| v.version).collect())
}

/// Why `latest` passes over the release its vendor recommends, when that is
/// not among the candidates. `published` is the vendor's versions once the
/// ones in `withdrawn` are gone, prereleases included.
fn recommendation_skip_reason(
    preferred: &str,
    published: &[VersionInfo],
    withdrawn: &[String],
) -> &'static str {
    if withdrawn.iter().any(|v| v == preferred) {
        "its vendor withdrew it"
    } else if published.iter().any(|v| v.version == preferred) {
        "it is a prerelease"
    } else {
        "the version listing does not have it yet"
    }
}

/// Policy exclusions can fall back; integrity errors stop resolution.
async fn first_eligible<F, Fut>(candidates: Vec<String>, mut check: F) -> Result<Option<String>>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    for version in candidates {
        if check(version.clone()).await? {
            return Ok(Some(version));
        }
    }
    Ok(None)
}

/// Cut `matches` after `query` when it names one of them, so that a caller
/// taking the last match gets that exact version, whatever else matched.
fn ends_at_exact(matches: &mut Vec<String>, query: &str) -> bool {
    let bare = |v: &str| v.strip_prefix(['v', 'V']).unwrap_or(v).to_string();
    let Some(index) = matches
        .iter()
        .position(|v| v == query)
        .or_else(|| matches.iter().position(|v| bare(v) == bare(query)))
    else {
        return false;
    };
    matches.truncate(index + 1);
    true
}

/// The oldest-first `matches` for `query`, ending at the newest one `admits`
/// accepts, which is the one a resolution takes. The matches are tried newest
/// first, as `latest` tries its candidates. An exact version is left alone: it
/// names its release, and install says why that release is refused. When
/// every match is refused this is an error, since an empty answer would send
/// resolution on to install `query` as written, which fails for want of a
/// release by that name.
async fn eligible_matches<F, Fut>(
    project: &str,
    query: &str,
    mut matches: Vec<String>,
    admits: F,
) -> Result<Vec<String>>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    if matches.is_empty() || ends_at_exact(&mut matches, query) {
        return Ok(matches);
    }
    let newest_first = matches.iter().rev().cloned().collect();
    let Some(eligible) = first_eligible(newest_first, admits).await? else {
        bail!(
            "no release of packslip:{project} matching {query} can be installed; the warnings above, or MISE_DEBUG=1 output, say why each was skipped"
        );
    };
    let keep = matches
        .iter()
        .position(|v| *v == eligible)
        .map_or(0, |index| index + 1);
    matches.truncate(keep);
    Ok(matches)
}

fn github_recommendation(
    project: &str,
    release: &github::GithubRelease,
    list: Option<&ReleaseListStatement>,
) -> Option<String> {
    if release.draft {
        return None;
    }
    if let Some(entry) = list.and_then(|l| {
        l.predicate
            .releases
            .iter()
            .find(|r| r.tag.as_deref() == Some(&release.tag_name))
    }) {
        return Some(entry.version.clone());
    }
    if !release
        .assets
        .iter()
        .any(|a| a.name == bundle_name(project))
    {
        return None;
    }
    tag_version(&release.tag_name, project)
}

/// This host in the packslip's vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostPlatform {
    pub(crate) os: String,
    pub(crate) arch: String,
    pub(crate) libc: Option<String>,
    /// Set when the tool's `libc` option chose `libc`: no build for the other
    /// libc is taken in its place.
    pub(crate) strict_libc: bool,
}

impl HostPlatform {
    pub(crate) fn current() -> Self {
        Self::from_platform(&Platform::current())
    }

    /// The host for a tool whose `libc` option is `tool_libc`. A libc the platform
    /// names wins, as it does for aqua: a lockfile entry is keyed by the platform,
    /// so `libc = "glibc"` must not put a gnu build under `linux-x64-musl`, and a
    /// musl host (Alpine, or `libc = "musl"` in settings) stays musl.
    pub(crate) fn for_tool(platform: &Platform, tool_libc: Option<&str>) -> Self {
        let mut host = Self::from_platform(platform);
        if let Some(libc) = tool_libc
            && host.os == "linux"
            && platform.libc().is_none()
        {
            host.libc = Some(libc.to_string());
        }
        host.strict_libc = tool_libc.is_some() && host.libc.as_deref() == tool_libc;
        host
    }

    fn as_host(&self) -> Host<'_> {
        Host {
            os: &self.os,
            arch: &self.arch,
            libc: self.libc.as_deref(),
        }
    }

    pub(crate) fn from_platform(platform: &Platform) -> Self {
        let os = match platform.os.as_str() {
            "macos" => "darwin",
            other => other,
        };
        let arch = match platform.arch.as_str() {
            "x64" => "x86_64",
            "arm64" => "aarch64",
            "x86" => "i686",
            "arm" => "armv7",
            other => other,
        };
        let libc = (os == "linux").then(|| platform.libc().unwrap_or("gnu").to_string());
        Self {
            os: os.to_string(),
            arch: arch.to_string(),
            libc,
            strict_libc: false,
        }
    }
}

fn describe(artifact: &Artifact) -> String {
    let platform = [
        artifact.os.as_deref(),
        artifact.arch.as_deref(),
        artifact.libc.as_deref(),
        artifact.format.as_deref(),
    ]
    .into_iter()
    .flatten()
    .join("/");
    match &artifact.variant {
        Some(variant) => format!("{} ({platform}@{variant})", artifact.name),
        None => format!("{} ({platform})", artifact.name),
    }
}

/// The one artifact for this host, by the crate's rule: an artifact
/// with no `os`, `arch`, or `libc` fits any host, the most specific match
/// wins, then mise's format preference decides, and two that still tie
/// are refused. A gnu host that finds nothing takes a musl build, which
/// is static, and says so.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct NoHostArtifact {
    message: String,
    /// The release has a build for the host, under another `variant` than the
    /// one asked for: the tool's options are at fault, not the release.
    other_variant: bool,
}

pub(crate) fn select_artifact<'a>(
    artifacts: &'a [Artifact],
    host: &HostPlatform,
    variant: Option<&str>,
) -> Result<&'a Artifact> {
    let strict = host.as_host();
    let variants = artifacts
        .iter()
        .filter_map(|a| a.variant.as_deref())
        .unique()
        .join(", ");
    let hint = match variant {
        Some(v) => format!(" with variant {v:?}"),
        None if !variants.is_empty() => {
            format!("; set `variant` to one of {variants} if one of those is meant for you")
        }
        None => String::new(),
    };
    match packslip::select_artifact(artifacts, &strict, variant, &FORMAT_PREFERENCE) {
        Ok(artifact) => return Ok(artifact),
        Err(Selection::Ambiguous(a, b)) => bail!(
            "the packslip lists {a} and {b} for this host and mise will not guess between them{hint}"
        ),
        Err(Selection::NoMatch) => {}
    }
    if host.libc.as_deref() == Some("gnu") && !host.strict_libc {
        let musl = Host {
            libc: Some("musl"),
            ..strict
        };
        match packslip::select_artifact(artifacts, &musl, variant, &FORMAT_PREFERENCE) {
            Ok(artifact) => {
                debug!(
                    "no gnu build fits this host; taking the musl build {}, which is static",
                    artifact.name
                );
                return Ok(artifact);
            }
            Err(Selection::Ambiguous(a, b)) => bail!(
                "the packslip lists {a} and {b} for this host and mise will not guess between them{hint}"
            ),
            Err(Selection::NoMatch) => {}
        }
    }
    let available = artifacts.iter().map(describe).join(", ");
    let libc_note = if host.strict_libc {
        " (set by the tool's `libc` option)"
    } else {
        ""
    };
    let other_variant = artifacts
        .iter()
        .map(|a| a.variant.as_deref())
        .unique()
        .any(|other| {
            let fits = |host: &Host| {
                !matches!(
                    packslip::select_artifact(artifacts, host, other, &FORMAT_PREFERENCE),
                    Err(Selection::NoMatch)
                )
            };
            fits(&strict)
                || (host.libc.as_deref() == Some("gnu")
                    && !host.strict_libc
                    && fits(&Host {
                        libc: Some("musl"),
                        ..strict
                    }))
        });
    let message = format!(
        "no artifact for {}/{}{}{libc_note}{hint}. The release has: {available}",
        host.os,
        host.arch,
        host.libc
            .as_deref()
            .map(|l| format!("/{l}"))
            .unwrap_or_default(),
    );
    Err(NoHostArtifact {
        message,
        other_variant,
    }
    .into())
}

/// Why an install found no artifact for this host: `UnsupportedTarget` when the
/// release has no build for it, whatever the tool's options.
fn install_artifact_error(err: jdx_err::Report) -> jdx_err::Report {
    match err.downcast_ref::<NoHostArtifact>() {
        Some(none) if !none.other_variant => {
            crate::errors::Error::UnsupportedTarget(none.message.clone()).into()
        }
        _ => err,
    }
}

fn lock_artifact_error(err: jdx_err::Report, target: &PlatformTarget) -> jdx_err::Report {
    let context = format!("selecting the packslip artifact for {}", target.to_key());
    if !target.is_current() && err.is::<NoHostArtifact>() {
        crate::errors::Error::UnsupportedTarget(format!("{context}: {err}")).into()
    } else {
        err.wrap_err(context)
    }
}

async fn select_compatible_artifact<'a>(
    artifacts: &'a [Artifact],
    host: &HostPlatform,
    variant: Option<&str>,
    ignore_requirements: bool,
) -> Result<&'a Artifact> {
    let artifact = select_artifact(artifacts, host, variant)?;
    if ignore_requirements || host.strict_libc || host.libc.as_deref() != Some("gnu") {
        return Ok(artifact);
    }
    let Some(min) = artifact
        .requires
        .as_ref()
        .and_then(|requires| requires.glibc_min.as_deref())
    else {
        return Ok(artifact);
    };
    let Some(actual) = crate::packslip_requirements::glibc_version().await else {
        return Ok(artifact);
    };
    select_glibc_fallback(artifacts, host, variant, artifact, &actual, min)
}

/// Return the artifact pinned by this platform's lock entry, when the current
/// signed statement still contains that exact URL and digest.
fn select_locked_artifact<'a>(
    statement: &'a Statement,
    info: Option<&PlatformInfo>,
) -> Option<&'a Artifact> {
    let info = info?;
    statement.predicate.artifacts.iter().find(|artifact| {
        let url_matches = info
            .url
            .as_ref()
            .is_some_and(|url| artifact.url.as_ref() == Some(url));
        let checksum_matches = info.checksum.as_ref().is_some_and(|checksum| {
            statement
                .digest_of(&artifact.name)
                .is_some_and(|digest| checksum == &format!("sha256:{digest}"))
        });
        match (&info.url, &info.checksum) {
            (Some(_), Some(_)) => url_matches && checksum_matches,
            (Some(_), None) => url_matches,
            (None, Some(_)) => checksum_matches,
            (None, None) => false,
        }
    })
}

fn select_glibc_fallback<'a>(
    artifacts: &'a [Artifact],
    host: &HostPlatform,
    variant: Option<&str>,
    artifact: &'a Artifact,
    actual: &str,
    min: &str,
) -> Result<&'a Artifact> {
    if crate::packslip_requirements::meets_minimum(actual, min) != Some(false) {
        return Ok(artifact);
    }

    let musl = Host {
        libc: Some("musl"),
        ..host.as_host()
    };
    match packslip::select_artifact(artifacts, &musl, variant, &FORMAT_PREFERENCE) {
        Ok(fallback) => {
            debug!(
                "{} requires glibc>={min}, but this host has {actual}; taking the static musl build {}",
                artifact.name, fallback.name
            );
            Ok(fallback)
        }
        Err(Selection::Ambiguous(a, b)) => bail!(
            "the packslip lists {a} and {b} as musl fallbacks for {}, and mise will not guess between them",
            artifact.name
        ),
        Err(Selection::NoMatch) => Ok(artifact),
    }
}

/// The artifact installed from a stored statement, for scoping resources to it
/// later. New installs record it explicitly; old installs fall back to host
/// selection. `None` means only unscoped resources apply.
pub(crate) fn selected_artifact(
    statement: &Statement,
    install_path: &Path,
    variant: Option<&str>,
) -> Option<Artifact> {
    if let Ok(name) = std::fs::read_to_string(install_path.join(SELECTED_ARTIFACT_FILE))
        && let Some(artifact) = statement
            .predicate
            .artifacts
            .iter()
            .find(|artifact| artifact.name == name.trim())
    {
        return Some(artifact.clone());
    }
    select_artifact(
        &statement.predicate.artifacts,
        &HostPlatform::current(),
        variant,
    )
    .ok()
    .cloned()
}

/// A path from a packslip that may be joined onto a directory of mise's:
/// relative, slash-separated, every segment a plain file name. A verified
/// manifest is still the vendor's data, not mise's.
pub(crate) fn is_safe_relative(rel: &str) -> bool {
    !rel.is_empty() && rel.split('/').all(file::is_plain_file_name)
}

/// A path the packslip gives relative to the archive root, or, when mise
/// stripped a lone top-level directory on extraction, the same path without
/// its first component. `..` and absolute paths never resolve.
pub(crate) fn locate_in_install(install_path: &Path, rel: &str) -> Option<PathBuf> {
    locate_entry(install_path, rel, Path::is_file)
}

/// The same for a directory, such as a skill.
pub(crate) fn locate_dir_in_install(install_path: &Path, rel: &str) -> Option<PathBuf> {
    locate_entry(install_path, rel, Path::is_dir)
}

fn locate_entry(install_path: &Path, rel: &str, wanted: fn(&Path) -> bool) -> Option<PathBuf> {
    if !is_safe_relative(rel) {
        return None;
    }
    let exact = install_path.join(rel);
    if wanted(&exact) {
        return Some(exact);
    }
    rel.split_once('/')
        .map(|(_, rest)| install_path.join(rest))
        .filter(|p| wanted(p))
}

/// What the consumer pinned: the forge identity a name implies, or the key
/// or identity given in the tool options.
#[derive(Debug, Clone)]
pub(crate) enum Pin {
    /// A GitHub or GitLab project with no signer given: its releases are
    /// verified by the forge's repository ID (see [`packslip_forge`]), with
    /// this policy for the name it is requested under.
    Forge(Policy),
    Identity(Policy),
    /// The workflows a `workflow` option names, any one of which may have
    /// signed: the forge policy narrowed to each, several for a project
    /// whose signing workflow changed across the releases the registry
    /// covers. The release is still held to the repository ID, as under
    /// [`Pin::Forge`].
    Workflows(Vec<Policy>),
    Key(packslip::minisign::PublicKey),
}

/// The text of the `.pub` file a pinned key names, or none when the value
/// is the key line itself. A minisign key line is also a valid relative
/// path, so it is read as a key first: a file of that name in the working
/// directory, which may be anybody's, must not take the place of the key
/// that was pinned.
pub(crate) fn pubkey_file_text(value: &str) -> Result<Option<String>> {
    pubkey_file_text_with(value, Path::is_file)
}

fn pubkey_file_text_with(value: &str, is_file: impl Fn(&Path) -> bool) -> Result<Option<String>> {
    if packslip::minisign::PublicKey::parse(value).is_ok() || !is_file(Path::new(value)) {
        return Ok(None);
    }
    Ok(Some(file::read_to_string(value)?))
}

/// The key a pin gives as a minisign public key line or as the path of a
/// `.pub` file; see [`pubkey_file_text`].
pub(crate) fn pinned_key(value: &str) -> Result<packslip::minisign::PublicKey> {
    let text = pubkey_file_text(value)?;
    packslip::minisign::PublicKey::parse(text.as_deref().unwrap_or(value)).map_err(|e| err!("{e}"))
}

fn pin(project: &str, opts: &PackslipOptions<'_>) -> Result<Pin> {
    // Verified under the workflow policies, not the forge's: forge
    // verification derives its own repository-wide policy from the bundle
    // and would ignore the workflow. The repository ID is checked after.
    if let Some(workflows) = opts.workflows(project)? {
        return Ok(Pin::Workflows(workflow_policies(
            project, opts, &workflows,
        )?));
    }
    if let Some(pubkey) = opts.pubkey() {
        let key = pinned_key(&pubkey).map_err(|e| err!("packslip:{project}: pubkey: {e}"))?;
        return Ok(Pin::Key(key));
    }
    let explicit = Policy {
        issuer: opts.issuer(),
        identity: opts.identity(),
        identity_prefix: opts.identity_prefix(),
    };
    if !explicit.is_empty() {
        return Ok(Pin::Identity(explicit));
    }
    match Policy::for_project(project) {
        Some(policy) => Ok(Pin::Forge(policy)),
        None => bail!(
            "packslip:{project} is not on a forge mise knows, so nothing pins its signer; set `pubkey`, or `identity` and `issuer`, in its tool options"
        ),
    }
}

/// The forge policy narrowed to each named workflow file run on a tag, so a
/// workflow on a branch of the same repository cannot sign a release. An
/// entry may name another ref, for a project that signs from a branch.
fn workflow_policies(
    project: &str,
    opts: &PackslipOptions<'_>,
    workflows: &[String],
) -> Result<Vec<Policy>> {
    if opts.pubkey().is_some()
        || opts.identity().is_some()
        || opts.identity_prefix().is_some()
        || opts.issuer().is_some()
    {
        bail!(
            "packslip:{project}: `workflow` cannot be combined with `pubkey`, `identity`, `identity_prefix`, or `issuer`"
        );
    }
    let base = Policy::for_project(project)
        .filter(|policy| policy.issuer.as_deref() == Some(GITHUB_ISSUER))
        .ok_or_else(|| err!("packslip:{project}: `workflow` needs a github.com project"))?;
    let repo = base
        .identity_prefix
        .as_deref()
        .ok_or_else(|| err!("packslip:{project}: no repository to pin `workflow` under"))?;
    let mut policies = Vec::new();
    for entry in workflows {
        let (file, ref_) = match entry.trim().split_once('@') {
            Some((file, ref_)) => (file, Some(ref_)),
            None => (entry.trim(), None),
        };
        let bad_ref = ref_.is_some_and(|r| {
            !(r.starts_with("refs/tags/") || r.starts_with("refs/heads/")) || r == "refs/heads/"
        });
        if file.is_empty() || file.contains(['/', '@']) || bad_ref {
            bail!(
                "packslip:{project}: `workflow` must be a workflow file name such as `release.yaml`, optionally followed by `@refs/heads/<branch>` or `@refs/tags/`"
            );
        }
        let mut policy = base.clone();
        let path = format!("{repo}.github/workflows/{file}@");
        match ref_ {
            // A ref ending in `/` is a namespace, as in `@refs/tags/`.
            None => policy.identity_prefix = Some(format!("{path}refs/tags/")),
            Some(r) if r.ends_with('/') => policy.identity_prefix = Some(format!("{path}{r}")),
            // Any other ref is that one ref, matched whole.
            Some(r) => {
                policy.identity_prefix = None;
                policy.identity = Some(format!("{path}{r}"));
            }
        }
        if !policies.contains(&policy) {
            policies.push(policy);
        }
    }
    Ok(policies)
}

impl Pin {
    /// A vendor may publish its index from a different workflow than its bundles.
    /// The override replaces only the list's subject constraint, retaining the issuer.
    fn for_release_list(&self, opts: &PackslipOptions<'_>) -> Result<Self> {
        let Some(value) = opts.raw.opts.get("list_identity_prefix") else {
            return Ok(self.clone());
        };
        let Some(prefix) = value.as_str().filter(|prefix| !prefix.trim().is_empty()) else {
            bail!("packslip: list_identity_prefix must be a non-empty string");
        };
        let Some(policy) = self.first_policy() else {
            bail!("packslip: list_identity_prefix cannot be combined with pubkey");
        };
        if policy.issuer.as_deref().is_none_or(str::is_empty) {
            bail!("packslip: list_identity_prefix requires an issuer");
        }
        let policy = Policy {
            issuer: policy.issuer.clone(),
            identity: None,
            identity_prefix: Some(prefix.to_string()),
        };
        Ok(match self {
            // A forge project's list is still held to the repository ID mise
            // pinned: the option changes who may sign it, not which
            // repository it must come from.
            Pin::Forge(_) | Pin::Workflows(_) => Self::Workflows(vec![policy]),
            Pin::Identity(_) | Pin::Key(_) => Self::Identity(policy),
        })
    }

    /// The identity policy, or for several the first, which carries the issuer
    /// they all share.
    fn first_policy(&self) -> Option<&Policy> {
        match self {
            Pin::Forge(policy) | Pin::Identity(policy) => Some(policy),
            Pin::Workflows(policies) => policies.first(),
            Pin::Key(_) => None,
        }
    }

    /// The signers a `workflow` list names together, as the signer pin records
    /// them: listing several says a release may move from one to another.
    fn listed_signers(&self) -> Vec<String> {
        let Pin::Workflows(policies) = self else {
            return Vec::new();
        };
        if policies.len() < 2 {
            return Vec::new();
        }
        policies
            .iter()
            .filter_map(|policy| policy.identity.as_ref().or(policy.identity_prefix.as_ref()))
            .map(|identity| packslip_pins::signer_of("sigstore-oidc", identity))
            .collect()
    }

    /// The fingerprint of the key a release verified under this pin was
    /// signed with, for the signer pin to hold to. A verified release names
    /// its key by the ID in the key line alone, which a line for any other
    /// key can carry.
    fn key_fingerprint(&self) -> Option<String> {
        match self {
            Pin::Key(key) => Some(key.fingerprint()),
            Pin::Forge(_) | Pin::Identity(_) | Pin::Workflows(_) => None,
        }
    }

    /// What may have signed: one trust, or one per accepted identity.
    fn trusts(&self) -> Vec<Trust<'_>> {
        match self {
            Pin::Forge(policy) | Pin::Identity(policy) => vec![Trust::Identity(policy)],
            Pin::Workflows(policies) => policies.iter().map(Trust::Identity).collect(),
            Pin::Key(key) => vec![Trust::Key(key)],
        }
    }

    // Release lists can use a separate `list_identity_prefix` policy.
    fn bundle_verification_error(&self, error: packslip::verify::Error) -> jdx_err::Report {
        // A different workflow in the same repository is a different signer.
        // Only explain a ref change when the workflow itself matches.
        if let Pin::Workflows(policies) = self
            && policies.len() == 1
            && let packslip::verify::Error::Sigstore(packslip::sigstore::Error::IdentityPrefix {
                actual,
                expected,
            }) = &error
            && let Some(workflow) = expected.strip_suffix("@refs/tags/")
            && let Some(branch) = actual
                .strip_prefix(workflow)
                .and_then(|suffix| suffix.strip_prefix("@refs/heads/"))
        {
            return err!(
                "{error}\nThis workflow ran on branch {branch:?}, but mise only accepts tags for it. \
                 Check for a mise update. If you pin `workflow` in mise.toml, confirm the new ref \
                 with the publisher before changing that setting."
            );
        }
        err!("{error}")
    }

    /// Run `verify` against each accepted signer and keep the first success;
    /// when none match, report every refusal.
    fn verify_any<T>(&self, mut verify: impl FnMut(&Trust<'_>) -> Result<T>) -> Result<T> {
        let mut refusals = Vec::new();
        for trust in self.trusts() {
            match verify(&trust) {
                Ok(verified) => return Ok(verified),
                Err(err) => refusals.push(err.to_string()),
            }
        }
        match refusals.len() {
            1 => bail!("{}", refusals[0]),
            _ => bail!("no accepted signer matched:\n  {}", refusals.join("\n  ")),
        }
    }

    /// What a forge project's `bundle` must be signed by, given the lock
    /// entries its install or lock resolution already has; none for an
    /// identity or a key the tool options give, which the options alone
    /// decide. A `workflow` option only narrows the forge's policy to named
    /// workflow files, so it is held to the repository ID like the forge pin
    /// it narrows.
    async fn forge<'a>(
        &self,
        project: &str,
        lock: impl IntoIterator<Item = &'a PlatformInfo>,
        bundle: &str,
    ) -> Result<Option<ForgeExpect>> {
        match self {
            Pin::Forge(_) | Pin::Workflows(_) => {
                Ok(Some(ForgeExpect::new(project, lock, bundle).await?))
            }
            Pin::Identity(_) | Pin::Key(_) => Ok(None),
        }
    }
}

/// A verified bundle, and for a forge project the check that says which
/// repository signed it and how it relates to the one requested.
struct Accepted {
    verified: packslip::Verified,
    check: Option<Check>,
    /// The verified statement as it was signed.
    payload: Vec<u8>,
}

impl Accepted {
    /// The release is for the requested project: under its name, or under
    /// another name of the same repository that the forge check followed.
    fn check_project(&self, project: &str) -> Result<()> {
        if self.verified.project != project && self.check.is_none() {
            bail!(
                "the packslip is for {}, not {project}",
                self.verified.project
            );
        }
        Ok(())
    }
}

/// A verified release and the artifact one target installs from it.
#[derive(Clone)]
struct TargetRelease {
    statement: Statement,
    /// The statement as it was signed; see [`Accepted::payload`].
    payload: Vec<u8>,
    artifact: Artifact,
}

/// How a vendor's bundles are checked beyond the signer pin: whether a
/// transparency log entry is required, the Sigstore trust root the
/// certificate and the log entry are checked against, and the deployment
/// environment the signing job must have run in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BundleChecks {
    pub(crate) require_log: bool,
    /// The text of the `trusted_root.json` the `trusted_root` option names;
    /// none for the root built into packslip, Sigstore's public one.
    pub(crate) trusted_root: Option<String>,
    /// The deployment environment a release must have been signed in; none
    /// for a release list.
    pub(crate) environment: Option<String>,
}

impl BundleChecks {
    /// A logged bundle under Sigstore's public trust root.
    pub(crate) fn public() -> Self {
        Self {
            require_log: true,
            trusted_root: None,
            environment: None,
        }
    }

    /// What these checks add to a release list's cache key: the log
    /// requirement and a digest of the trust root. A list isn't held to the
    /// environment.
    fn cache_key(&self) -> String {
        format!(
            "{}\0{}",
            self.require_log,
            trusted_root_digest(self.trusted_root.as_deref())
        )
    }

    /// Hold a bundle whose signature has been verified to the deployment
    /// environment these checks name, if any.
    fn check_environment(&self, bundle: &str) -> Result<()> {
        let Some(expected) = &self.environment else {
            return Ok(());
        };
        let signed_in = crate::github::sigstore::bundle_deployment_environment(bundle)
            .map_err(|e| err!("reading the environment the packslip was signed in: {e}"))?;
        match signed_in {
            Some(name) if name == *expected => Ok(()),
            Some(name) => bail!(
                "the packslip was signed in the deployment environment {name:?}, but {expected:?} is required"
            ),
            None => bail!(
                "the packslip was signed by a job that ran in no deployment environment, but {expected:?} is required"
            ),
        }
    }
}

/// The sha256 of a trust root's text; empty for the built-in root.
fn trusted_root_digest(text: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    text.map(|text| hex::encode(Sha256::digest(text.as_bytes())))
        .unwrap_or_default()
}

/// Verify a bundle and, for each artifact path given, its digest and size;
/// a forge project's by its repository ID. Blocks: packslip drives sigstore
/// on a runtime of its own.
fn verify_bundle(
    bundle: &str,
    pin: &Pin,
    forge: Option<&ForgeExpect>,
    checks: &BundleChecks,
    artifacts: &[&Path],
) -> Result<Accepted> {
    file::run_blocking(|| {
        let root = packslip::sigstore::trusted_root(checks.trusted_root.as_deref())
            .map_err(|e| err!("{e}"))?;
        let options = packslip::Options {
            require_log: checks.require_log,
            trusted_root: &root,
        };
        if let Some(forge) = forge
            && !matches!(pin, Pin::Workflows(_))
        {
            let verified = forge.verify(bundle, options, artifacts)?;
            checks.check_environment(bundle)?;
            return Ok(Accepted {
                verified: verified.verified,
                check: Some(verified.check),
                payload: payload(bundle)?,
            });
        }
        let verified = pin.verify_any(|trust| {
            packslip::verify(bundle, trust, options, artifacts)
                .map_err(|e| pin.bundle_verification_error(e))
        })?;
        checks.check_environment(bundle)?;
        // A workflow pin, verified under its own policies, is held to the
        // repository ID as one verified under the forge's is.
        let check = match forge {
            Some(forge) => Some(forge.check(
                bundle,
                &verified.project,
                &verified.key_id,
                verified.issuer.as_deref(),
            )?),
            None => None,
        };
        Ok(Accepted {
            verified,
            check,
            payload: payload(bundle)?,
        })
    })
}

/// What a bundle signs, for one whose signature has been verified.
fn payload(bundle: &str) -> Result<Vec<u8>> {
    packslip::sigstore::peek_statement(bundle).map_err(|e| err!("{e}"))
}

/// Verify a vendor's release list for `project`: a forge project's by its
/// repository ID, so a renamed repository's list, signed under its new
/// name, still speaks for it. Any other list must name `project` itself,
/// which the caller checks.
///
/// One resolution reads the same list several times (for the recommendation,
/// the versions, and each candidate), so the signature check of a given text
/// under a given pin and this machine's pins is done once per process. Only
/// the latest text is kept for each project and signer. Expiry is checked
/// every time.
///
/// `lock` is the selected version's lock entries, whose repository IDs the
/// list is held to as its bundles are; none when no version is selected yet.
async fn verify_project_release_list(
    project: &str,
    bundle: &str,
    pin: &Pin,
    checks: &BundleChecks,
    lock: &[&PlatformInfo],
) -> Result<(ReleaseListStatement, Option<ForgePin>)> {
    use sha2::{Digest, Sha256};
    struct Verified {
        text: String,
        pins: String,
        list: ReleaseListStatement,
        forge: Option<ForgePin>,
    }
    static VERIFIED: std::sync::LazyLock<std::sync::Mutex<BTreeMap<String, Verified>>> =
        std::sync::LazyLock::new(Default::default);
    let key = release_list_cache_key(project, pin, checks, lock);
    let text = hex::encode(Sha256::digest(bundle.as_bytes()));
    let pins = pins_digest()?;
    if let Some(verified) = VERIFIED.lock().unwrap().get(&key)
        && verified.text == text
        && verified.pins == pins
    {
        check_list_current(&verified.list)?;
        return Ok((verified.list.clone(), verified.forge.clone()));
    }
    let (list, forge) =
        verify_project_release_list_uncached(project, bundle, pin, checks, lock).await?;
    let verified = Verified {
        text,
        pins,
        list: list.clone(),
        forge: forge.clone(),
    };
    VERIFIED.lock().unwrap().insert(key, verified);
    Ok((list, forge))
}

/// What a verified release list is cached under: the project, the pin, and
/// the repository IDs its lock entries commit to, since a list one lockfile
/// refuses must not be served to it from a verification made without it.
fn release_list_cache_key(
    project: &str,
    pin: &Pin,
    checks: &BundleChecks,
    lock: &[&PlatformInfo],
) -> String {
    let ids: std::collections::BTreeSet<String> = lock
        .iter()
        .filter_map(|info| packslip_forge::lock_pin(project, info))
        .map(|pin| pin.repository_id)
        .collect();
    let ids = ids.into_iter().join(",");
    format!("{project}\0{pin:?}\0{}\0{ids}", checks.cache_key())
}

/// A digest of this machine's signer pins, every project's: a pin left under a
/// repository's former name holds its releases too, so a cached verification
/// is reused only while no pin anywhere has changed.
fn pins_digest() -> Result<String> {
    pins_digest_at(&packslip_pins::pins_file())
}

fn pins_digest_at(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(err).wrap_err_with(|| format!("reading {}", path.display())),
    };
    Ok(hex::encode(Sha256::digest(&text)))
}

async fn verify_project_release_list_uncached(
    project: &str,
    bundle: &str,
    pin: &Pin,
    checks: &BundleChecks,
    lock: &[&PlatformInfo],
) -> Result<(ReleaseListStatement, Option<ForgePin>)> {
    let Some(forge) = pin.forge(project, lock.iter().copied(), bundle).await? else {
        return Ok((verify_release_list(bundle, pin, checks)?, None));
    };
    file::run_blocking(|| {
        let root = packslip::sigstore::trusted_root(checks.trusted_root.as_deref())
            .map_err(|e| err!("{e}"))?;
        let options = packslip::Options {
            require_log: checks.require_log,
            trusted_root: &root,
        };
        // A workflow pin's list, or one a `list_identity_prefix` signs, is
        // verified under its policies and then held to the repository ID by
        // the certificate's source repository, which a list signer's
        // workflow need not belong to.
        let (list, check) = if matches!(pin, Pin::Workflows(_)) {
            let verified = pin.verify_any(|trust| {
                packslip::verify_release_list(bundle, trust, options).map_err(|e| err!("{e}"))
            })?;
            let check = forge.check_source(
                bundle,
                &verified.list.predicate.project,
                &verified.key_id,
                verified.issuer.as_deref(),
            )?;
            (verified.list, check)
        } else {
            let verified = forge.verify_list(bundle, options)?;
            (verified.verified.list, verified.check)
        };
        check_list_current(&list)?;
        Ok((list, check.pin))
    })
}

fn check_list_current(list: &ReleaseListStatement) -> Result<()> {
    if !list.is_current(jiff::Timestamp::now()) {
        bail!(
            "the release list expired at {}; the vendor has not published a fresh one",
            list.predicate.expires_at
        );
    }
    Ok(())
}

pub(crate) fn verify_release_list(
    bundle: &str,
    pin: &Pin,
    checks: &BundleChecks,
) -> Result<ReleaseListStatement> {
    file::run_blocking(|| {
        let root = packslip::sigstore::trusted_root(checks.trusted_root.as_deref())
            .map_err(|e| err!("{e}"))?;
        let options = packslip::Options {
            require_log: checks.require_log,
            trusted_root: &root,
        };
        let verified = pin.verify_any(|trust| {
            packslip::verify_release_list(bundle, trust, options).map_err(|e| err!("{e}"))
        })?;
        check_list_current(&verified.list)?;
        Ok(verified.list)
    })
}

/// The headers a download from GitHub needs; nothing for anywhere else.
/// Listing timestamps only filter candidates. The authenticated log time
/// decides whether a selected release is old enough to install.
/// Whether the release-age cutoff has already had its say about this version.
///
/// The cutoff decides which release a fuzzy request may pick. A lockfile entry
/// and an explicit pin like `hk = "2.0.1"` are both that decision already taken
/// and committed, so re-applying the cutoff here would reject a version mise
/// itself resolved — `minimum_release_age` documents both as unfiltered.
fn selection_already_made(tv: &ToolVersion) -> bool {
    tv.resolved_from_lockfile() || tv.request_pinned_this_version()
}

/// Refuse a release newer than the cutoff; see [`verified_age_allowed`].
fn check_verified_age(
    logged_at: Option<&str>,
    published_at: &str,
    allow_unlogged: bool,
    before: Option<jiff::Timestamp>,
) -> Result<()> {
    let Some(before) = before else {
        return Ok(());
    };
    let (time, source) = match logged_at {
        Some(time) => (time, "transparency log"),
        None if allow_unlogged => (published_at, "unlogged manifest"),
        None => bail!(
            "packslip release has no transparency-log time, so only the manifest itself says how old it is; refusing to bypass minimum_release_age"
        ),
    };
    if !verified_age_allowed(logged_at, published_at, allow_unlogged, Some(before))? {
        bail!(
            "packslip release was recorded by the {source} at {time}, after the allowed cutoff {before}; refusing to bypass minimum_release_age"
        );
    }
    Ok(())
}

/// A withdrawal in the vendor's signed list is the end of the matter: no
/// stamp, mirror, or cached manifest reinstates the version.
fn refuse_if_withdrawn(project: &str, version: &str, entry: &ReleaseRef) -> Result<()> {
    if entry.is_yanked() {
        bail!(
            "packslip:{project}@{version} was withdrawn by the vendor{}",
            entry
                .status_reason
                .as_deref()
                .map(|r| format!(": {r}"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

/// Whether a release is old enough for the cutoff, by the time the
/// transparency log recorded it. The manifest's own `published_at` dates it
/// only when the user agreed to take unlogged bundles (`allow_unlogged`):
/// a logged bundle can verify while its entry carries no time, and with
/// nothing else to date it by, it is too new.
fn verified_age_allowed(
    logged_at: Option<&str>,
    published_at: &str,
    allow_unlogged: bool,
    before: Option<jiff::Timestamp>,
) -> Result<bool> {
    let Some(before) = before else {
        return Ok(true);
    };
    let recorded = match logged_at {
        Some(time) => time,
        None if allow_unlogged => published_at,
        None => return Ok(false),
    };
    let recorded: jiff::Timestamp = recorded
        .parse()
        .wrap_err("invalid verified packslip timestamp")?;
    Ok(recorded <= before)
}

/// Refuse a list whose sequence is below one already accepted for the
/// project, and remember the highest seen. The crate verifies the list
/// and its expiry; this is the consumer's part, kept with the pins.
fn check_sequence(
    project: &str,
    list: &ReleaseListStatement,
    forge: Option<&ForgePin>,
) -> Result<()> {
    crate::packslip_pins::check_sequence(project, list.predicate.sequence, forge)
}

/// Where a release's packslip is.
#[derive(Debug, Clone, Serialize)]
struct Located {
    url: String,
    /// The digest a signed release list recorded for the bundle, if any.
    digest: Option<String>,
    /// Whether the GitHub repository keeps no signed list. Checked again once
    /// the bundle verifies: its certificate's repository ID shows whether a
    /// list was accepted for the repository under a name it had before.
    list_missing: bool,
}

/// What the vendor's own signed list says about a version.
#[derive(Debug, Clone, Serialize)]
enum Vendor {
    /// The list names the version.
    Listed(Located),
    /// The list does not name the version.
    Unlisted,
    /// The GitHub repository keeps no list.
    NoList,
}

impl Vendor {
    fn digest(self) -> Option<String> {
        match self {
            Vendor::Listed(located) => located.digest,
            Vendor::Unlisted | Vendor::NoList => None,
        }
    }

    fn list_missing(&self) -> bool {
        matches!(self, Vendor::NoList)
    }
}

/// A GitHub repository that keeps no signed list may not have kept one
/// under any name: now that a verified certificate gives the repository's
/// ID, a list accepted before a rename counts.
fn check_list_still_missing(project: &str, located: &Located, check: Option<&Check>) -> Result<()> {
    match check.and_then(|check| check.pin.as_ref()) {
        Some(forge) if located.list_missing => {
            packslip_pins::check_missing_list(project, Some(forge))
        }
        _ => Ok(()),
    }
}

/// Why a candidate is dropped, unverified, when its listed date is too new.
const LISTED_AFTER_CUTOFF: &str = "listed release date is after the allowed cutoff";

/// Why a candidate is dropped when its verified release time is too new.
const AFTER_CUTOFF: &str = "verified release time is after the allowed cutoff";

/// How long resolution reuses a release it verified.
///
/// Only resolution reads this: it decides which candidate a fuzzy request
/// picks, and `mise install`, `mise lock` and `mise use` verify the chosen
/// release from scratch whatever it says. Only a verification that passed is
/// kept, so a stale entry can at worst pick a release install then refuses,
/// never admit one. The key holds everything the verdict rests on that can be
/// read without downloading the bundle (see [`ResolutionVerificationKey`]),
/// and the cache file name carries the mise build, so a new trusted root or
/// verifier starts over. What the key cannot hold is a bundle that no signed
/// digest pins (a release on a repository with no signed list, no stamp)
/// being replaced in place, and a forge's answer about a renamed repository;
/// a day bounds how long resolution could lean on either.
const RESOLUTION_VERIFICATION_TTL: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);

/// Everything a release's verification for resolution depends on that is
/// known before its bundle is downloaded. A cached verification is reused
/// only under the same key.
#[derive(Serialize)]
struct ResolutionVerificationKey<'a> {
    project: &'a str,
    version: &'a str,
    /// The tool options the signer pin and the trust root come from, with a
    /// key file's text in place of its path and a trust root file's digest
    /// alongside its path.
    signer: BTreeMap<&'static str, String>,
    /// The stamp followed: its host, manifest URL and digest.
    stamp: Option<(&'a str, &'a str, Option<&'a str>)>,
    /// What the vendor's signed list, read fresh, says about the version.
    vendor: &'a Vendor,
    /// The signers this machine accepted before, which the bundle's signer is
    /// checked against: the project's pin, or one a rename left under
    /// another name.
    pins: String,
}

/// The [`ResolutionVerificationKey`] of a release, as the text compared.
fn resolution_verification_key(
    project: &str,
    version: &str,
    opts: &PackslipOptions<'_>,
    checks: &BundleChecks,
    stamp: Option<&crate::packslip_stamps::Stamp>,
    vendor: &Vendor,
    pins: String,
) -> Result<String> {
    let mut signer = BTreeMap::new();
    for key in [
        "pubkey",
        "identity",
        "identity_prefix",
        "issuer",
        "workflow",
        "allow_unlogged",
        "trusted_root",
    ] {
        if let Some(value) = opts.raw.opts.get(key) {
            signer.insert(key, value.to_string());
        }
    }
    if let Some(pubkey) = opts.pubkey()
        && let Some(text) = pubkey_file_text(&pubkey)?
    {
        signer.insert("pubkey_file", text);
    }
    // The root the verification used, read once with it, so a file that
    // changes in between cannot file one root's verdict under another's key.
    if let Some(text) = &checks.trusted_root {
        signer.insert("trusted_root_file", trusted_root_digest(Some(text)));
    }
    if let Some(name) = &checks.environment {
        signer.insert("environment", name.clone());
    }
    let key = ResolutionVerificationKey {
        project,
        version,
        signer,
        stamp: stamp.map(|stamp| {
            (
                stamp.host.as_str(),
                stamp.entry.packslip.as_str(),
                stamp.digest.as_deref(),
            )
        }),
        vendor,
        pins,
    };
    Ok(serde_json::to_string(&key)?)
}

/// What resolution keeps of a verified release: the statement and the
/// times the release-age cutoff is checked against, which is applied again
/// on every read, as is the choice of artifact for this host.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ResolutionVerification {
    key: String,
    statement: String,
    logged_at: Option<String>,
    published_at: String,
}

impl PackslipBackend {
    pub(crate) fn from_arg(ba: BackendArg) -> Self {
        Self { ba: Arc::new(ba) }
    }

    fn project(&self) -> Result<String> {
        project_name(&self.ba.tool_name())
    }

    /// The forge repository as `owner/repo`, for a project on github.com.
    fn repo(project: &str) -> Option<String> {
        repository(project).map(|(_, owner, repo)| format!("{owner}/{repo}"))
    }

    /// The tool whose catalog on mise-versions stands in for api.github.com,
    /// if there is one. mise-versions catalogs the versions of a registry
    /// tool's preferred backend, which for a packslip tool is the same listing
    /// [`Self::vendor_versions`] makes (its update job runs `mise ls-remote`),
    /// and it mirrors that repository's releases. Which of those versions this
    /// client accepts is still decided here: the signed list, stamps and every
    /// manifest are read and verified on each resolution, so a stale catalog
    /// can only hold back a new release, never admit one that policy refuses.
    ///
    /// The tool is this arg's own registry entry, or the one registry tool
    /// whose preferred backend an explicit `packslip:jdx/fnox` names. Registry
    /// options the explicit arg does not inherit (fnox's `workflow`) do not
    /// rule it out, by the same argument: a version they kept out of the
    /// catalog is only held back, and every version in it is still verified
    /// with this arg's own options.
    fn versions_host_tool(&self) -> Option<&'static str> {
        if !Settings::get().use_versions_host {
            return None;
        }
        crate::backend::versions_host_tool(&self.ba, false)
    }

    /// Every release carrying a packslip, oldest first, from mise-versions.
    /// `None` sends the caller to GitHub, for a tool the host does not
    /// describe or has nothing for.
    async fn mirrored_versions(&self) -> Result<Option<Vec<VersionInfo>>> {
        let Some(tool) = self.versions_host_tool() else {
            return Ok(None);
        };
        let versions = match crate::versions_host::list_versions(tool).await {
            Ok(Some(versions)) => versions,
            Ok(None) => return Ok(None),
            Err(err) => {
                debug!("{}: mise-versions has no listing: {err:#}", self.ba);
                return Ok(None);
            }
        };
        let versions: Vec<_> = versions
            .into_iter()
            .filter_map(|v| version_info(Some(v.version), v.created_at, v.release_url))
            .collect();
        Ok((!versions.is_empty()).then_some(versions))
    }

    /// The release tag mise-versions records for `version`, so its release
    /// mirror can be asked for that one release rather than GitHub for all.
    /// A cached listing answers first; one that does not name the version yet
    /// is fetched again. A tag only says where to look: the release it names
    /// must still carry the packslip.
    async fn mirrored_tag(&self, project: &str, version: &str) -> Result<Option<String>> {
        let Some(repo) = Self::repo(project) else {
            return Ok(None);
        };
        if self.versions_host_tool().is_none() {
            return Ok(None);
        }
        let tag = |versions: &[VersionInfo]| {
            versions
                .iter()
                .filter(|v| v.version == version)
                .filter_map(|v| v.release_url.as_deref().and_then(release_url_tag))
                .find(|tag| tag_version(tag, project).as_deref() == Some(version))
        };
        if let Some(tag) = tag(&self.vendor_listing(project, &repo, false).await?) {
            return Ok(Some(tag));
        }
        Ok(tag(&self.vendor_listing(project, &repo, true).await?))
    }

    /// Every release of a github.com project carrying a packslip, oldest
    /// first, as the release mirror lists them: before the vendor's signed
    /// list or any stamp has a say. This is only where the candidates come
    /// from, so it is kept like any backend's version list, for
    /// `fetch_remote_versions_cache`. What is done with it is not: the signed
    /// list and the stamps are applied fresh on every resolution, and every
    /// manifest is verified, so a stale copy can only hold back a new release,
    /// never admit one that policy refuses. A `refresh` replaces the copy with
    /// every release the catalog or the asset listing names now, so it never
    /// loses one a plain read made at the same time would have found.
    async fn vendor_listing(
        &self,
        project: &str,
        repo: &str,
        refresh: bool,
    ) -> Result<Vec<VersionInfo>> {
        // A listing from the versions host lags GitHub, so it is not reused
        // once the host is turned off. Do not reuse the old contexts either:
        // their API fallback could stop at an unrelated stable release.
        let context = if self.versions_host_tool().is_some() {
            "packslip-vendor-listing-paged"
        } else {
            "packslip-vendor-listing-direct-paged"
        };
        let cache = self.get_remote_version_cache_with_context(Some(context));
        let mut cache = cache.lock().await;
        if Settings::get().offline() {
            return Ok(crate::backend::cached_remote_versions_offline(
                &self.ba, &cache,
            ));
        }
        let fetch = || self.fetch_vendor_listing(project, repo, refresh);
        if refresh {
            cache.refresh_async(fetch).await
        } else {
            cache.get_or_try_init_async(fetch).await.cloned()
        }
    }

    async fn fetch_vendor_listing(
        &self,
        project: &str,
        repo: &str,
        refresh: bool,
    ) -> Result<Vec<VersionInfo>> {
        // A refresh is asked for because the listing at hand may lack a
        // release, so it reads the asset listing as well as the registry
        // catalog. mise-versions updates the two apart, and either can be the
        // one that has a new release first, so neither stands in for both.
        let catalog = self.mirrored_versions().await?;
        if !refresh && let Some(versions) = catalog {
            return Ok(versions);
        }
        let asset_name = bundle_name(project);
        // GitHub's prerelease flag is not consulted: the version says.
        let releases = if refresh {
            github::refresh_release_versions_with_asset(repo, &asset_name).await?
        } else {
            github::list_release_versions_with_asset(repo, &asset_name).await?
        };
        let mut versions: Vec<VersionInfo> = releases
            .into_iter()
            .filter_map(|r| {
                version_info(
                    tag_version(&r.tag_name, project),
                    r.released_at,
                    Some(format!(
                        "https://github.com/{repo}/releases/tag/{}",
                        r.tag_name
                    )),
                )
            })
            .collect();
        versions.reverse();
        Ok(match catalog {
            Some(catalog) => merge_listings(versions, catalog),
            None => versions,
        })
    }

    async fn release_list(
        &self,
        project: &str,
        pin: &Pin,
        opts: &PackslipOptions<'_>,
        lock: &[&PlatformInfo],
    ) -> Result<ReleaseListStatement> {
        let pin = pin.for_release_list(opts)?;
        let url = well_known_url(project);
        let text = fetch_policy_text(&url)
            .await
            .transpose()
            .unwrap_or_else(|| Err(err!("{url} answered 404 Not Found")))
            .wrap_err_with(|| {
                format!("fetching the release list of packslip:{project} from {url}")
            })?;
        let (list, forge) =
            verify_project_release_list(project, &text, &pin, &opts.checks(project).await?, lock)
                .await
                .wrap_err_with(|| format!("verifying the release list of packslip:{project}"))?;
        if list.predicate.project != project && !matches!(pin, Pin::Forge(_)) {
            bail!(
                "the release list at {url} is for {}, not {project}",
                list.predicate.project
            );
        }
        check_sequence(project, &list, forge.as_ref())?;
        Ok(list)
    }

    /// The signed list a github.com repository may keep at `.well-known`
    /// on its default branch, verified against its list signer (by default,
    /// the same identity as its packslips). `None` when the repository has
    /// none, which is the usual case: a vendor writes one only to withdraw
    /// a release, flag a security fix, or list a release whose tag names no version.
    async fn github_list(
        &self,
        project: &str,
        repo: &str,
        pin: &Pin,
        opts: &PackslipOptions<'_>,
        lock: &[&PlatformInfo],
    ) -> Result<Option<ReleaseListStatement>> {
        let pin = pin.for_release_list(opts)?;
        let path = match repository_subpath(project) {
            Some(sub) => format!(".well-known/packslip/{sub}.json"),
            None => ".well-known/packslip.json".to_string(),
        };
        // mise-versions first, which tells a repository with no list from one
        // whose list it could not read. Then the CDN, not the contents API:
        // the list has to be read on every resolution, and api.github.com's
        // rate limit is what fails first for users without a token. The CDN
        // serves the default branch for `HEAD` and takes the same token for a
        // private repository.
        let url = format!("https://raw.githubusercontent.com/{repo}/HEAD/{path}");
        let Some(text) = fetch_github_policy_text(repo, repository_subpath(project), &url)
            .await
            .wrap_err_with(|| format!("fetching the release list of packslip:{project}"))?
        else {
            packslip_pins::check_missing_list(project, None)?;
            return Ok(None);
        };
        let (list, forge) =
            verify_project_release_list(project, &text, &pin, &opts.checks(project).await?, lock)
                .await
                .wrap_err_with(|| format!("verifying the release list of packslip:{project}"))?;
        if list.predicate.project != project && !matches!(pin, Pin::Forge(_)) {
            bail!(
                "the release list in github.com/{repo} is for {}, not {project}",
                list.predicate.project
            );
        }
        check_sequence(project, &list, forge.as_ref())?;
        Ok(Some(list))
    }

    /// What the vendor themselves say about a version, from the release
    /// list they sign: a withdrawal refuses it outright, and the entry pins
    /// the manifest's digest. `None` only when no signed list covers the
    /// version, which a project served from a GitHub repository is allowed
    /// to do and any other project is not.
    async fn vendor_entry(
        &self,
        project: &str,
        tv: &ToolVersion,
        pin: &Pin,
        opts: &PackslipOptions<'_>,
    ) -> Result<Vendor> {
        // The version is chosen, so the list is held to the repository IDs
        // its lock entries commit to, as the bundle will be.
        let lock: Vec<&PlatformInfo> = tv.lock_platforms.values().collect();
        if let Some(repo) = Self::repo(project) {
            let Some(list) = self.github_list(project, &repo, pin, opts, &lock).await? else {
                return Ok(Vendor::NoList);
            };
            let Some(entry) = list
                .predicate
                .releases
                .iter()
                .find(|r| r.version == tv.version)
            else {
                return Ok(Vendor::Unlisted);
            };
            refuse_if_withdrawn(project, &tv.version, entry)?;
            return Ok(Vendor::Listed(Located {
                url: entry.packslip.clone(),
                digest: list.digest_of(&entry.packslip).map(str::to_string),
                list_missing: false,
            }));
        }
        let list = self.release_list(project, pin, opts, &lock).await?;
        let Some(entry) = list
            .predicate
            .releases
            .iter()
            .find(|r| r.version == tv.version)
        else {
            bail!(
                "the release list of packslip:{project} has no version {}",
                tv.version
            );
        };
        refuse_if_withdrawn(project, &tv.version, entry)?;
        Ok(Vendor::Listed(Located {
            url: entry.packslip.clone(),
            digest: list.digest_of(&entry.packslip).map(str::to_string),
            list_missing: false,
        }))
    }

    async fn locate_bundle(
        &self,
        project: &str,
        tv: &ToolVersion,
        pin: &Pin,
        opts: &PackslipOptions<'_>,
    ) -> Result<Located> {
        let vendor = self.vendor_entry(project, tv, pin, opts).await?;
        self.locate_vendor_bundle(project, tv, vendor).await
    }

    /// Where the bundle is, given what the vendor's signed list said.
    async fn locate_vendor_bundle(
        &self,
        project: &str,
        tv: &ToolVersion,
        vendor: Vendor,
    ) -> Result<Located> {
        let list_missing = vendor.list_missing();
        if let Vendor::Listed(located) = vendor {
            return Ok(located);
        }
        // No signed list names the manifest, so the release asset is the
        // only place left to find it. Only a GitHub project gets here.
        let asset_name = bundle_name(project);
        let repo = Self::repo(project)
            .ok_or_else(|| err!("packslip:{project} publishes no signed release list"))?;
        let find = |releases: &[github::GithubRelease]| {
            releases.iter().filter(|r| !r.draft).find_map(|r| {
                let asset = r.assets.iter().find(|a| a.name == asset_name)?;
                (tag_version(&r.tag_name, project).as_deref() == Some(tv.version.as_str()))
                    .then(|| asset.clone())
            })
        };
        let mut found = None;
        let mut probe_error = None;
        // A failed lookup here defers to the standard tag probes and the
        // catalog below, and is reported only if they find nothing either.
        match self.mirrored_tag(project, &tv.version).await {
            Ok(Some(tag)) => {
                match github::get_release_with_versions_host(&repo, &tag, true).await {
                    Ok(release) => {
                        found = find(std::slice::from_ref(&release));
                        if found.is_none() {
                            // A mirrored release fetched before the packslip was uploaded
                            // must not stand in for the release as it is now.
                            debug!(
                                "packslip:{project}: the mirrored {tag} carries no {asset_name}"
                            );
                        }
                    }
                    Err(err) => {
                        probe_error.get_or_insert(err);
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                probe_error.get_or_insert(err);
            }
        }
        if found.is_none() {
            // An exact version need not appear in a busy repository's recent
            // release listing. Ask for the common tag forms directly; the
            // signed manifest still has to name this project and version.
            for tag in [tv.version.clone(), format!("v{}", tv.version)] {
                match github::get_release_with_versions_host(&repo, &tag, true).await {
                    Ok(release) => found = find(std::slice::from_ref(&release)),
                    // A missing tag is the common case; any other failure
                    // still lets the catalog try, and is reported if it
                    // cannot find the release either.
                    Err(err) if crate::versions_host::is_not_found(&err) => continue,
                    Err(err) => {
                        probe_error.get_or_insert(err);
                        continue;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
        }
        if found.is_none() {
            // Nonstandard tag prefixes come from the asset-filtered catalog,
            // not the generic listing that may stop at an unrelated release.
            // A cached listing from before the release was published lacks
            // it, so a miss refreshes the listing once.
            let tag_of = |versions: &[VersionInfo]| {
                versions
                    .iter()
                    .find(|v| v.version == tv.version)
                    .and_then(|v| v.release_url.as_deref())
                    .and_then(release_url_tag)
            };
            let looked_up: Result<Option<github::GithubRelease>> = async {
                let mut tag = tag_of(&self.vendor_listing(project, &repo, false).await?);
                if tag.is_none() && !Settings::get().offline() {
                    tag = tag_of(&self.vendor_listing(project, &repo, true).await?);
                }
                match tag {
                    Some(tag) => Ok(Some(
                        github::get_release_with_versions_host(&repo, &tag, true).await?,
                    )),
                    None => Ok(None),
                }
            }
            .await;
            match looked_up {
                Ok(release) => {
                    found = release.and_then(|release| find(std::slice::from_ref(&release)));
                }
                // The probe's failure explains a miss better than the
                // catalog's.
                Err(err) => return Err(probe_error.take().unwrap_or(err)),
            }
        }
        if found.is_none()
            && let Some(err) = probe_error
        {
            return Err(err);
        }
        let Some(asset) = found else {
            bail!(
                "github.com/{repo} has no release {} carrying {asset_name}; mise installs from a packslip and does not guess at release assets",
                tv.version
            );
        };
        Ok(Located {
            // A private repository serves nothing at the browser URL, and the
            // asset's API endpoint is already in hand here.
            url: github::pick_reachable_asset_url(&asset.browser_download_url, &asset.url).await,
            digest: None,
            list_missing,
        })
    }

    /// Fetch and verify the release manifest without downloading its artifact.
    /// Lock generation uses this to learn artifact URLs and signed digests for
    /// any target platform, while latest-version selection uses the same policy
    /// path to decide whether a candidate is eligible.
    async fn verified_release(
        &self,
        project: &str,
        tv: &ToolVersion,
        pin: &Pin,
        opts: &PackslipOptions<'_>,
        stamp: Option<&crate::packslip_stamps::Stamp>,
    ) -> Result<(Statement, Accepted)> {
        let vendor = self.vendor_entry(project, tv, pin, opts).await?;
        let checks = opts.release_checks(project, &tv.version).await?;
        self.verified_vendor_release(project, tv, pin, &checks, stamp, vendor)
            .await
    }

    /// [`Self::verified_release`] with the vendor's signed list already read.
    async fn verified_vendor_release(
        &self,
        project: &str,
        tv: &ToolVersion,
        pin: &Pin,
        checks: &BundleChecks,
        stamp: Option<&crate::packslip_stamps::Stamp>,
        vendor: Vendor,
    ) -> Result<(Statement, Accepted)> {
        use sha2::{Digest, Sha256};

        // With a stamp in hand the manifest is already named, so the vendor is
        // asked only for withdrawals and its digest pin. Requiring the original
        // release asset here would refuse a stamped mirror that install accepts.
        let (located, vendor_digest) = match stamp {
            Some(stamp) => {
                if stamp.digest.is_none() {
                    bail!(
                        "the stamp for packslip:{project}@{} from {} records no sha256 for {}, so nothing says the manifest is the one that host reviewed",
                        tv.version,
                        stamp.host,
                        stamp.entry.packslip
                    );
                }
                let located = Located {
                    url: stamp.entry.packslip.clone(),
                    digest: None,
                    list_missing: vendor.list_missing(),
                };
                (located, vendor.digest())
            }
            None => {
                let mut located = self.locate_vendor_bundle(project, tv, vendor).await?;
                let digest = located.digest.take();
                (located, digest)
            }
        };
        let text = crate::packslip::fetch_text(&located.url).await?;
        let actual = hex::encode(Sha256::digest(text.as_bytes()));
        for expected in vendor_digest
            .iter()
            .chain(stamp.and_then(|stamp| stamp.digest.as_ref()))
        {
            if &actual != expected {
                bail!(
                    "packslip:{project}@{}: manifest digest differs from signed list",
                    tv.version
                );
            }
        }
        let forge = pin
            .forge(project, tv.lock_platforms.values(), &text)
            .await?;
        let accepted = verify_bundle(&text, pin, forge.as_ref(), checks, &[])?;
        check_list_still_missing(project, &located, accepted.check.as_ref())?;
        let verified = &accepted.verified;
        if (verified.project != project && accepted.check.is_none())
            || verified.version != tv.version
        {
            bail!(
                "packslip:{project}@{}: verified manifest project/version differs from discovery",
                tv.version
            );
        }
        let scheme = verified.scheme.to_string();
        let attested_by = verified.attested_by.to_string();
        let listed = pin.listed_signers();
        let key_fingerprint = pin.key_fingerprint();
        packslip_pins::check(
            project,
            Observed {
                scheme: &scheme,
                key_id: &verified.key_id,
                key_fingerprint: key_fingerprint.as_deref(),
                issuer: verified.issuer.as_deref(),
                attested_by: &attested_by,
                provenance: verified.provenance_linked,
                logged: verified.logged_at.is_some(),
                forge: accepted.check.as_ref(),
                listed: &listed,
            },
        )?;
        let statement: Statement = serde_json::from_slice(&accepted.payload)?;
        Ok((statement, accepted))
    }

    async fn recommendation(
        &self,
        project: &str,
        opts: &PackslipOptions<'_>,
        pin: &Pin,
    ) -> Result<Option<String>> {
        let Some(repo) = Self::repo(project) else {
            return Ok(self
                .release_list(project, pin, opts, &[])
                .await?
                .predicate
                .latest);
        };
        let list = self.github_list(project, &repo, pin, opts, &[]).await?;
        if let Some(latest) = list.as_ref().and_then(|l| l.predicate.latest.as_ref()) {
            return Ok(Some(latest.clone()));
        }
        // The release mirror serves any public repo, unlike the per-tool
        // catalog `versions_host_tool` guards.
        let release = match github::get_release_with_versions_host(&repo, "latest", true).await {
            Ok(release) => release,
            Err(err) if crate::http::error_code(&err) == Some(404) => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(github_recommendation(project, &release, list.as_ref()))
    }

    /// Verification failures propagate; only policy exclusions return a reason.
    async fn candidate_exclusion(
        &self,
        project: &str,
        version: &str,
        opts: &PackslipOptions<'_>,
        pin: &Pin,
        before: Option<jiff::Timestamp>,
        stamps: Option<&crate::packslip_stamps::Stamps>,
    ) -> Result<Option<String>> {
        let request = ToolRequest::new_with_options(
            self.ba.clone(),
            version,
            opts.raw.clone(),
            crate::toolset::ToolSource::Unknown,
        )?;
        let tv = ToolVersion::new(request, version.to_string());
        let stamp = match stamps {
            Some(stamps) => match stamps.stamp(version) {
                Some(stamp) => Some(stamp),
                None => return Ok(Some(stamps.refusal(project, version).to_string())),
            },
            None => None,
        };
        let verified = self
            .verified_for_resolution(project, &tv, pin, opts, stamp)
            .await?;
        let statement: Statement = serde_json::from_str(&verified.statement)?;
        // Parse errors are verification errors, not age-policy exclusions.
        let past_cutoff = !verified_age_allowed(
            verified.logged_at.as_deref(),
            &verified.published_at,
            opts.allow_unlogged(),
            before,
        )?;
        // An installed version is checked against the host too, so that
        // AFTER_CUTOFF returned for it means the cutoff is its only exclusion.
        if past_cutoff && !self.is_installed_version(version) {
            return Ok(Some(AFTER_CUTOFF.into()));
        }
        let artifact = match select_compatible_artifact(
            &statement.predicate.artifacts,
            &opts.host(&Platform::current())?,
            opts.variant().as_deref(),
            opts.raw.get("ignore_requirements") == Some("true"),
        )
        .await
        {
            Ok(artifact) => artifact,
            Err(err) if err.is::<NoHostArtifact>() => return Ok(Some(err.to_string())),
            Err(err) => return Err(err),
        };
        // A required command can only warn, and a warning is not an
        // exclusion, so resolving starts none of them: the manifest names
        // the command, and the config naming the manifest may be untrusted.
        let requirements = crate::packslip_requirements::check_host(artifact).await;
        if !requirements.failures.is_empty() && opts.raw.get("ignore_requirements") != Some("true")
        {
            return Ok(Some(requirements.failures.join("; ")));
        }
        if past_cutoff {
            return Ok(Some(AFTER_CUTOFF.into()));
        }
        Ok(None)
    }

    fn is_installed_version(&self, version: &str) -> bool {
        self.list_installed_versions().iter().any(|v| v == version)
    }

    /// [`Self::verified_release`] for choosing among candidates, reusing a
    /// verification that passed within [`RESOLUTION_VERIFICATION_TTL`] under
    /// the same key. The vendor's signed list is read fresh first: a
    /// withdrawal or a new digest pin is never answered from the cache.
    /// Installing never calls this.
    async fn verified_for_resolution(
        &self,
        project: &str,
        tv: &ToolVersion,
        pin: &Pin,
        opts: &PackslipOptions<'_>,
        stamp: Option<&crate::packslip_stamps::Stamp>,
    ) -> Result<ResolutionVerification> {
        let vendor = self.vendor_entry(project, tv, pin, opts).await?;
        let checks = opts.release_checks(project, &tv.version).await?;
        let key = resolution_verification_key(
            project,
            &tv.version,
            opts,
            &checks,
            stamp,
            &vendor,
            pins_digest()?,
        )?;
        let cache = CacheManagerBuilder::new(
            self.ba
                .cache_path()
                .join("packslip_verified")
                .join(format!("{}.msgpack.z", tv.version)),
        )
        .with_cache_key(key.clone())
        .with_fresh_duration(Some(RESOLUTION_VERIFICATION_TTL))
        .build::<ResolutionVerification>();
        let verify = || async {
            debug!(
                "packslip:{project}@{}: verifying for resolution",
                tv.version
            );
            let (statement, Accepted { verified, .. }) = self
                .verified_vendor_release(project, tv, pin, &checks, stamp, vendor.clone())
                .await?;
            Ok(ResolutionVerification {
                key: key.clone(),
                statement: serde_json::to_string(&statement)?,
                logged_at: verified.logged_at,
                published_at: verified.published_at,
            })
        };
        // The file name holds only a short hash of the key, so the key is
        // compared whole.
        cache
            .get_or_try_init_async_if(verify, |cached| cached.key == key)
            .await
    }

    /// Whether `version` verifies and policy admits it on this host, warning
    /// when it is skipped. A verification failure is an error, not a reason to
    /// try the next candidate.
    async fn admits(
        &self,
        project: &str,
        version: String,
        opts: &PackslipOptions<'_>,
        pin: &Pin,
        before: Option<jiff::Timestamp>,
        stamps: Option<&crate::packslip_stamps::Stamps>,
    ) -> Result<bool> {
        if let Some(reason) = self
            .candidate_exclusion(project, &version, opts, pin, before, stamps)
            .await?
        {
            // A version that minimum_release_age holds back is what the user
            // asked for, not a problem, so it is only debug output.
            if reason == AFTER_CUTOFF {
                debug!("packslip:{project}: skipping {version}: {reason}");
            } else {
                warn!("packslip:{project}: skipping {version}: {reason}");
            }
            return Ok(false);
        }
        Ok(true)
    }

    /// The release `latest` takes: the recommended one, or else the newest, that
    /// policy admits. `before` is the cutoff to apply, and `None` applies none.
    async fn latest_admitted(
        &self,
        config: &Arc<Config>,
        selection_opts: &ToolVersionOptions,
        before: Option<jiff::Timestamp>,
        refresh: bool,
    ) -> Result<Option<String>> {
        if Settings::get().offline() {
            // Policy lives on the network — the vendor's list, every stamper's,
            // and the manifest itself — so offline there is nothing to consult
            // and nothing to recommend. Take the newest the cache knows of;
            // installing it will recheck policy, or fail for want of a network.
            let versions = self
                .list_remote_versions_with_info_with_selection_options(
                    config,
                    selection_opts,
                    refresh,
                )
                .await?;
            let candidates = latest_candidates(
                versions,
                None,
                self.include_prereleases(selection_opts),
                self.version_order(selection_opts)?,
            );
            return Ok(candidates.into_iter().next());
        }
        // Read policy directly: the vendor's listing may come from the cache,
        // but new yanks, changed stampers, or a missing previously accepted
        // signed list must not be hidden by it.
        let project = self.project()?;
        // Policy reads the options as written; the listing methods take
        // them as stored.
        let literal_opts = selection_opts.literal();
        let opts = PackslipOptions::new(&literal_opts);
        let pin = pin(&project, &opts)?;
        let recommendation = self.recommendation(&project, &opts, &pin).await?;
        let VendorReleases {
            versions,
            withdrawn,
        } = self.vendor_releases(&literal_opts, refresh).await?;
        // What the registry does not let this backend serve (above its
        // `max_version`) is not a candidate, nor a recommendation worth
        // warning about.
        let versions = self.retain_registry_served_versions(versions);
        let recommendation = recommendation.filter(|v| self.registry_serves_version(v));
        let stamps = crate::packslip_stamps::fetch(&project, &literal_opts).await?;
        let skip_reason = recommendation
            .as_deref()
            .map(|preferred| recommendation_skip_reason(preferred, &versions, &withdrawn));
        // The listing's dates drop what is plainly too new without verifying
        // it, as for a prefix: a release the cutoff rules out anyway must not
        // fail the resolution with a bad signature. `admits` checks the logged
        // time of what is left.
        let (versions, held_back) = match before {
            Some(before) => split_by_listing_date(versions, before),
            None => (versions, Vec::new()),
        };
        for version in &held_back {
            debug!("packslip:{project}: skipping {version}: {LISTED_AFTER_CUTOFF}");
        }
        let candidates = latest_candidates(
            versions,
            recommendation.as_deref(),
            self.include_prereleases(selection_opts),
            self.version_order(selection_opts)?,
        );
        if let Some(preferred) = &recommendation
            && let Some(reason) = skip_reason
            && !held_back.contains(preferred)
            && !candidates.iter().any(|v| v == preferred)
        {
            // Once per run: installing resolves `latest` more than once.
            warn_once!("packslip:{project}: skipping recommended {preferred}: {reason}");
        }
        let stamps = stamps.as_ref();
        first_eligible(candidates, |version| {
            self.admits(&project, version, &opts, &pin, before, stamps)
        })
        .await
    }

    /// The listed versions matching `query`, oldest first, without the ones
    /// the listing dates after `before`. None of them has been verified.
    async fn matches_in_listing(
        &self,
        config: &Arc<Config>,
        query: &str,
        selection_opts: &ToolVersionOptions,
        before: Option<jiff::Timestamp>,
        refresh: bool,
    ) -> Result<Vec<String>> {
        let versions = self
            .list_remote_versions_with_info_with_selection_options(config, selection_opts, refresh)
            .await?;
        // The listing's dates drop what is plainly too new without verifying
        // it; `admitted_matches` checks the logged time of what is left.
        let versions = match before {
            Some(before) => VersionInfo::filter_by_date(versions, before),
            None => versions,
        };
        let versions = versions.into_iter().map(|v| v.version).collect();
        let filter = !self.include_prereleases(selection_opts);
        let versions = self.fuzzy_match_filter(versions, query, filter);
        Ok(self.version_order(selection_opts)?.order(versions))
    }

    /// `versions`, the oldest-first matches for `query`, ending at the newest
    /// one policy admits. `before` is the cutoff to apply, and `None` applies
    /// none.
    async fn admitted_matches(
        &self,
        query: &str,
        mut versions: Vec<String>,
        selection_opts: &ToolVersionOptions,
        before: Option<jiff::Timestamp>,
    ) -> Result<Vec<String>> {
        // No match and an exact version need no pin built or stamps fetched
        // to be left alone. Offline, policy cannot be read, as for `latest`.
        if ends_at_exact(&mut versions, query) {
            return Ok(versions);
        }
        if versions.is_empty() || Settings::get().offline() {
            return Ok(versions);
        }
        let project = self.project()?;
        let literal_opts = selection_opts.literal();
        let opts = PackslipOptions::new(&literal_opts);
        let pin = pin(&project, &opts)?;
        let stamps = crate::packslip_stamps::fetch(&project, &literal_opts).await?;
        let stamps = stamps.as_ref();
        eligible_matches(&project, query, versions, |version| {
            self.admits(&project, version, &opts, &pin, before, stamps)
        })
        .await
    }

    async fn policy_versions(
        &self,
        raw_opts: &ToolVersionOptions,
        refresh: bool,
    ) -> Result<Vec<VersionInfo>> {
        let mut versions = self.vendor_versions(raw_opts, refresh).await?;
        // Only what a trusted stamper lists is released, as far as mise is
        // concerned; the rest is not offered.
        let project = self.project()?;
        if let Some(stamps) = crate::packslip_stamps::fetch(&project, raw_opts).await? {
            let before = versions.len();
            versions.retain(|v| stamps.allows(&v.version));
            debug!(
                "packslip:{project}: {} of {before} version(s) carry a stamp",
                versions.len()
            );
        }
        Ok(versions)
    }

    /// Put every executable the packslip names into the install's bin dir
    /// under the name it should have on PATH.
    fn link_bins(tv: &ToolVersion, artifact: &Artifact) -> Result<()> {
        if artifact.bin.is_empty() {
            return Ok(());
        }
        let install_path = tv.install_path();
        let bins_dir = install_path.join(MISE_BINS_DIR);
        file::create_dir_all(&bins_dir)?;
        for bin in &artifact.bin {
            if !file::is_plain_file_name(&bin.name) {
                bail!(
                    "the packslip names an executable {:?}, which is not a plain file name",
                    bin.name
                );
            }
            let Some(src) = locate_in_install(&install_path, &bin.path) else {
                bail!(
                    "the packslip lists executable {} in {}, but the archive holds no such file",
                    bin.path,
                    artifact.name
                );
            };
            file::make_executable(&src)?;
            let dst = bin_link_path(&bins_dir, &bin.name);
            if dst.exists() || dst.is_symlink() {
                file::remove_all(&dst)?;
            }
            super::mise_bins::link(&src, &dst)?;
        }
        Ok(())
    }

    /// Every version the vendor published, before stamps are applied.
    async fn vendor_versions(
        &self,
        raw_opts: &ToolVersionOptions,
        refresh: bool,
    ) -> Result<Vec<VersionInfo>> {
        Ok(self.vendor_releases(raw_opts, refresh).await?.versions)
    }

    /// [`Self::vendor_versions`], and the versions the vendor's signed list
    /// withdrew, for a caller that says why a version is not among them.
    async fn vendor_releases(
        &self,
        raw_opts: &ToolVersionOptions,
        refresh: bool,
    ) -> Result<VendorReleases> {
        let project = self.project()?;
        let opts = PackslipOptions::new(raw_opts);
        let pin = pin(&project, &opts)?;
        let mut withdrawn = Vec::new();
        if let Some(repo) = Self::repo(&project) {
            let mut versions = self.vendor_listing(&project, &repo, refresh).await?;
            // The repository's own signed list, when it keeps one, is the
            // last word on what it names: a withdrawn release goes, and a
            // release whose tag names no version is added.
            if let Some(list) = self.github_list(&project, &repo, &pin, &opts, &[]).await? {
                for entry in &list.predicate.releases {
                    if entry.is_yanked() {
                        versions.retain(|v| v.version != entry.version);
                        withdrawn.push(entry.version.clone());
                    } else if !versions.iter().any(|v| v.version == entry.version)
                        && let Some(info) = version_info(
                            Some(entry.version.clone()),
                            Some(entry.published_at.clone()),
                            None,
                        )
                    {
                        versions.push(info);
                    }
                }
            }
            return Ok(VendorReleases {
                versions,
                withdrawn,
            });
        }
        let list = self.release_list(&project, &pin, &opts, &[]).await?;
        let releases = &list.predicate.releases;
        withdrawn.extend(
            releases
                .iter()
                .filter(|r| r.is_yanked())
                .map(|r| r.version.clone()),
        );
        let mut versions: Vec<VersionInfo> = releases
            .iter()
            .filter(|r| !r.is_yanked())
            .filter_map(|r| {
                version_info(Some(r.version.clone()), Some(r.published_at.clone()), None)
            })
            .collect();
        versions.reverse();
        Ok(VendorReleases {
            versions,
            withdrawn,
        })
    }
}

/// What a vendor has published: its versions, oldest first, without the ones
/// its signed list withdrew, which are named apart.
struct VendorReleases {
    versions: Vec<VersionInfo>,
    withdrawn: Vec<String>,
}

/// Verified signer evidence whose pin is committed only after installation.
pub(crate) struct PendingPin {
    project: String,
    scheme: String,
    key_id: String,
    key_fingerprint: Option<String>,
    issuer: Option<String>,
    attested_by: String,
    provenance: bool,
    logged: bool,
    forge: Option<Check>,
    listed: Vec<String>,
}

impl PendingPin {
    pub(crate) fn record(self) -> Result<()> {
        packslip_pins::record(
            &self.project,
            Observed {
                scheme: &self.scheme,
                key_id: &self.key_id,
                key_fingerprint: self.key_fingerprint.as_deref(),
                issuer: self.issuer.as_deref(),
                attested_by: &self.attested_by,
                provenance: self.provenance,
                logged: self.logged,
                forge: self.forge.as_ref(),
                listed: &self.listed,
            },
        )?;
        Ok(())
    }
}

impl PackslipBackend {
    fn verify_skills(
        &self,
        tv: &ToolVersion,
        statement: &Statement,
        artifact: Option<&Artifact>,
    ) -> Result<()> {
        match crate::packslip::verify_required_skills(statement, tv, artifact) {
            Ok(true) => crate::packslip::clear_skills_incomplete(&tv.install_path()),
            // Still marked incomplete, so the next install fetches them.
            Ok(false) => Ok(()),
            Err(err) => {
                crate::packslip::mark_skills_incomplete(&tv.install_path())?;
                if let Some(skill) = crate::packslip::required_missing_skills(
                    statement,
                    &tv.install_path(),
                    &tv.ba().to_string(),
                    &tv.version,
                    artifact,
                )
                .iter()
                .find(|skill| {
                    !crate::packslip::can_repair_missing_skill(statement, &skill.name, artifact)
                }) {
                    bail!(
                        "{}: declared archive skill {} is missing; run `mise install --force {}` to reinstall the artifact",
                        tv.style(),
                        skill.name,
                        tv.request
                    );
                }
                Err(err)
            }
        }
    }

    pub(crate) async fn install_payload(
        &self,
        ctx: &InstallContext,
        mut tv: ToolVersion,
        vfox_plugin: bool,
    ) -> Result<(ToolVersion, PendingPin)> {
        let project = self.project()?;
        let raw_opts = tv.request.options().literal();
        let opts = PackslipOptions::new(&raw_opts);
        let pin = pin(&project, &opts)?;
        let checks = opts.release_checks(&project, &tv.version).await?;

        // A stamp first, when the settings ask for one: it says this exact
        // manifest is admitted, and points at it. Then the manifest: nothing
        // else is downloaded until it verifies.
        let stamp = match crate::packslip_stamps::fetch(&project, &raw_opts).await? {
            Some(stamps) => Some(
                stamps
                    .stamp(&tv.version)
                    .ok_or_else(|| stamps.refusal(&project, &tv.version))?
                    .clone(),
            ),
            None => None,
        };
        // The vendor stays authoritative for withdrawals and digest pins even
        // when a stamper supplies a mirror URL. What the vendor's list cannot
        // speak to is whether the original release asset is still on GitHub,
        // and a stamp already names the manifest and its digest — so mise asks
        // the signed list here rather than `locate_bundle`, and a deleted asset
        // does not veto a release the vendor never withdrew.
        let (located, vendor_digest) = match &stamp {
            Some(stamp) => {
                debug!(
                    "{}: stamped by {}, manifest at {}",
                    tv.style(),
                    stamp.host,
                    stamp.entry.packslip
                );
                // A stamp says a host reviewed this manifest, and the digest is
                // the whole of what ties the claim to a file. Without one the
                // stamp admits a URL, and any later manifest the vendor signs
                // for this version can stand at it in place of the reviewed
                // one — so refuse rather than call that a review.
                let Some(digest) = stamp.digest.clone() else {
                    bail!(
                        "the stamp for packslip:{project}@{} from {} records no sha256 for {}, so nothing says the manifest is the one that host reviewed",
                        tv.version,
                        stamp.host,
                        stamp.entry.packslip
                    );
                };
                let vendor = self.vendor_entry(&project, &tv, &pin, &opts).await?;
                (
                    Located {
                        url: stamp.entry.packslip.clone(),
                        digest: Some(digest),
                        list_missing: vendor.list_missing(),
                    },
                    vendor.digest(),
                )
            }
            // Without a stamp the located bundle is the vendor's own, so its
            // digest is already the one checked below.
            None => (self.locate_bundle(&project, &tv, &pin, &opts).await?, None),
        };
        let bundle_path = tv.download_path().join(bundle_name(&project));
        file::create_dir_all(tv.download_path())?;
        ctx.pr.set_message("download packslip".into());
        crate::packslip::download_file(
            &located.url,
            &bundle_path,
            None,
            Some(ctx.pr.as_ref()),
            Some(crate::packslip::MAX_MANIFEST_BYTES),
        )
        .await?;
        let pinned: Vec<&String> = located.digest.iter().chain(vendor_digest.iter()).collect();
        if !pinned.is_empty() {
            let (actual, _) = packslip::digest_file(&bundle_path)?;
            for expected in pinned {
                if &actual != expected {
                    bail!(
                        "the packslip at {} is not the one the signed release list points at (sha256 {actual}, list says {expected})",
                        located.url
                    );
                }
            }
        }
        let bundle = file::read_to_string(&bundle_path)?;
        ctx.pr.set_message("verify packslip".into());
        // The repository IDs this project is held to: this machine's pin and
        // every platform's lock entry, which all speak for the one release.
        let forge = pin
            .forge(&project, tv.lock_platforms.values(), &bundle)
            .await?;
        let accepted = verify_bundle(&bundle, &pin, forge.as_ref(), &checks, &[])
            .wrap_err_with(|| format!("verifying the packslip of {}", tv.style()))?;
        let statement: Statement = serde_json::from_slice(&accepted.payload)?;
        accepted.check_project(&project)?;
        let check = accepted.check.as_ref();
        check_list_still_missing(&project, &located, check)?;
        let verified = &accepted.verified;
        if verified.version != tv.version {
            bail!(
                "the packslip says version {}, not {}; the release's tag and its manifest disagree",
                verified.version,
                tv.version
            );
        }
        debug!(
            "{}: packslip signed by {} ({}){}",
            tv.style(),
            verified.key_id,
            verified.scheme,
            verified
                .logged_at
                .as_deref()
                .map(|t| format!(", logged {t}"))
                .unwrap_or_default()
        );
        // Release age governs selection, and this release was already selected:
        // either a committed lockfile recorded it, or the request named it
        // outright. Keep the cutoff in InstallContext for package-manager
        // transitive dependencies while making the top-level Packslip artifact
        // installable during its cooling window.
        let before = if selection_already_made(&tv) {
            None
        } else {
            crate::install_before::resolve_before_date_for_tool(
                &self.ba,
                tv.before_date.or(ctx.before_date),
                raw_opts.minimum_release_age(),
            )?
        };
        check_verified_age(
            verified.logged_at.as_deref(),
            &verified.published_at,
            opts.allow_unlogged(),
            before,
        )?;

        // Who signed, against what this machine accepted before, and then
        // against what the project committed to in its lockfile.
        let scheme = verified.scheme.to_string();
        let attested_by = verified.attested_by.to_string();
        // Nothing is recorded until the release is accepted in full, so a
        // refused install leaves no pin behind.
        let listed = pin.listed_signers();
        let key_fingerprint = pin.key_fingerprint();
        let observed = Observed {
            scheme: &scheme,
            key_id: &verified.key_id,
            key_fingerprint: key_fingerprint.as_deref(),
            issuer: verified.issuer.as_deref(),
            attested_by: &attested_by,
            provenance: verified.provenance_linked,
            logged: verified.logged_at.is_some(),
            forge: check,
            listed: &listed,
        };
        packslip_pins::check(&project, observed)?;
        let signer = format!(
            "{scheme}:{}",
            packslip_pins::signer_of(&scheme, &verified.key_id)
        );
        let platform_key = self.get_platform_key();
        // The signer describes the release, so every platform's lock entry
        // speaks for it, not only this host's. After a rename it is the same
        // workflow of the same repository, by the forge check against the
        // entry's own repository ID, under the repository's new name.
        for info in tv.lock_platforms.values() {
            if let Some(locked) = &info.signer
                && !packslip_forge::lock_signer_continues(info, &signer, check)
            {
                bail!(
                    "mise.lock says {} signed {}, but this release is signed by {signer}; remove the entry from mise.lock to accept the new signer",
                    locked,
                    tv.style()
                );
            }
            if info.attested_by.is_none()
                && info.signer.is_some()
                && verified.attested_by == packslip::Attestor::Repackager
            {
                bail!(
                    "mise.lock says the vendor's own packslip was accepted for {}, but this release is a repackager's; remove the entry from mise.lock to accept that",
                    tv.style()
                );
            }
        }

        // A lockfile pins the exact artifact. Without one, choose the best
        // compatible artifact for this host, including the glibc fallback.
        let artifact =
            match select_locked_artifact(&statement, tv.lock_platforms.get(&platform_key)) {
                Some(artifact) => artifact,
                None => select_compatible_artifact(
                    &statement.predicate.artifacts,
                    &opts.host(&Platform::current())?,
                    opts.variant().as_deref(),
                    raw_opts.get("ignore_requirements") == Some("true"),
                )
                .await
                .map_err(install_artifact_error)?,
            }
            .clone();
        if vfox_plugin {
            crate::plugins::packslip::validate_artifact(&artifact)?;
        }
        let mut commands = BTreeMap::new();
        if let Some(req) = &artifact.requires {
            for bin in &req.bin {
                // Spawnable, not merely present: the probe below runs the
                // path with `--version`, so a shebang-only script or a `.ps1`
                // would be chosen and then fail to start.
                if let Some(path) = ctx.ts.which_bin_spawnable(&ctx.config, &bin.name).await {
                    commands.insert(bin.name.clone(), path);
                }
            }
        }
        crate::packslip_requirements::check(&artifact, &commands)
            .await
            .enforce(raw_opts.get("ignore_requirements") == Some("true"))?;
        let Some(url) = artifact.url.clone() else {
            bail!("the packslip gives no download URL for {}", artifact.name);
        };
        if !file::is_plain_file_name(&artifact.name) {
            bail!(
                "the packslip names an artifact {:?}, which is not a plain file name",
                artifact.name
            );
        }
        let file_path = tv.download_path().join(&artifact.name);
        ctx.pr.next_operation();
        ctx.pr.set_message(format!("download {}", artifact.name));
        // The signed digest names the artifact, so a copy kept earlier can stand in
        // for the download; `verify_bundle` below still checks the result.
        let signed = statement
            .digest_of(&artifact.name)
            .map(|sha256| format!("sha256:{sha256}"));
        crate::packslip::download_file(
            &url,
            &file_path,
            signed.as_deref(),
            Some(ctx.pr.as_ref()),
            None,
        )
        .await?;

        // The signed digest and size first, then what the lockfile remembers:
        // a lock entry written from an earlier packslip keeps its checksum and
        // is compared, so a newly signed manifest cannot quietly replace what
        // the project committed to. A fresh entry records the signed sha256.
        ctx.pr.next_operation();
        ctx.pr.set_message(format!("verify {}", artifact.name));
        verify_bundle(&bundle, &pin, forge.as_ref(), &checks, &[&file_path])
            .wrap_err_with(|| format!("verifying {} against its packslip", artifact.name))?;
        {
            let info = tv.lock_platforms.entry(platform_key).or_default();
            info.url = Some(url);
            if info.checksum.is_none()
                && let Some(sha256) = statement.digest_of(&artifact.name)
            {
                info.checksum = Some(format!("sha256:{sha256}"));
            }
            // Set for a repackager's document and cleared for the vendor's,
            // so the lockfile ratchets up the way the pin does.
            info.attested_by = (verified.attested_by == packslip::Attestor::Repackager)
                .then(|| "repackager".to_string());
            packslip_forge::lock_record(info, signer, check);
        }
        self.verify_checksum(ctx, &mut tv, &file_path)?;

        // Unpack as the manifest describes the file, not as its name suggests.
        ctx.pr.next_operation();
        // A bare executable, compressed or not, lands at the path its bin
        // entry names: the artifact's own name minus any compression suffix.
        let bare_bin = artifact
            .format
            .as_deref()
            .is_some_and(is_bare_format)
            .then(|| artifact.bin.first())
            .flatten()
            .map(|bin| bin.path.as_str());
        let install_opts =
            install_options(tv.request.options(), artifact.format.as_deref(), bare_bin)?;
        // The statement names every executable by path, so nothing here may
        // rename one: a tidied platform suffix would put the file somewhere the
        // statement does not point, and `link_bins` would not find it.
        if vfox_plugin {
            crate::plugins::packslip::validate_archive(&file_path)?;
        }
        install_artifact(
            &tv,
            &file_path,
            &install_opts,
            ArchiveLayout::Declared,
            Some(ctx.pr.as_ref()),
        )?;
        if vfox_plugin {
            crate::plugins::packslip::validate_layout(&tv.install_path())?;
        }
        Self::link_bins(&tv, &artifact)?;
        file::write(
            tv.install_path().join(STATEMENT_FILE),
            serde_json::to_vec_pretty(&statement)?,
        )?;
        file::write(
            tv.install_path().join(SELECTED_ARTIFACT_FILE),
            artifact.name.as_bytes(),
        )?;
        file::write(
            tv.install_path().join(INSTANCE_FILE),
            mise_util::hash::hash_sha256_to_str(&format!(
                "{:?}{}",
                std::time::SystemTime::now(),
                std::process::id()
            )),
        )?;
        // Completions and CLI specs the vendor keeps outside the artifact.
        if !vfox_plugin {
            crate::packslip::fetch_files(
                &tv,
                &statement,
                Some(&accepted.payload),
                Some(&artifact),
                ctx.pr.as_ref(),
            )
            .await?;
            crate::packslip::install_man_pages(&tv.install_path(), &statement, Some(&artifact))?;
        }
        if let Some(check) = check {
            packslip_forge::warn_if_renamed(check).await;
        }
        Ok((
            tv,
            PendingPin {
                project,
                scheme: observed.scheme.to_owned(),
                key_id: observed.key_id.to_owned(),
                key_fingerprint: observed.key_fingerprint.map(str::to_owned),
                issuer: observed.issuer.map(str::to_owned),
                attested_by: observed.attested_by.to_owned(),
                provenance: observed.provenance,
                logged: observed.logged,
                forge: observed.forge.cloned(),
                listed,
            },
        ))
    }

    /// Run `fut` on a helper thread, so lock unpacking can wait from an
    /// async caller without nesting runtimes.
    fn on_runtime<T, F>(fut: F) -> Result<T>
    where
        T: Send + 'static,
        F: std::future::Future<Output = Result<T>> + Send + 'static,
    {
        // A task-local does not reach the new thread: carry the safe-mode
        // tool scope of the caller over, so the requests keep its credentials.
        // Boxed, as each move of a large future costs its size again on the
        // 2 MiB stack of the thread in a debug build, which overflowed.
        let fut = mise_util::untrusted_hosts::inherit_trusted_scope(Box::pin(fut));
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(fut)
        })
        .join()
        .map_err(|_| err!("packslip lookup panicked"))?
    }

    /// The verified release and the artifact `target` installs, as
    /// [`Self::resolve_lock_info`] and a locked install choose them.
    fn release_for_target(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<TargetRelease> {
        let backend = Self::from_arg((*self.ba).clone());
        let tv = tv.clone();
        let target = target.clone();
        Self::on_runtime(async move { backend.verified_artifact_for_target(&tv, &target).await })
    }

    async fn verified_artifact_for_target(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<TargetRelease> {
        let project = self.project()?;
        let raw_opts = tv.request.options().literal();
        let opts = PackslipOptions::new(&raw_opts);
        let pin = pin(&project, &opts)?;
        let stamps = crate::packslip_stamps::fetch(&project, &raw_opts).await?;
        let stamp = match stamps.as_ref() {
            Some(stamps) => Some(
                stamps
                    .stamp(&tv.version)
                    .ok_or_else(|| stamps.refusal(&project, &tv.version))?,
            ),
            None => None,
        };
        let (statement, accepted) = self
            .verified_release(&project, tv, &pin, &opts, stamp)
            .await?;
        let artifact =
            match select_locked_artifact(&statement, tv.lock_platforms.get(&target.to_key())) {
                Some(artifact) => artifact.clone(),
                None => {
                    let host = opts.host(&target.platform)?;
                    let selected = if target.is_current() {
                        select_compatible_artifact(
                            &statement.predicate.artifacts,
                            &host,
                            opts.variant().as_deref(),
                            raw_opts.get("ignore_requirements") == Some("true"),
                        )
                        .await?
                    } else {
                        select_artifact(
                            &statement.predicate.artifacts,
                            &host,
                            opts.variant().as_deref(),
                        )?
                    };
                    selected.clone()
                }
            };
        Ok(TargetRelease {
            statement,
            payload: accepted.payload,
            artifact,
        })
    }

    /// Name the download as an install does: by the artifact the statement
    /// selected, which can differ from the last part of the recorded URL.
    fn named_artifact(path: &Path, name: &str, dest: &Path) -> Result<PathBuf> {
        if !file::is_plain_file_name(name) {
            bail!("the packslip names an artifact {name:?}, which is not a plain file name");
        }
        let current = path.file_name().unwrap_or_default().to_string_lossy();
        if current == name {
            return Ok(path.to_path_buf());
        }
        // In a directory of its own: the name may be the unpack destination's.
        let dir = dest.parent().unwrap_or(dest).join("named-artifact");
        file::create_dir_all(&dir)?;
        let named = dir.join(name);
        file::copy(path, &named)?;
        Ok(named)
    }

    fn fetch_install_resources(tv: &ToolVersion, release: &TargetRelease) -> Result<()> {
        let fetched = tv.clone();
        let release_owned = release.clone();
        let complete = Self::on_runtime(async move {
            let pr = crate::ui::progress_report::QuietReport::new();
            crate::packslip::fetch_files_complete(
                &fetched,
                &release_owned.statement,
                &release_owned.payload,
                Some(&release_owned.artifact),
                &pr,
            )
            .await
        })?;
        if !complete {
            bail!(
                "a completion, skill or man page was not fetched, or came from a fallback source"
            );
        }
        crate::packslip::install_man_pages(
            &tv.install_path(),
            &release.statement,
            Some(&release.artifact),
        )
    }
}

#[async_trait]
impl Backend for PackslipBackend {
    fn option_spec(&self) -> Option<crate::backend::OptionSpec> {
        Some(crate::backend::OptionSpec::new(&["tool_packslip_options"]))
    }

    fn get_type(&self) -> BackendType {
        BackendType::Packslip
    }

    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    async fn security_info(&self) -> Vec<SecurityFeature> {
        vec![SecurityFeature::Packslip]
    }

    /// A packslip version is semver, and the specification ranks releases
    /// by semver precedence, never by the order a release list gives.
    fn version_order(&self, _opts: &ToolVersionOptions) -> Result<VersionOrder> {
        Ok(VersionOrder::Semver)
    }

    fn remote_version_listing_tool_option_keys(&self) -> &'static [&'static str] {
        &[
            "pubkey",
            "identity",
            "identity_prefix",
            "list_identity_prefix",
            "issuer",
            "workflow",
            "environment",
            "allow_unlogged",
            "trusted_root",
            "trust",
        ]
    }

    /// `list_identity_prefix` only changes who may have signed the release index.
    /// Installing a concrete version never reads it.
    fn identity_ignored_options(&self) -> &'static [&'static str] {
        &["list_identity_prefix"]
    }

    async fn _list_remote_versions(&self, config: &Arc<Config>) -> Result<Vec<VersionInfo>> {
        let opts = config
            .get_tool_opts_with_overrides(&self.ba)
            .await?
            .literal();
        self.policy_versions(&opts, false).await
    }

    async fn list_remote_versions_with_info_and_options(
        &self,
        config: &Arc<Config>,
        listing_opts: &ToolVersionOptions,
        selection_opts: &ToolVersionOptions,
        refresh: bool,
        has_local_version_listing_override: bool,
    ) -> Result<Vec<VersionInfo>> {
        // A cached accepted-version set cannot reflect changed stamper trust,
        // new withdrawals, expired lists, or a list that disappeared, so online
        // this always rereads policy. Offline that reading cannot happen at all
        // — it means asking GitHub and every stamper — so the cache is all there
        // is, and it is served the way every other backend serves it. Installing
        // rechecks regardless.
        let cache = self
            .remote_version_cache_for(config, listing_opts, has_local_version_listing_override)
            .await?;
        let mut cache = cache.lock().await;
        let versions = if Settings::get().offline() {
            crate::backend::cached_remote_versions_offline(&self.ba, &cache)
        } else {
            // Written back so that a later offline command has something to
            // serve. Like the shared path, the cache holds the prerelease
            // superset and the filter below is applied on the way out.
            let versions = self
                .policy_versions(&selection_opts.literal(), refresh)
                .await?;
            if versions.is_empty() {
                cache.clear()?;
            } else if let Err(err) = cache.write(&versions) {
                debug!(
                    "could not cache the accepted versions of {}: {err:#}",
                    self.ba
                );
            }
            versions
        };
        Ok(crate::backend::filter_cached_prereleases(
            versions,
            self.include_prereleases(selection_opts),
        ))
    }

    async fn latest_version_with_selection_options(
        &self,
        config: &Arc<Config>,
        query: Option<String>,
        selection_opts: &ToolVersionOptions,
        before_date: Option<jiff::Timestamp>,
        refresh: bool,
    ) -> Result<Option<String>> {
        let before =
            crate::backend::effective_latest_before_date(self, selection_opts, before_date)?;
        let query = query.as_deref().unwrap_or("latest");
        if query != "latest" {
            return self
                .latest_version_for_query_with_selection_options(
                    config,
                    query,
                    selection_opts,
                    before,
                    refresh,
                )
                .await;
        }
        self.latest_admitted(config, selection_opts, before, refresh)
            .await
    }

    /// The shared lookup passes on no cutoff, which the methods here read as
    /// "use the configured one", so a lookup with none at all has its own path.
    async fn latest_version_unfiltered_with_selection_options(
        &self,
        config: &Arc<Config>,
        query: Option<String>,
        selection_opts: &ToolVersionOptions,
    ) -> Result<Option<String>> {
        let query = query.as_deref().unwrap_or("latest");
        if query == "latest" {
            return self
                .latest_admitted(config, selection_opts, None, false)
                .await;
        }
        let matches = self
            .matches_in_listing(config, query, selection_opts, None, false)
            .await?;
        // An exact version comes last too, so the last match is the answer.
        Ok(self
            .admitted_matches(query, matches, selection_opts, None)
            .await?
            .pop())
    }

    /// The matches for a request such as `1` or `1.2`, oldest first. Every
    /// caller takes the last one, so it has to be one installing accepts:
    /// the newest matches are walked the way `latest` walks its candidates,
    /// and the ones whose manifest policy refuses here (the release-age
    /// cutoff by its logged time, a missing stamp, no artifact or an unmet
    /// requirement on this host) are dropped, rather than handed to install
    /// to refuse. An exact version is left alone: it names its release, and
    /// install says why that release is refused.
    async fn list_versions_matching_with_selection_options(
        &self,
        config: &Arc<Config>,
        query: &str,
        selection_opts: &ToolVersionOptions,
        before_date: Option<jiff::Timestamp>,
        refresh: bool,
    ) -> Result<Vec<String>> {
        let mut matches = self
            .matches_in_listing(config, query, selection_opts, before_date, refresh)
            .await?;
        let before =
            crate::backend::effective_latest_before_date(self, selection_opts, before_date)?;
        // A caller that passes no cutoff still finds an exact version the
        // configured one hides, since a pin is exempt. For any other query the
        // listing's dates have to apply here, before anything is verified.
        if before_date.is_none()
            && let Some(before) = before
            && !matches.is_empty()
            && !ends_at_exact(&mut matches, query)
        {
            matches = self
                .matches_in_listing(config, query, selection_opts, Some(before), false)
                .await?;
            if matches.is_empty() {
                bail!(
                    "every release of packslip:{} matching {query} is newer than minimum_release_age allows ({before})",
                    self.project()?
                );
            }
        }
        self.admitted_matches(query, matches, selection_opts, before)
            .await
    }

    async fn install_operation_count(&self, _tv: &ToolVersion, _ctx: &InstallContext) -> usize {
        4
    }

    async fn is_install_satisfied(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        check_symlink: bool,
    ) -> Result<bool> {
        let install_path = tv.install_path();
        // A postinstall hook can call mise itself. Its tool has already been
        // extracted, but declared skills are verified only after the hook;
        // treating that exact active install as unsatisfied would make the
        // nested invocation wait on this installation's lock.
        if crate::backend::is_active_postinstall_install(tv, &install_path) {
            return Ok(true);
        }
        if !self.is_version_installed(config, tv, check_symlink) {
            return Ok(false);
        }
        if matches!(&tv.request, ToolRequest::System { .. }) {
            return Ok(true);
        }
        let Some(statement) = crate::packslip::statement(&install_path)? else {
            return Ok(true);
        };
        let artifact = selected_artifact(
            &statement,
            &install_path,
            PackslipOptions::new(&tv.request.options().literal())
                .variant()
                .as_deref(),
        );
        Ok(crate::packslip::required_missing_skills(
            &statement,
            &install_path,
            &tv.ba().to_string(),
            &tv.version,
            artifact.as_ref(),
        )
        .is_empty())
    }

    async fn repair_install(&self, ctx: &InstallContext, tv: &ToolVersion) -> Result<bool> {
        let install_path = tv.install_path();
        let Some(statement) = crate::packslip::statement(&install_path)? else {
            return Ok(false);
        };
        let artifact = selected_artifact(
            &statement,
            &install_path,
            PackslipOptions::new(&tv.request.options().literal())
                .variant()
                .as_deref(),
        );
        let skills_incomplete = crate::packslip::skills_incomplete_path(&install_path).is_file();
        let missing = crate::packslip::required_missing_skills(
            &statement,
            &install_path,
            &tv.ba().to_string(),
            &tv.version,
            artifact.as_ref(),
        );
        // The marker records failures from this implementation. Checking the
        // declaration as well repairs older successful installs whose declared
        // skills were never fetched, without replacing their binary.
        if !skills_incomplete && missing.is_empty() {
            return Ok(false);
        }
        let signed = crate::packslip::kept_payload(&install_path)?;
        crate::packslip::fetch_files(
            tv,
            &statement,
            signed.as_deref(),
            artifact.as_ref(),
            ctx.pr.as_ref(),
        )
        .await?;
        // The outage that kept a skill away can have kept a man page away too.
        crate::packslip::install_man_pages(&install_path, &statement, artifact.as_ref())?;
        // The shared install flow runs the configured postinstall hook before
        // `verify_repaired_install`. A hook can provide the last declared
        // skill, so defer this check until after that hook just like a fresh
        // install does.
        Ok(true)
    }

    async fn verify_install(&self, _ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
        let install_path = tv.install_path();
        let Some(statement) = crate::packslip::statement(&install_path)? else {
            return Ok(());
        };
        let artifact = selected_artifact(
            &statement,
            &install_path,
            PackslipOptions::new(&tv.request.options().literal())
                .variant()
                .as_deref(),
        );
        self.verify_skills(tv, &statement, artifact.as_ref())
    }

    async fn verify_repaired_install(&self, _ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
        self.verify_install(_ctx, tv).await
    }

    async fn install_version_(&self, ctx: &InstallContext, tv: ToolVersion) -> Result<ToolVersion> {
        let (tv, pin) = self.install_payload(ctx, tv, false).await?;
        if let Err(error) = pin.record() {
            let _ = file::remove_all(tv.install_path());
            return Err(error);
        }
        Ok(tv)
    }

    /// A packslip install unpacks the artifact the signed statement selected,
    /// links the executables it names, and writes that statement beside them.
    /// Completions, skills and man pages the statement sources from outside
    /// the artifact are fetched the same way an install fetches them.
    fn records_install_tree(&self, _tv: &ToolVersion) -> bool {
        true
    }

    /// A packslip install fetches skills and runs the tool for others by
    /// these settings.
    fn install_tree_settings(&self) -> BTreeMap<String, String> {
        let settings = Settings::get();
        BTreeMap::from([
            ("skills.fetch".into(), settings.skills.fetch.to_string()),
            ("packslip.exec".into(), settings.packslip.exec.to_string()),
        ])
    }

    /// An install whose external resources are not all there, a completion
    /// that could not be fetched, say, or with a skill the tool generated, is
    /// not a baseline: the tree `mise
    /// lock` records needs them, and the next install would differ.
    fn install_tree_complete(&self, tv: &ToolVersion) -> bool {
        let install_path = tv.install_path();
        let Ok(Some(statement)) = crate::packslip::statement(&install_path) else {
            return true;
        };
        let artifact = selected_artifact(
            &statement,
            &install_path,
            PackslipOptions::new(&tv.request.options().literal())
                .variant()
                .as_deref(),
        );
        !install_path.join(crate::packslip::FALLBACK_FILE).exists()
            && crate::packslip::fetched_resources_present(tv, &statement, artifact.as_ref())
            && !crate::packslip::has_exec_generated_skill(
                &install_path,
                &statement,
                artifact.as_ref(),
            )
    }

    fn unpack_artifacts(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
        artifacts: &[PathBuf],
        dest: &Path,
    ) -> Result<()> {
        let Some(artifact) = artifacts.first() else {
            bail!("mise.lock records no artifact");
        };
        if artifacts.len() > 1 {
            bail!("{} records more than one artifact", self.id());
        }
        let release = self.release_for_target(tv, target)?;
        let selected = &release.artifact;
        let mut tv = tv.clone();
        tv.install_path = Some(dest.to_path_buf());
        let file_path = Self::named_artifact(artifact, &selected.name, dest)?;
        for_target(target, || {
            let bare_bin = selected
                .format
                .as_deref()
                .is_some_and(is_bare_format)
                .then(|| selected.bin.first())
                .flatten()
                .map(|bin| bin.path.as_str());
            let install_opts =
                install_options(tv.request.options(), selected.format.as_deref(), bare_bin)?;
            install_artifact(
                &tv,
                &file_path,
                &install_opts,
                ArchiveLayout::Declared,
                None,
            )?;
            Self::link_bins(&tv, selected)?;
            file::write(
                dest.join(STATEMENT_FILE),
                serde_json::to_vec_pretty(&release.statement)?,
            )?;
            file::write(dest.join(SELECTED_ARTIFACT_FILE), selected.name.as_bytes())?;
            jdx_err::Ok(())
        })?;
        Self::fetch_install_resources(&tv, &release)
    }

    fn artifact_formats(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
        artifacts: &[PathBuf],
    ) -> Vec<file::ExtractionFormat> {
        let named = artifacts.first().and_then(|path| {
            self.release_for_target(tv, target)
                .ok()
                .map(|release| (path.clone(), release.artifact))
        });
        for_target(target, || {
            artifacts
                .iter()
                .map(|path| {
                    if let Some((first, artifact)) = &named
                        && first == path
                        && let Some(format) = artifact
                            .format
                            .as_deref()
                            .and_then(file::ExtractionFormat::from_ext)
                    {
                        return format;
                    }
                    file::ExtractionFormat::from_file_name(
                        &path.file_name().unwrap_or_default().to_string_lossy(),
                    )
                })
                .collect()
        })
    }

    fn digest_listed_tree(
        &self,
        dest: &Path,
        lists: &[mise_archive_list::ArchiveList],
        rule: crate::install_tree::Rule,
    ) -> Result<String> {
        crate::install_tree::digest_listed_with_local_files(dest, lists, rule)
    }

    async fn resolve_lock_info(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        let project = self.project()?;
        let raw_opts = tv.request.options().literal();
        let opts = PackslipOptions::new(&raw_opts);
        let pin = pin(&project, &opts)?;
        let stamps = crate::packslip_stamps::fetch(&project, &raw_opts).await?;
        let stamp = match stamps.as_ref() {
            Some(stamps) => Some(
                stamps
                    .stamp(&tv.version)
                    .ok_or_else(|| stamps.refusal(&project, &tv.version))?,
            ),
            None => None,
        };
        let (
            statement,
            Accepted {
                verified, check, ..
            },
        ) = self
            .verified_release(&project, tv, &pin, &opts, stamp)
            .await?;
        // Locking records the version that resolution already chose, so a
        // selection the cutoff does not govern stays lockable while it cools.
        let before = if selection_already_made(tv) {
            None
        } else {
            crate::install_before::resolve_before_date_for_tool(
                &self.ba,
                tv.before_date,
                raw_opts.minimum_release_age(),
            )?
        };
        check_verified_age(
            verified.logged_at.as_deref(),
            &verified.published_at,
            opts.allow_unlogged(),
            before,
        )?;
        let host = opts.host(&target.platform)?;
        let artifact = if target.is_current() {
            select_compatible_artifact(
                &statement.predicate.artifacts,
                &host,
                opts.variant().as_deref(),
                raw_opts.get("ignore_requirements") == Some("true"),
            )
            .await
        } else {
            select_artifact(
                &statement.predicate.artifacts,
                &host,
                opts.variant().as_deref(),
            )
        }
        .map_err(|err| lock_artifact_error(err, target))?;
        let url = artifact
            .url
            .clone()
            .ok_or_else(|| err!("the packslip gives no download URL for {}", artifact.name))?;
        let scheme = verified.scheme.to_string();
        let mut info = PlatformInfo {
            checksum: statement
                .digest_of(&artifact.name)
                .map(|digest| format!("sha256:{digest}")),
            size: Some(artifact.size),
            url: Some(url),
            attested_by: (verified.attested_by == packslip::Attestor::Repackager)
                .then(|| "repackager".to_string()),
            ..Default::default()
        };
        // A fresh entry: lock generation carries the IDs an entry for the same
        // signer recorded forward when this resolution checked none.
        let signer = format!(
            "{scheme}:{}",
            packslip_pins::signer_of(&scheme, &verified.key_id)
        );
        packslip_forge::lock_record(&mut info, signer, check.as_ref());
        Ok(info)
    }

    /// `variant`, `libc` and `ignore_requirements` can decide which artifact is
    /// downloaded, so distinct choices need distinct lock entries. `trust` is
    /// kept so an install from the lock does not quietly relax to the vendor.
    fn resolve_lockfile_options(
        &self,
        request: &ToolRequest,
        _target: &PlatformTarget,
    ) -> Result<BTreeMap<String, String>> {
        let raw_opts = request.options().literal();
        let opts = PackslipOptions::new(&raw_opts);
        let mut options = BTreeMap::new();
        if let Some(variant) = opts.variant() {
            options.insert("variant".to_string(), variant);
        }
        if let Some(libc) = opts.libc()? {
            options.insert("libc".to_string(), libc.to_string());
        }
        if raw_opts.get("ignore_requirements") == Some("true") {
            options.insert("ignore_requirements".to_string(), "true".to_string());
        }
        if let Some(trust) = opts.trust() {
            options.insert("trust".to_string(), trust);
        }
        Ok(options)
    }

    async fn list_bin_paths(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Result<Vec<PathBuf>> {
        let install_path = tv.install_path();
        if install_path.join(MISE_BINS_DIR).is_dir() {
            return Ok(vec![tv.runtime_path().join(MISE_BINS_DIR)]);
        }
        let bin = install_path.join("bin");
        if bin.is_dir() {
            return Ok(vec![runtime_path_for_install_path(tv, bin)]);
        }
        Ok(vec![tv.runtime_path()])
    }
}

/// The PATH entry for a canonical Packslip command name, named for the
/// platform the install is laid out for, so `mise lock` on another host
/// names a Windows install's commands as an install on Windows does.
fn bin_link_path(bins_dir: &Path, name: &str) -> PathBuf {
    if crate::backend::static_helpers::unpacks_for_windows() {
        bins_dir.join(format!("{name}.exe"))
    } else {
        bins_dir.join(name)
    }
}

/// The options `install_artifact` unpacks a payload with: the tool's, as stored
/// (escaped, since the helper renders `bin_path` and decodes the rest itself),
/// plus the manifest's `format` and, for a bare executable, its `bin` path,
/// escaped the same way so that they reach the helper as the text they are.
fn install_options(
    stored: ToolVersionOptions,
    format: Option<&str>,
    bare_bin: Option<&str>,
) -> Result<ToolVersionOptions> {
    let mut opts = stored;
    for (key, value) in [("format", format), ("bin", bare_bin)] {
        if let Some(value) = value {
            opts.insert_option(
                key.into(),
                toml::Value::String(crate::tera::escape_template_syntax(value)),
            )
            .map_err(|e| err!(e))?;
        }
    }
    Ok(opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_future_leaves_the_helper_thread_its_stack() {
        const FUTURE: usize = 128 * 1024;
        let left = PackslipBackend::on_runtime(async {
            let state = [0u8; FUTURE];
            tokio::task::yield_now().await;
            std::hint::black_box(&state);
            Ok(stacker::remaining_stack())
        })
        .unwrap();
        // Compared with a thread that does nothing, not even one copy of the future is used.
        let whole = std::thread::spawn(stacker::remaining_stack).join().unwrap();
        if let (Some(whole), Some(left)) = (whole, left) {
            assert!(left + FUTURE > whole, "{left} of {whole} bytes left");
        }
    }

    #[test]
    fn ends_at_exact_ignores_a_leading_v() {
        let mut matches = vec![
            "7.5.0".to_string(),
            "7.6.0".to_string(),
            "7.6.1".to_string(),
        ];
        assert!(ends_at_exact(&mut matches, "v7.6.0"));
        assert_eq!(matches, ["7.5.0", "7.6.0"]);
        let mut matches = vec!["7.6.0".to_string(), "7.6.1".to_string()];
        assert!(!ends_at_exact(&mut matches, "v7"));
    }
    use crate::args::BackendResolution;
    use crate::install_context::InstallContext;
    use crate::toolset::{ToolRequest, ToolSource, Toolset, install_state};
    use crate::ui::progress_report::QuietReport;
    use packslip::model::Bin;
    use sha2::{Digest, Sha256};
    use std::io::{Cursor, Write};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::sync::OnceCell;

    #[test]
    fn install_options_keep_substituted_text_literal() {
        // what config load stores when a template substituted `{{ version }}/bin`
        // into `bin_path`, and `tool{` into `rename_exe`
        let escaped = crate::tera::escape_template_syntax;
        let stored: ToolVersionOptions = toml::from_str(&format!(
            "bin_path = '{}'\nrename_exe = '{}'\n",
            escaped("{{ version }}/bin"),
            escaped("tool{"),
        ))
        .unwrap();
        let opts = install_options(stored.clone(), Some("raw"), Some("bin/{{x}}")).unwrap();
        // the stored options go to `install_artifact` as they are, still escaped,
        // so a render of `bin_path` outputs the substituted text
        assert_eq!(opts.get("bin_path"), stored.get("bin_path"));
        assert_eq!(opts.get("rename_exe"), stored.get("rename_exe"));
        // and the helper's one decoding gives the text, the manifest's included
        let literal = opts.literal();
        assert_eq!(literal.get("rename_exe"), Some("tool{"));
        assert_eq!(literal.get("format"), Some("raw"));
        assert_eq!(literal.get("bin"), Some("bin/{{x}}"));
        let mut tera = crate::tera::get_tera(None);
        let rendered = crate::tera::render_str(
            &mut tera,
            opts.get("bin_path").unwrap(),
            &tera::Context::new(),
        )
        .unwrap();
        assert_eq!(rendered, "{{ version }}/bin");
    }

    #[derive(Debug)]
    struct RetryLifecycleBackend {
        ba: Arc<BackendArg>,
        packslip: PackslipBackend,
        statement: Statement,
        payload_installs: AtomicUsize,
        repairs: AtomicUsize,
    }

    impl RetryLifecycleBackend {
        fn new(ba: Arc<BackendArg>, statement: Statement) -> Self {
            Self {
                packslip: PackslipBackend::from_arg((*ba).clone()),
                ba,
                statement,
                payload_installs: AtomicUsize::new(0),
                repairs: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl Backend for RetryLifecycleBackend {
        fn ba(&self) -> &Arc<BackendArg> {
            &self.ba
        }

        async fn _list_remote_versions(&self, _config: &Arc<Config>) -> Result<Vec<VersionInfo>> {
            Ok(vec![])
        }

        async fn is_install_satisfied(
            &self,
            config: &Arc<Config>,
            tv: &ToolVersion,
            check_symlink: bool,
        ) -> Result<bool> {
            self.packslip
                .is_install_satisfied(config, tv, check_symlink)
                .await
        }

        async fn repair_install(&self, ctx: &InstallContext, tv: &ToolVersion) -> Result<bool> {
            self.repairs.fetch_add(1, Ordering::SeqCst);
            self.packslip.repair_install(ctx, tv).await
        }

        async fn verify_install(&self, ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
            self.packslip.verify_install(ctx, tv).await
        }

        async fn verify_repaired_install(
            &self,
            ctx: &InstallContext,
            tv: &ToolVersion,
        ) -> Result<()> {
            self.packslip.verify_repaired_install(ctx, tv).await
        }

        async fn install_version_(
            &self,
            ctx: &InstallContext,
            tv: ToolVersion,
        ) -> Result<ToolVersion> {
            self.payload_installs.fetch_add(1, Ordering::SeqCst);
            let install_path = tv.install_path();
            file::write(install_path.join("binary"), b"original binary")?;
            file::write(
                install_path.join(STATEMENT_FILE),
                serde_json::to_vec_pretty(&self.statement)?,
            )?;
            file::write(
                install_path.join(SELECTED_ARTIFACT_FILE),
                self.statement.predicate.artifacts[0].name.as_bytes(),
            )?;
            crate::packslip::fetch_files(
                &tv,
                &self.statement,
                None,
                self.statement.predicate.artifacts.first(),
                ctx.pr.as_ref(),
            )
            .await?;
            Ok(tv)
        }
    }

    fn retry_lifecycle_statement(skill_url: &str, skill_digest: &str) -> Statement {
        serde_json::from_value(serde_json::json!({
            "_type": "https://in-toto.io/Statement/v1",
            "subject": [
                {"name": "binary", "digest": {"sha256": "a".repeat(64)}},
                {"name": "skill.zip", "digest": {"sha256": skill_digest}}
            ],
            "predicateType": "https://packslip.dev/release/v1",
            "predicate": {
                "project": "github.com/o/r",
                "version": "1.0.0",
                "published_at": "2026-09-01T00:00:00Z",
                "artifacts": [{
                    "name": "binary",
                    "size": 15,
                    "format": "raw",
                    "bin": ["binary"]
                }],
                "resources": [{
                    "kind": "skill",
                    "name": "retry",
                    "asset": "skill.zip",
                    "url": skill_url
                }],
                "identity": {
                    "scheme": "sigstore-oidc",
                    "key_id": "https://github.com/o/r/.github/workflows/r.yml@refs/tags/v1",
                    "issuer": "https://token.actions.githubusercontent.com"
                }
            }
        }))
        .unwrap()
    }

    fn retry_lifecycle_context(config: Arc<Config>) -> InstallContext {
        InstallContext {
            config,
            ts: Arc::new(Toolset::default()),
            pr: Arc::new(QuietReport::new()),
            force: false,
            dry_run: false,
            explicit_yes: true,
            locked: false,
            verify: false,
            before_date: None,
            keep_unless_replaced: false,
            dependency_override: None,
            named_tool_dirs: Default::default(),
            dependency_context: OnceCell::new(),
        }
    }

    fn retry_lifecycle_skill_archive() -> Vec<u8> {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file("retry/SKILL.md", zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(b"# retry skill\n").unwrap();
        archive.finish().unwrap().into_inner()
    }

    /// The test backend has a unique cache directory outside the TempDir-backed
    /// install/download paths. Remove it even when an assertion aborts the test.
    struct RetryLifecycleCacheCleanup(PathBuf);

    impl Drop for RetryLifecycleCacheCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn a_release_list_is_fetched_once_however_many_callers_ask() {
        let _config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let list = server
            .mock("GET", "/fetched-once/HEAD/.well-known/packslip.json")
            .with_body("{}")
            .expect(1)
            .create_async()
            .await;
        let url = format!(
            "{}/fetched-once/HEAD/.well-known/packslip.json",
            server.url()
        );
        let (a, b, c) = tokio::join!(
            fetch_policy_text(&url),
            fetch_policy_text(&url),
            fetch_policy_text(&url)
        );
        for fetched in [a, b, c, fetch_policy_text(&url).await] {
            assert_eq!(fetched.unwrap().as_deref(), Some("{}"));
        }
        list.assert_async().await;
    }

    /// Points mise-versions at `server`, so a release list lookup for a
    /// github.com repository can be answered, or failed, by the test.
    fn mirror_at(server: &mockito::ServerGuard) {
        use confique::Layer;
        let mut replacements = indexmap::IndexMap::new();
        replacements.insert("https://mise-versions.jdx.dev".to_string(), server.url());
        let mut settings = mise_settings::SettingsPartial::empty();
        settings.url_replacements = Some(replacements);
        settings.http_retries = Some(0);
        Settings::reset(Some(settings));
    }

    #[tokio::test]
    async fn a_pinned_release_need_not_be_in_the_recent_listing() {
        use confique::Layer;

        let _settings = crate::test::SettingsGuard::lock();
        let _config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let mut settings = mise_settings::SettingsPartial::empty();
        settings.url_replacements = Some(indexmap::IndexMap::from([(
            "https://api.github.com".to_string(),
            server.url(),
        )]));
        settings.use_versions_host = Some(false);
        settings.http_retries = Some(0);
        Settings::reset(Some(settings));

        let suffix = server.socket_address().port();
        for (repo, tag) in [
            (format!("o/pinned-bare-version-{suffix}"), "4.215.0".into()),
            (format!("o/pinned-v-prefix-{suffix}"), "v4.215.0".into()),
            (
                format!("o/pinned-prefixed-{suffix}"),
                format!("pinned-prefixed-{suffix}@4.215.0"),
            ),
        ] {
            let url = format!(
                "{}/{repo}/releases/download/{tag}/packslip.sigstore.json",
                server.url()
            );
            server
                .mock(
                    "HEAD",
                    format!("/{repo}/releases/download/{tag}/packslip.sigstore.json").as_str(),
                )
                .with_header("content-type", "application/octet-stream")
                .create_async()
                .await;
            let release = serde_json::json!({
                "tag_name": tag,
                "draft": false,
                "prerelease": false,
                "created_at": "2026-11-03T00:00:00Z",
                "assets": [{
                    "name": "packslip.sigstore.json",
                    "browser_download_url": url,
                    "url": format!("https://api.github.com/repos/{repo}/releases/assets/1")
                }]
            });
            let exact = server
                .mock(
                    "GET",
                    format!("/repos/{repo}/releases/tags/{}", urlencoding::encode(&tag)).as_str(),
                )
                .with_header("content-type", "application/json")
                .with_body(release.to_string())
                .create_async()
                .await;
            for absent in ["4.215.0", "v4.215.0"] {
                if absent != tag {
                    server
                        .mock(
                            "GET",
                            format!("/repos/{repo}/releases/tags/{absent}").as_str(),
                        )
                        .with_status(404)
                        .create_async()
                        .await;
                }
            }
            // Standard tags need no listing; nonstandard prefixes still work
            // through the asset-filtered catalog.
            server
                .mock(
                    "GET",
                    format!("/repos/{repo}/releases?per_page=100").as_str(),
                )
                .with_header("content-type", "application/json")
                .with_body(if tag.starts_with("pinned-") {
                    serde_json::json!([release]).to_string()
                } else {
                    "[]".into()
                })
                .create_async()
                .await;
            let project = format!("github.com/{repo}");
            let ba = Arc::new(BackendArg::new_raw(
                format!("packslip:{project}"),
                Some(format!("packslip:{project}")),
                project.clone(),
                None,
                BackendResolution::new(true),
            ));
            let tv = ToolVersion::new(
                ToolRequest::new(ba.clone(), "4.215.0", ToolSource::Argument).unwrap(),
                "4.215.0".into(),
            );
            let backend = PackslipBackend::from_arg((*ba).clone());
            let located = backend
                .locate_vendor_bundle(&project, &tv, Vendor::NoList)
                .await
                .unwrap();
            assert_eq!(located.url, url);
            assert!(located.list_missing);
            exact.assert_async().await;
        }
    }

    /// A refresh reads the asset listing, which mise-versions updates apart
    /// from the catalog a plain read takes. It used to replace the cached
    /// listing with that alone, so a release only the catalog had so far was
    /// lost and `latest` went back a version.
    #[tokio::test]
    async fn a_refresh_keeps_a_release_only_the_catalog_lists() {
        let _settings = crate::test::SettingsGuard::lock();
        let _config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        mirror_at(&server);
        server
            .mock("GET", "/data/fnox.toml")
            .with_body(
                r#"
[versions."1.50.0"]
created_at = 2026-11-20T00:00:00Z

[versions."1.51.0"]
created_at = 2026-12-02T16:14:00Z
release_url = "https://github.com/jdx/fnox/releases/tag/v1.51.0"
"#,
            )
            .create_async()
            .await;
        // Read from GitHub before 1.51.0 was published. It reaches further back
        // than the catalog does, and has the release of 1.50.0, which the
        // catalog does not name.
        let asset_listing = server
            .mock(
                "GET",
                "/data/github/jdx/fnox/assets/packslip.sigstore.json/releases.json",
            )
            .with_body(
                serde_json::json!({
                    "source": "releases",
                    "fetched_at": "2026-12-02T15:30:42Z",
                    "releases": [
                        {"tag": "v1.50.0", "date": "2026-11-20T00:00:00Z", "prerelease": false, "asset_count": 9},
                        {"tag": "v1.49.0", "date": "2026-11-10T00:00:00Z", "prerelease": false, "asset_count": 9},
                    ],
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;

        let project = "github.com/jdx/fnox".to_string();
        let ba = Arc::new(BackendArg::new_raw(
            format!("packslip:{project}"),
            Some(format!("packslip:{project}")),
            project.clone(),
            None,
            BackendResolution::new(true),
        ));
        let _cache_cleanup = RetryLifecycleCacheCleanup(ba.cache_path().to_path_buf());
        let backend = PackslipBackend::from_arg((*ba).clone());
        let releases = |listing: Vec<VersionInfo>| {
            listing
                .into_iter()
                .map(|v| {
                    (
                        v.version,
                        v.release_url.as_deref().and_then(release_url_tag),
                    )
                })
                .collect::<Vec<_>>()
        };
        let expected = [
            ("1.49.0".to_string(), Some("v1.49.0".to_string())),
            ("1.50.0".to_string(), Some("v1.50.0".to_string())),
            ("1.51.0".to_string(), Some("v1.51.0".to_string())),
        ];

        let refreshed = backend
            .vendor_listing(&project, "jdx/fnox", true)
            .await
            .unwrap();
        assert_eq!(releases(refreshed), expected);
        asset_listing.assert_async().await;
        // which is what a plain read is then served from the cache
        let cached = backend
            .vendor_listing(&project, "jdx/fnox", false)
            .await
            .unwrap();
        assert_eq!(releases(cached), expected);
    }

    #[tokio::test]
    async fn the_mirror_answers_for_a_repository_before_raw_is_asked() {
        let _settings = crate::test::SettingsGuard::lock();
        let _config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        mirror_at(&server);
        let base = server.url();
        let raw = |name: &str| format!("{base}/{name}/HEAD/.well-known/packslip.json");

        // No list at the mirror: raw, which would only say 404 too, is not asked.
        let absent = server
            .mock("GET", "/api/github/repos/o/mirror-absent/packslip-list")
            .with_body(r#"{"present":false,"fetched_at":"2026-10-26T12:00:00Z"}"#)
            .expect(1)
            .create_async()
            .await;
        let absent_raw = server
            .mock("GET", "/mirror-absent/HEAD/.well-known/packslip.json")
            .expect(0)
            .create_async()
            .await;
        assert_eq!(
            fetch_github_policy_text("o/mirror-absent", None, &raw("mirror-absent"))
                .await
                .unwrap(),
            None
        );
        absent.assert_async().await;
        absent_raw.assert_async().await;

        // A list at the mirror is its exact text.
        let present = server
            .mock(
                "GET",
                "/api/github/repos/o/mirror-present/packslip-list/tools/x",
            )
            .with_body(r#"{"present":true,"text":"{\"a\":1}","fetched_at":"2026-10-26T12:00:00Z"}"#)
            .expect(1)
            .create_async()
            .await;
        assert_eq!(
            fetch_github_policy_text("o/mirror-present", Some("tools/x"), &raw("mirror-present"))
                .await
                .unwrap()
                .as_deref(),
            Some("{\"a\":1}")
        );
        present.assert_async().await;

        // A mirror that cannot tell (rate limited, down) or does not serve the
        // repository (private) sends mise to GitHub, which still has the file.
        for (name, status) in [
            ("mirror-503", 503),
            ("mirror-429", 429),
            ("mirror-404", 404),
        ] {
            let mirror = server
                .mock(
                    "GET",
                    format!("/api/github/repos/o/{name}/packslip-list").as_str(),
                )
                .with_status(status)
                .expect(1)
                .create_async()
                .await;
            let list = server
                .mock(
                    "GET",
                    format!("/{name}/HEAD/.well-known/packslip.json").as_str(),
                )
                .with_body("{}")
                .expect(1)
                .create_async()
                .await;
            assert_eq!(
                fetch_github_policy_text(&format!("o/{name}"), None, &raw(name))
                    .await
                    .unwrap()
                    .as_deref(),
                Some("{}"),
                "{name}"
            );
            mirror.assert_async().await;
            list.assert_async().await;
        }
    }

    /// Nothing signs the mirror's "no list", so the `provenance` category has
    /// GitHub answer it: a list there counts, and a GitHub that cannot be
    /// read fails the fetch.
    #[tokio::test]
    async fn paranoid_provenance_has_github_confirm_there_is_no_list() {
        let _settings = crate::test::SettingsGuard::lock();
        let _config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        {
            use confique::Layer;
            let mut replacements = indexmap::IndexMap::new();
            replacements.insert("https://mise-versions.jdx.dev".to_string(), server.url());
            let mut settings = mise_settings::SettingsPartial::empty();
            settings.url_replacements = Some(replacements);
            settings.http_retries = Some(0);
            settings.paranoid = Some(mise_settings::Paranoid::only([
                mise_settings::ParanoidCategory::Provenance,
            ]));
            Settings::reset(Some(settings));
        }
        let base = server.url();
        let raw = |name: &str| format!("{base}/{name}/HEAD/.well-known/packslip.json");
        for (name, status, expected) in [
            ("paranoid-denied", 200, Some(Some("{}"))),
            ("paranoid-absent", 404, Some(None)),
            ("paranoid-limited", 429, None),
        ] {
            let mirror = server
                .mock(
                    "GET",
                    format!("/api/github/repos/o/{name}/packslip-list").as_str(),
                )
                .with_body(r#"{"present":false,"fetched_at":"2026-10-26T12:00:00Z"}"#)
                .expect(1)
                .create_async()
                .await;
            let github = server
                .mock(
                    "GET",
                    format!("/{name}/HEAD/.well-known/packslip.json").as_str(),
                )
                .with_status(status)
                .with_body("{}")
                .expect(1)
                .create_async()
                .await;
            let fetched = fetch_github_policy_text(&format!("o/{name}"), None, &raw(name)).await;
            assert_eq!(
                fetched.ok(),
                expected.map(|text| text.map(str::to_string)),
                "{name}"
            );
            mirror.assert_async().await;
            github.assert_async().await;
        }
    }

    #[tokio::test]
    async fn a_url_replacement_for_the_list_keeps_the_mirror_out_of_it() {
        let _settings = crate::test::SettingsGuard::lock();
        let _config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        {
            use confique::Layer;
            let mut replacements = indexmap::IndexMap::new();
            replacements.insert("https://mise-versions.jdx.dev".to_string(), server.url());
            replacements.insert(
                "https://raw.githubusercontent.com".to_string(),
                server.url(),
            );
            let mut settings = mise_settings::SettingsPartial::empty();
            settings.url_replacements = Some(replacements);
            settings.http_retries = Some(0);
            Settings::reset(Some(settings));
        }
        let mirror = server
            .mock("GET", "/api/github/repos/o/replaced/packslip-list")
            .expect(0)
            .create_async()
            .await;
        let list = server
            .mock("GET", "/o/replaced/HEAD/.well-known/packslip.json")
            .with_body("{}")
            .expect(1)
            .create_async()
            .await;
        let url = "https://raw.githubusercontent.com/o/replaced/HEAD/.well-known/packslip.json";
        assert_eq!(
            fetch_github_policy_text("o/replaced", None, url)
                .await
                .unwrap()
                .as_deref(),
            Some("{}")
        );
        mirror.assert_async().await;
        list.assert_async().await;
    }

    #[tokio::test]
    async fn a_missing_release_list_is_looked_for_once() {
        let _config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let missing = server
            .mock("GET", "/missing/HEAD/.well-known/packslip.json")
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        let url = format!("{}/missing/HEAD/.well-known/packslip.json", server.url());
        assert_eq!(fetch_policy_text(&url).await.unwrap(), None);
        assert_eq!(fetch_policy_text(&url).await.unwrap(), None);
        missing.assert_async().await;
    }

    #[tokio::test]
    async fn a_failed_release_list_fetch_is_retried() {
        let _config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let failing = server
            .mock("GET", "/retried/HEAD/.well-known/packslip.json")
            .with_status(500)
            .expect_at_least(1)
            .create_async()
            .await;
        let url = format!("{}/retried/HEAD/.well-known/packslip.json", server.url());
        assert!(fetch_policy_text(&url).await.is_err());
        failing.remove_async().await;
        let _working = server
            .mock("GET", "/retried/HEAD/.well-known/packslip.json")
            .with_body("{}")
            .create_async()
            .await;
        assert_eq!(
            fetch_policy_text(&url).await.unwrap().as_deref(),
            Some("{}")
        );
    }

    /// Only the host's 404 says there is no list: a request that timed out
    /// fails, though its message names a URL holding `404`.
    #[tokio::test]
    async fn a_release_list_request_without_an_answer_is_no_404() {
        let _settings = crate::test::SettingsGuard::lock();
        let _config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        mirror_at(&server);
        // How the client reports a request that timed out.
        let timed_out = err!(
            "HTTP timed out after 3s for https://raw.githubusercontent.com/o/repo404/HEAD/.well-known/packslip.json"
        );
        assert!(!answered_not_found(&timed_out), "{timed_out:#}");

        let path = "/o/repo404/HEAD/.well-known/packslip.json";
        let _gone = server
            .mock("GET", path)
            .with_status(404)
            .create_async()
            .await;
        let _failing = server
            .mock("GET", "/o/repo404/HEAD/failing.json")
            .with_status(500)
            .create_async()
            .await;
        let headers = reqwest::header::HeaderMap::new();
        let not_found = HTTP_FETCH
            .get_async_with_headers(format!("{}{path}", server.url()), &headers)
            .await
            .unwrap_err()
            .wrap_err("fetching the list");
        assert!(answered_not_found(&not_found), "{not_found:#}");
        let failed = HTTP_FETCH
            .get_async_with_headers(
                format!("{}/o/repo404/HEAD/failing.json", server.url()),
                &headers,
            )
            .await
            .unwrap_err();
        assert!(!answered_not_found(&failed), "{failed:#}");
    }

    /// Each command downloads the list again, whatever validator came with
    /// the last one: an answer that pairs an older list with the current
    /// list's `ETag` must not have the host confirm the older list afterwards.
    #[tokio::test]
    async fn a_release_list_is_never_revalidated() {
        let _config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let path = "/replayed/HEAD/.well-known/packslip.json";
        let url = format!("{}{path}", server.url());
        let replayed = server
            .mock("GET", path)
            .with_header("etag", "\"v2\"")
            .with_header("last-modified", "Thu, 12 Nov 2026 00:00:00 GMT")
            .with_body("{\"v\":1}")
            .expect(1)
            .create_async()
            .await;
        assert_eq!(
            request_policy_text(&url).await.unwrap(),
            Some("{\"v\":1}".to_string())
        );
        replayed.assert_async().await;
        replayed.remove_async().await;

        // The host now: it would confirm its own validators.
        let confirmed_by_etag = server
            .mock("GET", path)
            .match_header("if-none-match", mockito::Matcher::Any)
            .with_status(304)
            .expect(0)
            .create_async()
            .await;
        let confirmed_by_date = server
            .mock("GET", path)
            .match_header("if-modified-since", mockito::Matcher::Any)
            .with_status(304)
            .expect(0)
            .create_async()
            .await;
        let current = server
            .mock("GET", path)
            .match_header("if-none-match", mockito::Matcher::Missing)
            .match_header("if-modified-since", mockito::Matcher::Missing)
            .with_header("etag", "\"v2\"")
            .with_body("{\"v\":2}")
            .expect(2)
            .create_async()
            .await;
        for _ in 0..2 {
            assert_eq!(
                request_policy_text(&url).await.unwrap(),
                Some("{\"v\":2}".to_string())
            );
        }
        current.assert_async().await;
        confirmed_by_etag.assert_async().await;
        confirmed_by_date.assert_async().await;

        // A list that is gone is gone.
        current.remove_async().await;
        let gone = server
            .mock("GET", path)
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        assert_eq!(request_policy_text(&url).await.unwrap(), None);
        gone.assert_async().await;
    }

    /// The list is parsed before its signature is checked, so its size is
    /// bounded where it is read: from its host and from the mirror.
    #[tokio::test]
    async fn an_oversized_release_list_is_refused() {
        let _settings = crate::test::SettingsGuard::lock();
        let _config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let oversized = " ".repeat(MAX_RELEASE_LIST_BYTES + 1);
        let path = "/oversized/HEAD/.well-known/packslip.json";
        let url = format!("{}{path}", server.url());
        let list = server
            .mock("GET", path)
            .with_body(&oversized)
            .expect(1)
            .create_async()
            .await;
        let err = request_policy_text(&url).await.unwrap_err();
        assert!(
            err.to_string().contains("is larger than 4.0 MiB"),
            "{err:#}"
        );
        list.assert_async().await;

        // The mirror's copy is no answer: GitHub is asked.
        mirror_at(&server);
        let answer = serde_json::json!({"present": true, "text": oversized});
        let mirror = server
            .mock("GET", "/api/github/repos/o/mirror-oversized/packslip-list")
            .with_body(answer.to_string())
            .expect(1)
            .create_async()
            .await;
        let raw = server
            .mock("GET", "/mirror-oversized/HEAD/.well-known/packslip.json")
            .with_body("{}")
            .expect(1)
            .create_async()
            .await;
        let url = format!(
            "{}/mirror-oversized/HEAD/.well-known/packslip.json",
            server.url()
        );
        assert_eq!(
            fetch_github_policy_text("o/mirror-oversized", None, &url)
                .await
                .unwrap()
                .as_deref(),
            Some("{}")
        );
        mirror.assert_async().await;
        raw.assert_async().await;
    }

    /// A verification is reused only for the same signer options, stamp, and
    /// vendor answer.
    #[tokio::test]
    async fn a_cached_verification_is_keyed_by_what_it_rests_on() {
        let _config = Config::get().await.unwrap();
        let project = "github.com/example/keyed";
        let opts = |pairs: &[(&str, &str)]| {
            let mut raw = ToolVersionOptions::default();
            for (key, value) in pairs {
                raw.opts
                    .insert(key.to_string(), toml::Value::String(value.to_string()));
            }
            raw
        };
        let listed = |digest: &str| {
            Vendor::Listed(Located {
                url: "https://example.com/packslip.sigstore.json".into(),
                digest: Some(digest.into()),
                list_missing: false,
            })
        };
        let key = |raw: &ToolVersionOptions, vendor: &Vendor| {
            resolution_verification_key(
                project,
                "1.0.0",
                &PackslipOptions::new(raw),
                &BundleChecks::public(),
                None,
                vendor,
                "pins".into(),
            )
            .unwrap()
        };
        let base = key(&opts(&[]), &Vendor::NoList);
        assert_eq!(base, key(&opts(&[]), &Vendor::NoList));
        // Options that only choose an artifact are applied on every read.
        assert_eq!(base, key(&opts(&[("variant", "musl")]), &Vendor::NoList));
        for changed in [
            key(&opts(&[("workflow", "release.yml")]), &Vendor::NoList),
            key(
                &opts(&[("identity_prefix", "https://example.com/")]),
                &Vendor::NoList,
            ),
            key(&opts(&[("allow_unlogged", "true")]), &Vendor::NoList),
            key(&opts(&[]), &Vendor::Unlisted),
            key(&opts(&[]), &listed("aaaa")),
        ] {
            assert_ne!(base, changed);
        }
        assert_ne!(
            key(&opts(&[]), &listed("aaaa")),
            key(&opts(&[]), &listed("bbbb"))
        );
        // The environment counts wherever it comes from, the option or the
        // registry, so the key takes it from the checks.
        let held_to_environment = resolution_verification_key(
            project,
            "1.0.0",
            &PackslipOptions::new(&opts(&[])),
            &BundleChecks {
                environment: Some("release".into()),
                ..BundleChecks::public()
            },
            None,
            &Vendor::NoList,
            "pins".into(),
        )
        .unwrap();
        assert_ne!(base, held_to_environment);

        let stamp = |digest: &str| crate::packslip_stamps::Stamp {
            host: "stamps.example.com".into(),
            entry: serde_json::from_value(serde_json::json!({
                "version": "1.0.0",
                "packslip": "https://stamps.example.com/packslip.sigstore.json",
                "published_at": "2026-01-01T00:00:00Z",
            }))
            .unwrap(),
            digest: Some(digest.into()),
        };
        let stamped = |digest: &str| {
            resolution_verification_key(
                project,
                "1.0.0",
                &PackslipOptions::new(&opts(&[])),
                &BundleChecks::public(),
                Some(&stamp(digest)),
                &Vendor::NoList,
                "pins".into(),
            )
            .unwrap()
        };
        assert_ne!(base, stamped("aaaa"));
        assert_ne!(stamped("aaaa"), stamped("bbbb"));

        // Any pin this machine accepted can hold the release, including one a
        // rename left under another name, so any change to them is a new key.
        let pinned = |pins: &str| {
            resolution_verification_key(
                project,
                "1.0.0",
                &PackslipOptions::new(&opts(&[])),
                &BundleChecks::public(),
                None,
                &Vendor::NoList,
                pins.into(),
            )
            .unwrap()
        };
        assert_eq!(base, pinned("pins"));
        assert_ne!(base, pinned("other pins"));

        // The key holds the trust root the verification read, by content.
        let rooted = |root: &str| {
            resolution_verification_key(
                project,
                "1.0.0",
                &PackslipOptions::new(&opts(&[])),
                &BundleChecks {
                    require_log: true,
                    trusted_root: Some(root.into()),
                    environment: None,
                },
                None,
                &Vendor::NoList,
                "pins".into(),
            )
            .unwrap()
        };
        assert_ne!(base, rooted("root a"));
        assert_ne!(rooted("root a"), rooted("root b"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let none = pins_digest_at(&path).unwrap();
        std::fs::write(
            &path,
            "[pins.\"github.com/example/old-name\"]\nscheme = \"sigstore-oidc\"\n",
        )
        .unwrap();
        assert_ne!(none, pins_digest_at(&path).unwrap());
    }

    /// `latest` and a prefix such as `1` skip the same refused releases: a
    /// prefix resolves to the newest match `latest` would also accept, older
    /// than the refused newest one.
    #[tokio::test]
    async fn a_prefix_skips_what_latest_skips() {
        let refused = ["2.0.0", "1.2.0"];
        let check = |v: String| async move { Ok(!refused.contains(&v.as_str())) };
        let versions = ["1.0.0", "1.1.0", "1.2.0", "2.0.0"]
            .iter()
            .map(|v| version_info(Some(v.to_string()), None, None).unwrap())
            .collect();
        let latest = first_eligible(
            latest_candidates(versions, None, false, VersionOrder::Semver),
            check,
        )
        .await
        .unwrap();
        assert_eq!(latest.as_deref(), Some("1.1.0"));

        let matches = |list: &[&str]| list.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let resolved = eligible_matches(
            "github.com/example/walk",
            "1",
            matches(&["1.0.0", "1.1.0", "1.2.0"]),
            check,
        )
        .await
        .unwrap();
        assert_eq!(resolved, ["1.0.0", "1.1.0"]);
        assert_eq!(resolved.last(), latest.as_ref());

        // An exact version is not checked; install says why it is refused.
        let unchecked = |_: String| async { bail!("an exact version is not walked") };
        // Whatever else matched it, the exact version is the one taken.
        assert_eq!(
            eligible_matches(
                "github.com/example/walk",
                "1.2.0",
                matches(&["1.1.0", "1.2.0", "1.2.1"]),
                unchecked
            )
            .await
            .unwrap(),
            ["1.1.0", "1.2.0"]
        );
        // No match is not a refusal.
        assert!(
            eligible_matches("github.com/example/walk", "3", vec![], unchecked)
                .await
                .unwrap()
                .is_empty()
        );
        // Every match refused is an error rather than an empty answer.
        let err = eligible_matches("github.com/example/walk", "2", matches(&["2.0.0"]), check)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("matching 2 can be installed"));
        // A verification failure stops the walk.
        let failing = |_: String| async { bail!("signature failure") };
        let err = eligible_matches("github.com/example/walk", "1", matches(&["1.0.0"]), failing)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("signature failure"));
    }

    /// The backend and version of the retry lifecycle tests, installing `statement`
    /// under `dir`. Downloads are shared per URL within a process and mock servers
    /// reuse ports, so each test serves the skill under its own path.
    fn retry_lifecycle(
        dir: &Path,
        statement: Statement,
    ) -> (
        RetryLifecycleBackend,
        ToolVersion,
        RetryLifecycleCacheCleanup,
    ) {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("test-packslip-retry-lifecycle-{suffix}");
        let mut backend_arg = BackendArg::new_raw(
            name.clone(),
            Some("packslip:github.com/o/r".into()),
            "github.com/o/r".into(),
            None,
            BackendResolution::new(true),
        );
        backend_arg.set_installs_path(dir.join("installs"));
        backend_arg.set_downloads_path(dir.join("downloads"));
        let ba = Arc::new(backend_arg);
        let cache_cleanup = RetryLifecycleCacheCleanup(ba.cache_path().join("1.0.0"));
        let backend = RetryLifecycleBackend::new(ba.clone(), statement);
        let tv = ToolVersion::new(
            ToolRequest::new(ba.clone(), "1.0.0", ToolSource::Argument).unwrap(),
            "1.0.0".into(),
        );
        (backend, tv, cache_cleanup)
    }

    #[tokio::test]
    async fn failed_skill_fetch_keeps_the_binary_and_plain_retry_repairs_it() {
        let config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let initial_failure = server
            .mock("GET", "/skill.zip")
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        let skill_archive = retry_lifecycle_skill_archive();
        let skill_digest = hex::encode(Sha256::digest(&skill_archive));
        let statement =
            retry_lifecycle_statement(&format!("{}/skill.zip", server.url()), &skill_digest);
        statement.validate().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let (backend, tv, _cache_cleanup) = retry_lifecycle(temp_dir.path(), statement);
        let ba = tv.ba().clone();
        let install_path = tv.install_path();

        let error = backend
            .install_version(retry_lifecycle_context(config.clone()), tv.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("declared skill"));
        initial_failure.assert_async().await;
        assert_eq!(
            file::read_to_string(install_path.join("binary")).unwrap(),
            "original binary"
        );
        assert!(
            !install_state::is_incomplete(&ba, &tv.state_key()),
            "the generic marker is cleared after the payload succeeds"
        );
        assert!(crate::packslip::skills_incomplete_path(&install_path).is_file());
        assert!(backend.is_version_installed(&config, &tv, true));
        assert!(
            !backend
                .is_install_satisfied(&config, &tv, true)
                .await
                .unwrap()
        );
        assert_eq!(backend.payload_installs.load(Ordering::SeqCst), 1);

        initial_failure.remove_async().await;
        let repair = server
            .mock("GET", "/skill.zip")
            .with_status(200)
            .with_body(skill_archive)
            .expect(1)
            .create_async()
            .await;
        backend
            .install_version(retry_lifecycle_context(config.clone()), tv.clone())
            .await
            .unwrap();
        repair.assert_async().await;
        assert_eq!(
            file::read_to_string(install_path.join("binary")).unwrap(),
            "original binary"
        );
        assert!(
            install_path
                .join(crate::packslip::RESOURCES_DIR)
                .join("skills/retry/SKILL.md")
                .is_file()
        );
        assert!(!crate::packslip::skills_incomplete_path(&install_path).exists());
        assert!(
            backend
                .is_install_satisfied(&config, &tv, true)
                .await
                .unwrap()
        );
        assert_eq!(backend.payload_installs.load(Ordering::SeqCst), 1);
        assert_eq!(backend.repairs.load(Ordering::SeqCst), 1);

        backend
            .install_version(retry_lifecycle_context(config.clone()), tv.clone())
            .await
            .unwrap();
        assert_eq!(backend.payload_installs.load(Ordering::SeqCst), 1);
        assert_eq!(backend.repairs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_unavailable_skill_leaves_the_tool_installed_and_the_next_install_fetches_it() {
        let config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let outage = server
            .mock("GET", "/unavailable/skill.zip")
            .with_status(503)
            .expect_at_least(1)
            .create_async()
            .await;
        let skill_archive = retry_lifecycle_skill_archive();
        let skill_digest = hex::encode(Sha256::digest(&skill_archive));
        let statement = retry_lifecycle_statement(
            &format!("{}/unavailable/skill.zip", server.url()),
            &skill_digest,
        );
        let temp_dir = tempfile::tempdir().unwrap();
        let (backend, tv, _cache_cleanup) = retry_lifecycle(temp_dir.path(), statement);
        let install_path = tv.install_path();
        let marker = crate::packslip::skills_incomplete_path(&install_path);

        // An outage that outlasts one repair too: each install succeeds, and
        // the tool never passes for complete.
        for repairs in [0, 1] {
            backend
                .install_version(retry_lifecycle_context(config.clone()), tv.clone())
                .await
                .unwrap();
            assert!(install_path.join("binary").is_file());
            assert!(marker.is_file());
            assert!(backend.is_version_installed(&config, &tv, true));
            assert!(
                !backend
                    .is_install_satisfied(&config, &tv, true)
                    .await
                    .unwrap()
            );
            assert_eq!(backend.payload_installs.load(Ordering::SeqCst), 1);
            assert_eq!(backend.repairs.load(Ordering::SeqCst), repairs);
        }
        outage.assert_async().await;

        outage.remove_async().await;
        let recovered = server
            .mock("GET", "/unavailable/skill.zip")
            .with_status(200)
            .with_body(skill_archive)
            .expect(1)
            .create_async()
            .await;
        backend
            .install_version(retry_lifecycle_context(config.clone()), tv.clone())
            .await
            .unwrap();
        recovered.assert_async().await;
        assert!(
            install_path
                .join(crate::packslip::RESOURCES_DIR)
                .join("skills/retry/SKILL.md")
                .is_file()
        );
        assert!(!marker.exists());
        assert!(
            backend
                .is_install_satisfied(&config, &tv, true)
                .await
                .unwrap()
        );
        assert_eq!(backend.payload_installs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_skill_with_the_wrong_digest_still_fails_the_install() {
        let config = Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let _tampered = server
            .mock("GET", "/tampered/skill.zip")
            .with_status(200)
            .with_body("not what was signed")
            .create_async()
            .await;
        let skill_digest = hex::encode(Sha256::digest(retry_lifecycle_skill_archive()));
        let statement = retry_lifecycle_statement(
            &format!("{}/tampered/skill.zip", server.url()),
            &skill_digest,
        );
        let temp_dir = tempfile::tempdir().unwrap();
        let (backend, tv, _cache_cleanup) = retry_lifecycle(temp_dir.path(), statement);

        let error = backend
            .install_version(retry_lifecycle_context(config), tv)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("skill.zip: sha256 is"));
    }

    #[test]
    fn a_pubkey_line_is_never_looked_up_as_a_file() {
        let key = |seed| packslip::minisign::SecretKey::from_seed([seed; 32]).public_key();
        let (pinned, other) = (key(7), key(8));
        let line = pinned.to_file().lines().nth(1).unwrap().to_string();
        // A key line is a valid relative path: whatever a file of that name
        // in the working directory holds, the line is the key.
        assert_eq!(pubkey_file_text_with(&line, |_| true).unwrap(), None);
        assert_eq!(pinned_key(&line).unwrap(), pinned);

        // A path is still read, and something that is neither is an error.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vendor.pub");
        file::write(&path, other.to_file()).unwrap();
        let raw: ToolVersionOptions =
            toml::from_str(&format!("pubkey = {:?}", path.to_str().unwrap())).unwrap();
        let Pin::Key(read) = pin("tool.example.com", &PackslipOptions::new(&raw)).unwrap() else {
            panic!("expected a key");
        };
        assert_eq!(read, other);
        let raw: ToolVersionOptions = toml::from_str(r#"pubkey = "not a key""#).unwrap();
        let err = pin("tool.example.com", &PackslipOptions::new(&raw))
            .expect_err("not a key, not a file");
        assert!(err.to_string().contains("pubkey"), "{err}");
    }

    #[test]
    fn workflow_option_pins_one_workflow_on_tags() {
        let policy = |project: &str, toml: &str| {
            let raw: ToolVersionOptions = toml::from_str(toml).unwrap();
            pin(project, &PackslipOptions::new(&raw))
        };
        let policy = one_workflow(
            policy(
                "github.com/max-sixty/worktrunk",
                r#"workflow = "release.yaml""#,
            )
            .unwrap(),
        );
        assert_eq!(policy.issuer.as_deref(), Some(GITHUB_ISSUER));
        assert_eq!(policy.identity, None);
        assert_eq!(
            policy.identity_prefix.as_deref(),
            Some(
                "https://github.com/max-sixty/worktrunk/.github/workflows/release.yaml@refs/tags/"
            )
        );
        // A monorepo tool is pinned by its repository's workflow.
        let policy = one_workflow(policy_for("github.com/o/r/tool"));
        assert_eq!(
            policy.identity_prefix.as_deref(),
            Some("https://github.com/o/r/.github/workflows/release.yml@refs/tags/")
        );

        for conflicting in [
            r#"issuer = "https://token.actions.githubusercontent.com""#,
            r#"identity = "https://github.com/o/r/.github/workflows/x.yml@refs/tags/v1""#,
            r#"identity_prefix = "https://github.com/o/r/""#,
            r#"pubkey = "not read: the combination is rejected first""#,
        ] {
            let raw: ToolVersionOptions =
                toml::from_str(&format!("workflow = \"release.yaml\"\n{conflicting}")).unwrap();
            let err = pin("github.com/o/r", &PackslipOptions::new(&raw))
                .err()
                .unwrap_or_else(|| panic!("{conflicting}"));
            assert!(err.to_string().contains("cannot be combined"), "{err}");
        }
        for bad in [
            r#"workflow = "a/b.yaml""#,
            r#"workflow = "b.yaml@main""#,
            r#"workflow = " ""#,
        ] {
            let raw: ToolVersionOptions = toml::from_str(bad).unwrap();
            assert!(
                pin("github.com/o/r", &PackslipOptions::new(&raw)).is_err(),
                "{bad}"
            );
        }
        assert!(policy_none("gitlab.com/o/r").is_err());
        assert!(policy_none("tool.example.com").is_err());

        fn policy_for(project: &str) -> Pin {
            let raw: ToolVersionOptions = toml::from_str(r#"workflow = "release.yml""#).unwrap();
            pin(project, &PackslipOptions::new(&raw)).unwrap()
        }
        fn policy_none(project: &str) -> Result<Pin> {
            let raw: ToolVersionOptions = toml::from_str(r#"workflow = "release.yml""#).unwrap();
            pin(project, &PackslipOptions::new(&raw))
        }
    }

    #[tokio::test]
    async fn a_list_signer_override_keeps_the_repository_id_check() {
        // jdx/hk's v2.3.0 packslip, signed as GitHub repository 922514152;
        // it stands in for a list signed by the same workflow.
        const HK: &str = include_str!("../../test/fixtures/packslip-forge/hk-v2.3.0.sigstore.json");
        let project = "github.com/jdx/hk";
        let prefix = "https://github.com/jdx/hk/.github/workflows/release.yml@";
        let recreated = PlatformInfo {
            signer: Some(
                "sigstore-oidc:https://github.com/jdx/hk/.github/workflows/release.yml".into(),
            ),
            repository_id: Some("1".into()),
            ..Default::default()
        };
        for options in [
            format!("list_identity_prefix = {prefix:?}"),
            format!("workflow = \"release.yml\"\nlist_identity_prefix = {prefix:?}"),
        ] {
            let raw: ToolVersionOptions = toml::from_str(&options).unwrap();
            let opts = PackslipOptions::new(&raw);
            let list_pin = pin(project, &opts)
                .unwrap()
                .for_release_list(&opts)
                .unwrap();
            let Pin::Workflows(policies) = &list_pin else {
                panic!("expected the list to stay held to the repository: {list_pin:?}");
            };
            assert_eq!(policies[0].identity_prefix.as_deref(), Some(prefix));
            // The list is held to what the lockfile pins, as bundles are.
            let forge = list_pin
                .forge(project, [&recreated], HK)
                .await
                .unwrap()
                .expect("a forge expectation for the list");
            let err = forge
                .check_source(
                    HK,
                    project,
                    "https://github.com/jdx/hk/.github/workflows/release.yml@refs/tags/v2.3.0",
                    Some(GITHUB_ISSUER),
                )
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("mise.lock pins GitHub repository ID 1 for it"),
                "{err}"
            );
        }
        // A project off the forges has no repository to hold the list to.
        let raw: ToolVersionOptions = toml::from_str(&format!(
            "issuer = {GITHUB_ISSUER:?}\nidentity_prefix = {prefix:?}\nlist_identity_prefix = {prefix:?}"
        ))
        .unwrap();
        let opts = PackslipOptions::new(&raw);
        let list_pin = pin("tool.example.com", &opts)
            .unwrap()
            .for_release_list(&opts)
            .unwrap();
        assert!(matches!(list_pin, Pin::Identity(_)), "{list_pin:?}");
    }

    #[test]
    fn a_verified_release_list_is_cached_per_lock_commitment() {
        let project = "github.com/jdx/hk";
        let pin = Pin::Forge(Policy::for_project(project).unwrap());
        let entry = |id: Option<&str>| PlatformInfo {
            signer: Some(
                "sigstore-oidc:https://github.com/jdx/hk/.github/workflows/release.yml".into(),
            ),
            repository_id: id.map(str::to_string),
            ..Default::default()
        };
        let (pinned, other, unpinned) = (entry(Some("922514152")), entry(Some("1")), entry(None));
        let key = |lock: &[&PlatformInfo]| {
            release_list_cache_key(project, &pin, &BundleChecks::public(), lock)
        };
        // A list verified without the lockfile, or under one that pins
        // another repository, is not the verification a lockfile gets.
        assert_ne!(key(&[]), key(&[&pinned]));
        assert_ne!(key(&[&pinned]), key(&[&other]));
        assert_ne!(key(&[&pinned]), key(&[&pinned, &other]));
        // Entries that commit to the same repository share one.
        assert_eq!(key(&[&pinned]), key(&[&pinned, &pinned]));
        assert_eq!(key(&[&pinned, &other]), key(&[&other, &pinned]));
        // An entry with no ID commits to no repository.
        assert_eq!(key(&[]), key(&[&unpinned]));
    }

    #[tokio::test]
    async fn the_trusted_root_option_replaces_the_public_root() {
        // jdx/hk's v2.3.0 packslip, signed through Sigstore's public instance.
        const HK: &str = include_str!("../../test/fixtures/packslip-forge/hk-v2.3.0.sigstore.json");
        // A private instance's root, which trusts none of the public
        // instance's services.
        const PRIVATE_ROOT: &str = r#"{
            "mediaType": "application/vnd.dev.sigstore.trustedroot+json;version=0.1",
            "tlogs": [],
            "certificateAuthorities": [],
            "ctlogs": [],
            "timestampAuthorities": []
        }"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted_root.json");
        std::fs::write(&path, PRIVATE_ROOT).unwrap();
        let raw: ToolVersionOptions =
            toml::from_str(&format!("trusted_root = {:?}", path.display().to_string())).unwrap();
        let opts = PackslipOptions::new(&raw);
        let checks = opts.checks("github.com/jdx/hk").await.unwrap();
        assert_eq!(checks.trusted_root.as_deref(), Some(PRIVATE_ROOT));
        assert!(checks.require_log);
        assert_ne!(checks.cache_key(), BundleChecks::public().cache_key());

        let project = "github.com/jdx/hk";
        let pin = pin(
            project,
            &PackslipOptions::new(&ToolVersionOptions::default()),
        )
        .unwrap();
        let forge = pin.forge(project, [], HK).await.unwrap();
        assert!(verify_bundle(HK, &pin, forge.as_ref(), &BundleChecks::public(), &[]).is_ok());
        assert!(verify_bundle(HK, &pin, forge.as_ref(), &checks, &[]).is_err());

        let raw: ToolVersionOptions =
            toml::from_str(r#"trusted_root = "/nonexistent/trusted_root.json""#).unwrap();
        let err = PackslipOptions::new(&raw)
            .checks("github.com/jdx/hk")
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("trusted_root option"),
            "{err:#}"
        );

        // A relative path would be read from wherever mise runs.
        let raw: ToolVersionOptions =
            toml::from_str(r#"trusted_root = "trusted_root.json""#).unwrap();
        let err = PackslipOptions::new(&raw)
            .checks("github.com/jdx/hk")
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("must be an absolute path"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn the_environment_option_holds_a_release_to_its_signing_environment() {
        // jdx/communique's v1.19.0 packslip, signed by a job in its `release`
        // environment, and jdx/hk's v2.3.0, signed by a job in none.
        const COMMUNIQUE: &str =
            include_str!("../../test/fixtures/packslip-forge/communique-v1.19.0.sigstore.json");
        const HK: &str = include_str!("../../test/fixtures/packslip-forge/hk-v2.3.0.sigstore.json");
        let verify = async |project: &str, bundle: &str, options: &str| {
            let raw: ToolVersionOptions = toml::from_str(options).unwrap();
            let opts = PackslipOptions::new(&raw);
            let pin = pin(project, &opts).unwrap();
            let forge = pin.forge(project, [], bundle).await.unwrap();
            let checks = opts.release_checks(project, "1.0.0").await.unwrap();
            verify_bundle(bundle, &pin, forge.as_ref(), &checks, &[])
                .map(|_| ())
                .map_err(|e| e.to_string())
        };
        let communique = "github.com/jdx/communique";
        // Both ways a bundle is verified: by the repository's ID alone, and
        // under the pinned workflow's own policy.
        for workflow in ["", r#"workflow = "release.yml@refs/heads/main""#] {
            let options = |environment: &str| format!("{workflow}\nenvironment = {environment:?}");
            assert_eq!(
                verify(communique, COMMUNIQUE, &options("release")).await,
                Ok(())
            );
            for other in ["production", "Release", "rel"] {
                let err = verify(communique, COMMUNIQUE, &options(other))
                    .await
                    .unwrap_err();
                assert!(
                    err.contains(r#"deployment environment "release", but"#),
                    "{err}"
                );
            }
        }
        let err = verify("github.com/jdx/hk", HK, r#"environment = "release""#)
            .await
            .unwrap_err();
        assert!(err.contains("ran in no deployment environment"), "{err}");

        for (options, expected) in [
            (r#"environment = """#, "must be the name"),
            ("environment = true", "must be the name"),
            (
                r#"environment = ["release", "production"]"#,
                "must be the name",
            ),
            (
                "environment = \"release\"\npubkey = \"key.pub\"",
                "can't be combined with `pubkey`",
            ),
        ] {
            let raw: ToolVersionOptions = toml::from_str(options).unwrap();
            let err = PackslipOptions::new(&raw)
                .release_checks(communique, "1.0.0")
                .await
                .unwrap_err();
            assert!(err.to_string().contains(expected), "{options}: {err}");
        }
    }

    #[tokio::test]
    async fn the_registry_holds_releases_to_their_signing_environment() {
        let _config = Config::get().await.unwrap();
        let project = "github.com/jdx/communique";
        let registry = crate::registry::REGISTRY
            .get("communique")
            .unwrap()
            .backend_options(&format!("packslip:{project}"), None);
        assert!(registry.opts.contains_key("workflow"));
        let environment = async |raw: &ToolVersionOptions, version: &str| {
            PackslipOptions::new(raw)
                .release_checks(project, version)
                .await
                .unwrap()
                .environment
        };
        let release = Some("release".to_string());
        // `communique`, and the backend written out, which has no options.
        for raw in [&registry, &ToolVersionOptions::default()] {
            assert_eq!(environment(raw, "1.18.2").await, release);
            assert_eq!(environment(raw, "1.19.0").await, release);
            // Signed before the project used an environment.
            assert_eq!(environment(raw, "1.18.1").await, None);
        }
        // The release list is signed elsewhere.
        let checks = PackslipOptions::new(&registry).checks(project).await;
        assert_eq!(checks.unwrap().environment, None);

        // A signer of the user's own retires the registry's environment, and
        // an environment of their own replaces it.
        let raw = |options: &str| toml::from_str::<ToolVersionOptions>(options).unwrap();
        for own in [
            r#"workflow = "mine.yml""#,
            r#"pubkey = "key.pub""#,
            r#"identity_prefix = "https://github.com/me/""#,
        ] {
            assert_eq!(environment(&raw(own), "1.19.0").await, None, "{own}");
        }
        for version in ["1.18.1", "1.19.0"] {
            assert_eq!(
                environment(&raw(r#"environment = "production""#), version).await,
                Some("production".to_string())
            );
        }
    }

    #[tokio::test]
    async fn a_workflow_pin_is_held_to_the_repository_id() {
        // jdx/hk's v2.3.0 packslip, signed by its release.yml as GitHub
        // repository 922514152.
        const HK: &str = include_str!("../../test/fixtures/packslip-forge/hk-v2.3.0.sigstore.json");
        let raw: ToolVersionOptions = toml::from_str(r#"workflow = "release.yml""#).unwrap();
        let project = "github.com/jdx/hk";
        let pin = pin(project, &PackslipOptions::new(&raw)).unwrap();
        let recreated = PlatformInfo {
            signer: Some(
                "sigstore-oidc:https://github.com/jdx/hk/.github/workflows/release.yml".into(),
            ),
            repository_id: Some("1".into()),
            ..Default::default()
        };
        let forge = pin.forge(project, [&recreated], HK).await.unwrap();
        let err = verify_bundle(HK, &pin, forge.as_ref(), &BundleChecks::public(), &[])
            .err()
            .expect("a release from another repository under the pinned name");
        assert!(
            err.to_string()
                .contains("mise.lock pins GitHub repository ID 1 for it"),
            "{err}"
        );

        // With no ID pinned yet, the release is accepted and its ID is what
        // the signer pin and lock entries record.
        let forge = pin.forge(project, [], HK).await.unwrap();
        let accepted =
            verify_bundle(HK, &pin, forge.as_ref(), &BundleChecks::public(), &[]).unwrap();
        let recorded = accepted.check.and_then(|check| check.pin);
        assert_eq!(
            recorded.map(|pin| pin.repository_id),
            Some("922514152".into())
        );
    }

    /// The one workflow policy a `workflow` option gives.
    fn one_workflow(pin: Pin) -> Policy {
        match pin {
            Pin::Workflows(mut policies) if policies.len() == 1 => policies.remove(0),
            pin => panic!("expected one workflow, got {pin:?}"),
        }
    }

    #[test]
    fn workflow_list_accepts_each_named_workflow_on_tags() {
        let pin_for = |toml: &str| {
            let raw: ToolVersionOptions = toml::from_str(toml).unwrap();
            pin("github.com/o/r", &PackslipOptions::new(&raw))
        };
        let Pin::Workflows(policies) =
            pin_for(r#"workflow = ["release-plz.yml", "release.yml", "release.yml"]"#).unwrap()
        else {
            panic!("expected several workflows");
        };
        let prefixes: Vec<_> = policies
            .iter()
            .map(|policy| policy.identity_prefix.as_deref().unwrap())
            .collect();
        assert_eq!(
            prefixes,
            [
                "https://github.com/o/r/.github/workflows/release-plz.yml@refs/tags/",
                "https://github.com/o/r/.github/workflows/release.yml@refs/tags/",
            ]
        );
        assert!(
            policies
                .iter()
                .all(|p| p.issuer.as_deref() == Some(GITHUB_ISSUER))
        );
        // A one-item list is the same pin as the bare name.
        assert_eq!(
            one_workflow(pin_for(r#"workflow = ["release.yml"]"#).unwrap()),
            one_workflow(pin_for(r#"workflow = "release.yml""#).unwrap())
        );
        for bad in [
            "workflow = []",
            r#"workflow = [1]"#,
            r#"workflow = ["a/b.yml"]"#,
            r#"workflow = ["release.yml", " "]"#,
        ] {
            assert!(pin_for(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn workflow_entry_may_name_a_ref() {
        let pin_for = |toml: &str| {
            let raw: ToolVersionOptions = toml::from_str(toml).unwrap();
            pin("github.com/o/r", &PackslipOptions::new(&raw))
        };
        let policy = one_workflow(pin_for(r#"workflow = "release.yml@refs/heads/main""#).unwrap());
        assert_eq!(
            policy.identity.as_deref(),
            Some("https://github.com/o/r/.github/workflows/release.yml@refs/heads/main")
        );
        assert_eq!(policy.identity_prefix, None);
        let policy = one_workflow(pin_for(r#"workflow = "release.yml@refs/tags/""#).unwrap());
        assert_eq!(
            policy.identity_prefix.as_deref(),
            Some("https://github.com/o/r/.github/workflows/release.yml@refs/tags/")
        );
        let Pin::Workflows(policies) =
            pin_for(r#"workflow = ["a.yml@refs/heads/main", "b.yml"]"#).unwrap()
        else {
            panic!("expected several workflows");
        };
        assert_eq!(policies.len(), 2);
        for bad in [
            r#"workflow = "release.yml@main""#,
            r#"workflow = "release.yml@""#,
            r#"workflow = "release.yml@refs/pull/1/merge""#,
            r#"workflow = "release.yml@refs/heads/""#,
        ] {
            assert!(pin_for(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn explain_branch_signatures_only_for_the_expected_tag_workflow() {
        let workflow = "https://github.com/o/r/.github/workflows/release.yml";
        let raw = toml::from_str(r#"workflow = "release.yml""#).unwrap();
        let pin = pin("github.com/o/r", &PackslipOptions::new(&raw)).unwrap();
        let mismatch = |actual: &str| -> packslip::verify::Error {
            packslip::sigstore::Error::IdentityPrefix {
                actual: format!("{actual}@refs/heads/main"),
                expected: format!("{workflow}@refs/tags/"),
            }
            .into()
        };
        let error = pin
            .bundle_verification_error(mismatch(workflow))
            .to_string();
        assert!(error.contains(&format!("{workflow}@refs/heads/main")));
        assert!(error.contains(&format!("{workflow}@refs/tags/")));
        assert!(error.contains(r#"branch "main""#));
        assert!(error.contains("mise update"));
        assert!(error.contains("`workflow` in mise.toml"));
        let other = mismatch("https://github.com/o/r/.github/workflows/other.yml");
        let original = other.to_string();
        assert_eq!(pin.bundle_verification_error(other).to_string(), original);
    }

    #[test]
    fn several_signers_pass_when_any_one_verifies() {
        let policy = |name: &str| Policy {
            issuer: Some(GITHUB_ISSUER.to_string()),
            identity: None,
            identity_prefix: Some(name.to_string()),
        };
        let pin = Pin::Workflows(vec![policy("a"), policy("b")]);
        let accepted = pin
            .verify_any(|trust| match trust {
                Trust::Identity(p) if p.identity_prefix.as_deref() == Some("b") => Ok("b"),
                _ => bail!("not me"),
            })
            .unwrap();
        assert_eq!(accepted, "b");
        let err = pin.verify_any::<()>(|_| bail!("nope")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "no accepted signer matched:\n  nope\n  nope"
        );
        // One signer reports its own refusal unchanged.
        let single = Pin::Identity(policy("a"));
        assert_eq!(
            single
                .verify_any::<()>(|_| bail!("nope"))
                .unwrap_err()
                .to_string(),
            "nope"
        );
    }

    #[test]
    fn release_list_policy_keeps_bundle_and_index_signers_separate() {
        let raw: ToolVersionOptions = toml::from_str(
            r#"
issuer = "https://token.actions.githubusercontent.com"
identity = "https://github.com/jdx/packslip/.github/workflows/release.yml@refs/tags/v1.1.1"
identity_prefix = "https://github.com/jdx/packslip/.github/workflows/release.yml@"
list_identity_prefix = "https://github.com/jdx/packslip/.github/workflows/packslip-releases.yml@"
"#,
        )
        .unwrap();
        let opts = PackslipOptions::new(&raw);
        let bundle_pin = pin("packslip.dev", &opts).unwrap();
        let list_pin = bundle_pin.for_release_list(&opts).unwrap();
        let (Pin::Identity(bundle), Pin::Identity(list)) = (&bundle_pin, list_pin) else {
            panic!("expected keyless policies");
        };
        assert_eq!(bundle.identity, opts.identity());
        assert_eq!(bundle.identity_prefix, opts.identity_prefix());
        assert_eq!(list.issuer, bundle.issuer);
        assert_eq!(list.identity, None);
        assert_eq!(list.identity_prefix, raw.get_string("list_identity_prefix"));

        let mut raw = raw.clone();
        raw.opts.shift_remove("list_identity_prefix");
        let Pin::Identity(list) = bundle_pin
            .for_release_list(&PackslipOptions::new(&raw))
            .unwrap()
        else {
            panic!("expected keyless policy");
        };
        assert_eq!(&list, bundle);
    }

    #[test]
    fn identity_options_ignore_the_release_index_signer() {
        use crate::backend::static_helpers::test_identity_options;
        let backend = PackslipBackend::from_arg(BackendArg::from("packslip:packslip.dev/tool"));
        let identity = |options: &[(&str, &str)]| {
            test_identity_options(
                &backend,
                "1.0.0",
                &[
                    &[("issuer", "https://token.actions.githubusercontent.com")],
                    options,
                ]
                .concat(),
            )
        };
        let base = identity(&[]);
        assert_eq!(
            identity(&[(
                "list_identity_prefix",
                "https://github.com/jdx/packslip/.github/workflows/packslip-releases.yml@"
            )]),
            base
        );
        for (key, value) in [("variant", "gpu"), ("libc", "musl"), ("trust", "vendor")] {
            assert_ne!(
                identity(&[(key, value)]),
                base,
                "{key} changes what is installed"
            );
        }
    }

    #[test]
    fn release_list_policy_rejects_invalid_overrides() {
        let bundle = Pin::Identity(Policy::for_project("github.com/jdx/packslip").unwrap());
        for value in ["\"\"", "\"  \"", "true", "[]"] {
            let raw: ToolVersionOptions =
                toml::from_str(&format!("list_identity_prefix = {value}")).unwrap();
            assert!(
                bundle
                    .for_release_list(&PackslipOptions::new(&raw))
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("must be a non-empty string")
            );
        }
        let raw: ToolVersionOptions = toml::from_str(
            r#"list_identity_prefix = "https://github.com/jdx/packslip/.github/workflows/packslip-releases.yml@""#,
        )
        .unwrap();
        let opts = PackslipOptions::new(&raw);
        let Pin::Identity(list) = bundle.for_release_list(&opts).unwrap() else {
            panic!("expected keyless policy");
        };
        assert_eq!(
            list.issuer.as_deref(),
            Some("https://token.actions.githubusercontent.com")
        );
        let unpinned = Pin::Identity(Policy::default());
        assert!(
            unpinned
                .for_release_list(&opts)
                .err()
                .unwrap()
                .to_string()
                .contains("requires an issuer")
        );
        let key = Pin::Key(packslip::minisign::SecretKey::from_seed([7; 32]).public_key());
        assert!(
            key.for_release_list(&opts)
                .err()
                .unwrap()
                .to_string()
                .contains("cannot be combined with pubkey")
        );
    }

    fn artifact(name: &str, os: &str, arch: &str, libc: Option<&str>, format: &str) -> Artifact {
        Artifact {
            name: name.into(),
            os: Some(os.into()),
            arch: Some(arch.into()),
            libc: libc.map(str::to_string),
            variant: None,
            size: 1,
            url: Some(format!("https://example.com/{name}")),
            format: Some(format.into()),
            bin: vec![Bin::new("tool")],
            requires: None,
            provenance: vec![],
            extensions: Default::default(),
        }
    }

    fn linux() -> HostPlatform {
        HostPlatform {
            os: "linux".into(),
            arch: "x86_64".into(),
            libc: Some("gnu".into()),
            strict_libc: false,
        }
    }

    #[tokio::test]
    async fn latest_keeps_recommendation_separate_from_order_and_admission() {
        let versions = || {
            ["2.8.4", "3.0.0", "4.0.0-beta.1"]
                .into_iter()
                .map(|v| version_info(Some(v.into()), None, None).unwrap())
                .collect()
        };
        assert_eq!(
            latest_candidates(versions(), Some("2.8.4"), false, VersionOrder::Semver),
            ["2.8.4", "3.0.0"]
        );
        assert_eq!(
            latest_candidates(versions(), None, false, VersionOrder::Semver),
            ["3.0.0", "2.8.4"]
        );
        assert_eq!(
            latest_candidates(versions(), Some("9.0.0"), false, VersionOrder::Semver),
            ["3.0.0", "2.8.4"]
        );
        assert_eq!(
            latest_candidates(
                versions(),
                Some("4.0.0-beta.1"),
                false,
                VersionOrder::Semver
            ),
            ["3.0.0", "2.8.4"]
        );
        assert_eq!(
            latest_candidates(versions(), Some("2.8.4"), true, VersionOrder::Semver),
            ["2.8.4", "4.0.0-beta.1", "3.0.0"]
        );
        {
            let selected = first_eligible(
                latest_candidates(versions(), Some("2.8.4"), false, VersionOrder::Semver),
                |v| async move { Ok(v != "2.8.4") },
            )
            .await
            .unwrap();
            assert_eq!(selected.as_deref(), Some("3.0.0"));
        }
        let result = first_eligible(
            latest_candidates(versions(), Some("2.8.4"), false, VersionOrder::Semver),
            |_v| async { bail!("signature failure") },
        )
        .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("signature failure")
        );
        assert_eq!(
            first_eligible(
                latest_candidates(versions(), None, false, VersionOrder::Semver),
                |_v| async { Ok(false) }
            )
            .await
            .unwrap(),
            None
        );
    }

    #[test]
    fn a_merged_listing_keeps_each_listing_in_its_own_order() {
        let listing = |versions: &[&str]| -> Vec<VersionInfo> {
            versions
                .iter()
                .map(|v| version_info(Some(v.to_string()), None, None).unwrap())
                .collect()
        };
        let merged = |asset_listing: &[&str], catalog: &[&str]| -> Vec<String> {
            merge_listings(listing(asset_listing), listing(catalog))
                .into_iter()
                .map(|v| v.version)
                .collect()
        };
        // the catalog is ahead, the usual case right after a release
        assert_eq!(
            merged(&["1.0.0", "1.1.0"], &["1.0.0", "1.1.0", "1.2.0"]),
            ["1.0.0", "1.1.0", "1.2.0"]
        );
        // the catalog is ahead, reaches further back, and fills a gap
        assert_eq!(
            merged(
                &["1.0.0", "1.2.0"],
                &["0.9.0", "1.0.0", "1.1.0", "1.2.0", "1.3.0"]
            ),
            ["0.9.0", "1.0.0", "1.1.0", "1.2.0", "1.3.0"]
        );
        // the asset listing is ahead, and the catalog adds nothing
        assert_eq!(
            merged(&["1.0.0", "1.1.0", "1.2.0"], &["1.0.0", "1.1.0"]),
            ["1.0.0", "1.1.0", "1.2.0"]
        );
        assert_eq!(merged(&[], &["1.0.0", "1.1.0"]), ["1.0.0", "1.1.0"]);
        // a version both have keeps the asset listing's entry, and with it the
        // release that carries the packslip, whatever the catalog says of it
        let entry = |release_url: Option<&str>| VersionInfo {
            release_url: release_url.map(str::to_string),
            ..version_info(Some("1.0.0".into()), None, None).unwrap()
        };
        for catalog in [entry(None), entry(Some("catalog"))] {
            let merged = merge_listings(vec![entry(Some("asset listing"))], vec![catalog]);
            assert_eq!(merged.len(), 1);
            assert_eq!(merged[0].release_url.as_deref(), Some("asset listing"));
        }
    }

    #[test]
    fn the_listing_date_holds_back_only_what_is_dated_too_new() {
        let listed = |version: &str, date: Option<&str>| {
            version_info(Some(version.into()), date.map(Into::into), None).unwrap()
        };
        let (kept, held_back) = split_by_listing_date(
            vec![
                listed("1.0.0", Some("2026-01-01T00:00:00Z")),
                listed("1.1.0", None),
                listed("1.2.0", Some("2026-03-01T00:00:00Z")),
            ],
            "2026-02-01T00:00:00Z".parse().unwrap(),
        );
        let kept: Vec<_> = kept.into_iter().map(|v| v.version).collect();
        // Without a date, the verified time decides.
        assert_eq!(kept, ["1.0.0", "1.1.0"]);
        assert_eq!(held_back, ["1.2.0"]);
    }

    #[test]
    fn a_skipped_recommendation_says_which_reason_applies() {
        let published: Vec<VersionInfo> = ["1.0.0", "2.0.0-rc.1"]
            .into_iter()
            .map(|v| version_info(Some(v.into()), None, None).unwrap())
            .collect();
        let withdrawn = ["1.1.0".to_string()];
        let reason = |preferred| recommendation_skip_reason(preferred, &published, &withdrawn);
        assert_eq!(reason("1.1.0"), "its vendor withdrew it");
        assert_eq!(reason("2.0.0-rc.1"), "it is a prerelease");
        assert_eq!(reason("1.2.0"), "the version listing does not have it yet");
    }

    #[test]
    fn github_latest_is_project_specific_and_supports_list_tag_mappings() {
        let mut release: github::GithubRelease = serde_json::from_value(serde_json::json!({
            "tag_name": "v2.8.4", "draft": false, "prerelease": false,
            "created_at": "2026-01-01T00:00:00Z", "assets": []
        }))
        .unwrap();
        assert_eq!(
            github_recommendation("github.com/o/r/sub", &release, None),
            None
        );
        release.assets.push(serde_json::from_value(serde_json::json!({
            "name": "packslip.sub.sigstore.json", "browser_download_url": "https://x/p.json", "url": "https://api.github.com/assets/1", "size": 1
        })).unwrap());
        assert_eq!(
            github_recommendation("github.com/o/r/sub", &release, None).as_deref(),
            Some("2.8.4")
        );
        release.tag_name = "custom-tag".into();
        let list: ReleaseListStatement = serde_json::from_value(serde_json::json!({
            "_type": "https://in-toto.io/Statement/v1", "subject": [], "predicateType": "https://packslip.dev/releases/v1",
            "predicate": {"project": "github.com/o/r/sub", "generated_at": "2026-01-01T00:00:00Z",
            "expires_at": "2027-01-01T00:00:00Z", "sequence": 1,
            "identity": {"scheme": "sigstore-key", "key_id": "key"},
            "releases": [{"version": "2.8.4", "tag": "custom-tag", "published_at": "2026-01-01T00:00:00Z", "packslip": "https://x/p.json"}]}
        })).unwrap();
        assert_eq!(
            github_recommendation("github.com/o/r/sub", &release, Some(&list)).as_deref(),
            Some("2.8.4")
        );
    }

    #[test]
    fn age_is_checked_against_the_authenticated_log_time() {
        let before = Some("2026-09-03T00:00:00Z".parse().unwrap());
        let old = "2026-09-01T00:00:00Z";
        let new = "2026-09-04T00:00:00Z";
        for allow_unlogged in [false, true] {
            assert!(check_verified_age(Some(new), old, allow_unlogged, before).is_err());
            assert!(check_verified_age(Some(old), new, allow_unlogged, before).is_ok());
            assert!(check_verified_age(Some(new), old, allow_unlogged, None).is_ok());
            assert!(check_verified_age(Some("invalid"), old, allow_unlogged, before).is_err());
            assert!(
                check_verified_age(Some("2026-09-03T00:00:00Z"), old, allow_unlogged, before)
                    .is_ok()
            );
            assert!(check_verified_age(None, new, allow_unlogged, before).is_err());
        }
        // Only a bundle the user agreed to take unlogged is dated by its
        // manifest. A logged bundle whose entry carries no time has nothing
        // else to go by, so it is too new for a cutoff.
        assert!(check_verified_age(None, old, true, before).is_ok());
        let err = check_verified_age(None, old, false, before).unwrap_err();
        assert!(
            err.to_string().contains("no transparency-log time"),
            "{err}"
        );
        assert!(verified_age_allowed(None, old, true, before).unwrap());
        assert!(!verified_age_allowed(None, old, false, before).unwrap());
        assert!(check_verified_age(None, old, false, None).is_ok());
    }

    #[test]
    fn release_url_tags_round_trip_through_the_catalog() {
        assert_eq!(
            release_url_tag("https://github.com/jdx/usage/releases/tag/v6.11.0").as_deref(),
            Some("v6.11.0")
        );
        assert_eq!(
            release_url_tag("https://github.com/o/r/releases/tag/sub%2Fv1.0.0").as_deref(),
            Some("sub/v1.0.0")
        );
        assert_eq!(
            release_url_tag("https://github.com/o/r/releases/tag/"),
            None
        );
        assert_eq!(release_url_tag("https://github.com/o/r"), None);
    }

    #[test]
    fn project_names() {
        assert_eq!(
            project_name("github.com/jdx/mise").unwrap(),
            "github.com/jdx/mise"
        );
        assert_eq!(project_name("jdx/mise").unwrap(), "github.com/jdx/mise");
        assert_eq!(
            project_name("oxc-project/oxc/oxlint").unwrap(),
            "github.com/oxc-project/oxc/oxlint"
        );
        assert_eq!(project_name("mise.jdx.dev").unwrap(), "mise.jdx.dev");
        assert!(project_name("mise").is_err());
        assert!(project_name("GitHub.com/jdx/mise").is_err());
        assert_eq!(bundle_name("github.com/jdx/mise"), "packslip.sigstore.json");
        assert_eq!(
            bundle_name("github.com/biomejs/biome/crates/cli"),
            "packslip.crates-cli.sigstore.json"
        );
        assert_eq!(
            well_known_url("mise.jdx.dev"),
            "https://mise.jdx.dev/.well-known/packslip.json"
        );
        assert_eq!(
            well_known_url("jdx.dev/mise"),
            "https://jdx.dev/.well-known/packslip/mise.json"
        );
    }

    #[test]
    fn versions_come_from_tags_through_the_crate() {
        assert_eq!(
            tag_version("v1.2.3", "github.com/o/r").as_deref(),
            Some("1.2.3")
        );
        assert_eq!(
            tag_version("jq-1.7.1", "github.com/jqlang/jq").as_deref(),
            Some("1.7.1")
        );
        assert_eq!(
            tag_version("oxlint_v1.0.0", "github.com/oxc-project/oxc/oxlint").as_deref(),
            Some("1.0.0")
        );
        assert_eq!(
            tag_version("v4.1", "github.com/o/r").as_deref(),
            Some("4.1.0"),
            "loose spellings are normalized"
        );
        assert_eq!(tag_version("nightly-20260904", "github.com/o/r"), None);
        assert!(version_info(None, None, None).is_none());
    }

    #[test]
    fn host_platforms() {
        let host = HostPlatform::from_platform(&Platform {
            os: "macos".into(),
            arch: "arm64".into(),
            qualifier: None,
        });
        assert_eq!(host.os, "darwin");
        assert_eq!(host.arch, "aarch64");
        assert_eq!(host.libc, None);
        let host = HostPlatform::from_platform(&Platform {
            os: "linux".into(),
            arch: "x64".into(),
            qualifier: Some("musl".into()),
        });
        assert_eq!(host.libc.as_deref(), Some("musl"));
        assert_eq!(linux().libc.as_deref(), Some("gnu"));
        assert_eq!(linux().as_host().libc, Some("gnu"));
    }

    #[test]
    fn tool_libc_option_chooses_the_linux_build() {
        let platform = |key: &str| Platform::parse(key).unwrap();
        let musl_on_gnu = HostPlatform::for_tool(&platform("linux-x64"), Some("musl"));
        assert_eq!(musl_on_gnu.libc.as_deref(), Some("musl"));
        assert!(musl_on_gnu.strict_libc);
        let gnu = HostPlatform::for_tool(&platform("linux-x64"), Some("gnu"));
        assert_eq!(gnu.libc.as_deref(), Some("gnu"));
        assert!(gnu.strict_libc);
        // No option keeps the host as it was, fallbacks included.
        assert_eq!(
            HostPlatform::for_tool(&platform("linux-x64"), None),
            HostPlatform::from_platform(&platform("linux-x64"))
        );
        // A musl platform stays musl, and macOS has no libc to choose.
        let gnu_on_musl = HostPlatform::for_tool(&platform("linux-x64-musl"), Some("gnu"));
        assert_eq!(gnu_on_musl.libc.as_deref(), Some("musl"));
        assert!(!gnu_on_musl.strict_libc);
        let mac = HostPlatform::for_tool(&platform("macos-arm64"), Some("musl"));
        assert_eq!(mac.libc, None);
        assert!(!mac.strict_libc);

        let gnu_build = artifact("t-gnu.tar.xz", "linux", "x86_64", Some("gnu"), "tar.xz");
        let musl_build = artifact("t-musl.tar.xz", "linux", "x86_64", Some("musl"), "tar.xz");
        let both = vec![gnu_build.clone(), musl_build.clone()];
        assert_eq!(
            select_artifact(&both, &musl_on_gnu, None).unwrap().name,
            "t-musl.tar.xz"
        );
        assert_eq!(
            select_artifact(&both, &linux(), None).unwrap().name,
            "t-gnu.tar.xz",
            "without the option a gnu host keeps the gnu build"
        );
        // With `libc = "glibc"`, a release with only a musl build is refused
        // instead of falling back to it.
        let musl_only = vec![musl_build];
        let err = select_artifact(&musl_only, &gnu, None).unwrap_err();
        assert!(err.to_string().contains("`libc` option"), "{err}");
        assert!(err.is::<NoHostArtifact>());
        let gnu_only = vec![gnu_build];
        assert!(select_artifact(&gnu_only, &musl_on_gnu, None).is_err());
    }

    #[tokio::test]
    async fn tool_libc_option_skips_the_glibc_floor_fallback() {
        let mut gnu_with_floor = artifact("t-gnu.tar.xz", "linux", "x86_64", Some("gnu"), "tar.xz");
        gnu_with_floor.requires = Some(packslip::model::Requires {
            // No glibc meets this, so only the option keeps the gnu build.
            glibc_min: Some("999.0".into()),
            ..Default::default()
        });
        let artifacts = vec![
            gnu_with_floor,
            artifact("t-musl.tar.xz", "linux", "x86_64", Some("musl"), "tar.xz"),
        ];
        let gnu = HostPlatform::for_tool(&Platform::parse("linux-x64").unwrap(), Some("gnu"));
        assert_eq!(
            select_compatible_artifact(&artifacts, &gnu, None, false)
                .await
                .unwrap()
                .name,
            "t-gnu.tar.xz"
        );
    }

    #[test]
    fn tool_libc_option_is_validated_and_locked() {
        let backend = PackslipBackend::from_arg(BackendArg::from("packslip:packslip.dev/tool"));
        let request = |libc: &str| {
            let raw: ToolVersionOptions = toml::from_str(&format!("libc = {libc}")).unwrap();
            ToolRequest::new_with_options(
                backend.ba.clone(),
                "1.0.0",
                raw,
                crate::toolset::ToolSource::Unknown,
            )
            .unwrap()
        };
        let target = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        let options = backend
            .resolve_lockfile_options(&request("\"glibc\""), &target)
            .unwrap();
        assert_eq!(options.get("libc").map(String::as_str), Some("gnu"));
        let err = backend
            .resolve_lockfile_options(&request("\"uclibc\""), &target)
            .unwrap_err();
        assert!(
            err.to_string().contains("invalid packslip `libc` option"),
            "{err}"
        );
    }

    #[test]
    fn selects_the_one_artifact_for_the_host() {
        let artifacts = vec![
            artifact("t-darwin-arm64.tar.xz", "darwin", "aarch64", None, "tar.xz"),
            artifact(
                "t-linux-x64.tar.gz",
                "linux",
                "x86_64",
                Some("gnu"),
                "tar.gz",
            ),
            artifact(
                "t-linux-x64.tar.xz",
                "linux",
                "x86_64",
                Some("gnu"),
                "tar.xz",
            ),
            artifact(
                "t-linux-x64-musl.tar.xz",
                "linux",
                "x86_64",
                Some("musl"),
                "tar.xz",
            ),
            artifact("t-linux-x64.deb", "linux", "x86_64", Some("gnu"), "deb"),
        ];
        let picked = select_artifact(&artifacts, &linux(), None).unwrap();
        assert_eq!(picked.name, "t-linux-x64.tar.xz", "best format wins");
        let musl = HostPlatform {
            libc: Some("musl".into()),
            ..linux()
        };
        assert_eq!(
            select_artifact(&artifacts, &musl, None).unwrap().name,
            "t-linux-x64-musl.tar.xz"
        );
        let mac = HostPlatform {
            os: "darwin".into(),
            arch: "aarch64".into(),
            libc: None,
            strict_libc: false,
        };
        assert_eq!(
            select_artifact(&artifacts, &mac, None).unwrap().name,
            "t-darwin-arm64.tar.xz"
        );
        let windows = HostPlatform {
            os: "windows".into(),
            arch: "x86_64".into(),
            libc: None,
            strict_libc: false,
        };
        let err = select_artifact(&artifacts, &windows, None).unwrap_err();
        assert!(
            err.to_string().contains("no artifact for windows/x86_64"),
            "{err}"
        );
        let target = PlatformTarget::new(if cfg!(windows) {
            Platform::parse("macos-x64").unwrap()
        } else {
            Platform::parse("windows-x64").unwrap()
        });
        let host = HostPlatform::from_platform(&target.platform);
        let err = select_artifact(&artifacts, &host, None).unwrap_err();
        let err = lock_artifact_error(err, &target);
        assert!(matches!(
            err.downcast_ref::<crate::errors::Error>(),
            Some(crate::errors::Error::UnsupportedTarget(message))
                if message.contains("no artifact")
        ));

        let current = PlatformTarget::new(Platform::current());
        let err = lock_artifact_error(
            NoHostArtifact {
                message: "no current artifact".into(),
                other_variant: false,
            }
            .into(),
            &current,
        );
        assert!(!matches!(
            err.downcast_ref::<crate::errors::Error>(),
            Some(crate::errors::Error::UnsupportedTarget(_))
        ));

        // Two artifacts that tie are refused, and a variant picks one.
        let mut fips = artifact(
            "t-fips-linux-x64.tar.xz",
            "linux",
            "x86_64",
            Some("gnu"),
            "tar.xz",
        );
        fips.variant = Some("fips".into());
        let with_variant = vec![artifacts[2].clone(), fips.clone()];
        assert_eq!(
            select_artifact(&with_variant, &linux(), Some("fips"))
                .unwrap()
                .name,
            "t-fips-linux-x64.tar.xz"
        );
        assert_eq!(
            select_artifact(&with_variant, &linux(), None).unwrap().name,
            "t-linux-x64.tar.xz"
        );
        let only_variants = vec![fips];
        let err = select_artifact(&only_variants, &linux(), None).unwrap_err();
        assert!(
            err.to_string().contains("set `variant` to one of fips"),
            "{err}"
        );
        // An install reports a release without a build for the host as such,
        // but not one whose build needs another `variant`.
        let unsupported = |err| {
            matches!(
                install_artifact_error(err).downcast_ref::<crate::errors::Error>(),
                Some(crate::errors::Error::UnsupportedTarget(_))
            )
        };
        assert!(!unsupported(err));
        assert!(!unsupported(
            select_artifact(&with_variant, &linux(), Some("gone")).unwrap_err()
        ));
        assert!(unsupported(
            select_artifact(&artifacts, &host, None).unwrap_err()
        ));
        let tie = vec![
            artifacts[2].clone(),
            artifact(
                "t-other-linux-x64.tar.xz",
                "linux",
                "x86_64",
                Some("gnu"),
                "tar.xz",
            ),
        ];
        let err = select_artifact(&tie, &linux(), None).unwrap_err();
        assert!(err.to_string().contains("will not guess"), "{err}");
        let target = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        let err = lock_artifact_error(err, &target);
        assert!(!matches!(
            err.downcast_ref::<crate::errors::Error>(),
            Some(crate::errors::Error::UnsupportedTarget(_))
        ));

        // A gnu host with no gnu build takes the static musl build; a
        // host that reports no libc takes only artifacts naming none.
        let musl_only = vec![artifacts[3].clone()];
        assert_eq!(
            select_artifact(&musl_only, &linux(), None).unwrap().name,
            "t-linux-x64-musl.tar.xz"
        );
        let no_libc = HostPlatform {
            libc: None,
            ..linux()
        };
        assert!(select_artifact(&musl_only, &no_libc, None).is_err());

        // A GNU build's declared glibc floor can make the matching static
        // musl build the compatible choice on an older glibc host.
        let mut gnu_with_floor = artifacts[2].clone();
        gnu_with_floor.requires = Some(packslip::model::Requires {
            glibc_min: Some("2.39".into()),
            ..Default::default()
        });
        let glibc_fallbacks = vec![gnu_with_floor, artifacts[3].clone()];
        assert_eq!(
            select_glibc_fallback(
                &glibc_fallbacks,
                &linux(),
                None,
                &glibc_fallbacks[0],
                "2.38",
                "2.39",
            )
            .unwrap()
            .name,
            "t-linux-x64-musl.tar.xz"
        );
        assert_eq!(
            select_glibc_fallback(
                &glibc_fallbacks,
                &linux(),
                None,
                &glibc_fallbacks[0],
                "2.39",
                "2.39",
            )
            .unwrap()
            .name,
            "t-linux-x64.tar.xz"
        );

        // A universal or portable artifact fits, and a build for the host
        // beats it; a compressed bare executable is installable.
        let mut universal = artifact("t-darwin.tar.xz", "darwin", "", None, "tar.xz");
        universal.arch = None;
        let mut jar = artifact("t.jar", "", "", None, "zip");
        jar.os = None;
        jar.arch = None;
        let mut bare = artifact("t-linux-x64.gz", "linux", "x86_64", Some("gnu"), "gz");
        bare.bin = vec![Bin::named("t-linux-x64", "t")];
        let mixed = vec![universal, jar.clone(), bare.clone()];
        assert_eq!(
            select_artifact(&mixed, &mac, None).unwrap().name,
            "t-darwin.tar.xz"
        );
        assert_eq!(
            select_artifact(&mixed, &linux(), None).unwrap().name,
            "t-linux-x64.gz"
        );
        assert_eq!(
            select_artifact(&[jar], &windows, None).unwrap().name,
            "t.jar"
        );
        assert_eq!(
            packslip::model::bare_file_name(&bare.name, "gz"),
            "t-linux-x64",
            "what the bin entry's path must be"
        );
    }

    #[test]
    fn lock_entry_pins_the_exact_artifact() {
        let digest = "a".repeat(64);
        let statement: Statement = serde_json::from_value(serde_json::json!({
            "_type": "https://in-toto.io/Statement/v1",
            "subject": [{"name": "t-musl.tar.xz", "digest": {"sha256": digest}}],
            "predicateType": "https://packslip.dev/release/v1",
            "predicate": {
                "project": "github.com/o/r",
                "version": "1.0.0",
                "published_at": "2026-09-01T00:00:00Z",
                "source": {"repo": "https://github.com/o/r", "commit": "cccccccccccccccccccccccccccccccccccccccc"},
                "artifacts": [
                    {"name": "t-gnu.tar.xz", "os": "linux", "arch": "x86_64", "libc": "gnu", "size": 1, "url": "https://example.com/t-gnu.tar.xz", "format": "tar.xz", "bin": ["t"]},
                    {"name": "t-musl.tar.xz", "os": "linux", "arch": "x86_64", "libc": "musl", "size": 1, "url": "https://example.com/t-musl.tar.xz", "format": "tar.xz", "bin": ["t"]}
                ],
                "identity": {"scheme": "sigstore-key", "key_id": "key"}
            }
        }))
        .unwrap();
        let info = PlatformInfo {
            checksum: Some(format!("sha256:{digest}")),
            url: Some("https://example.com/t-musl.tar.xz".into()),
            ..Default::default()
        };

        assert_eq!(
            select_locked_artifact(&statement, Some(&info))
                .unwrap()
                .name,
            "t-musl.tar.xz"
        );
        let mismatched = PlatformInfo {
            checksum: Some(format!("sha256:{}", "b".repeat(64))),
            ..info
        };
        assert!(select_locked_artifact(&statement, Some(&mismatched)).is_none());
    }

    #[test]
    fn an_ambiguous_musl_fallback_is_not_an_ineligible_host() {
        let artifacts = [
            artifact("a.tar.xz", "linux", "x86_64", Some("musl"), "tar.xz"),
            artifact("b.tar.xz", "linux", "x86_64", Some("musl"), "tar.xz"),
        ];
        let err = select_artifact(&artifacts, &linux(), None).unwrap_err();
        assert!(!err.is::<NoHostArtifact>());
        assert!(err.to_string().contains("will not guess"));
    }

    #[test]
    fn locates_bins_with_or_without_a_stripped_top_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(root.join("bin/tool"), b"").unwrap();
        std::fs::write(root.join("bare"), b"").unwrap();
        assert_eq!(
            locate_in_install(root, "bin/tool"),
            Some(root.join("bin/tool"))
        );
        assert_eq!(
            locate_in_install(root, "tool-1.0/bin/tool"),
            Some(root.join("bin/tool")),
            "a lone top-level directory was stripped on extraction"
        );
        assert_eq!(locate_in_install(root, "bare"), Some(root.join("bare")));
        assert_eq!(locate_in_install(root, "missing"), None);
        assert_eq!(locate_in_install(root, "../bare"), None);
        assert_eq!(locate_in_install(root, "/etc/passwd"), None);
        assert_eq!(locate_in_install(root, "bin\\tool"), None);
        assert_eq!(locate_in_install(root, "bin/./tool"), None);
        assert!(is_safe_relative("share/zsh/site-functions/_tool"));
        for bad in ["", "/x", "a//b", "a/../b", "a/./b", "a\\b", "..", "."] {
            assert!(!is_safe_relative(bad), "{bad:?}");
        }
        assert_eq!(
            locate_in_install(root, "bin"),
            None,
            "a directory is not a bin"
        );
        assert_eq!(locate_dir_in_install(root, "bin"), Some(root.join("bin")));
        assert_eq!(
            locate_dir_in_install(root, "top/bin"),
            Some(root.join("bin"))
        );
        assert_eq!(
            locate_dir_in_install(root, "bare"),
            None,
            "a file is not a dir"
        );
    }

    #[test]
    fn links_bins_under_platform_executable_names() {
        let bins_dir = Path::new("install").join(MISE_BINS_DIR);
        let expected = if cfg!(windows) {
            bins_dir.join("tool.exe")
        } else {
            bins_dir.join("tool")
        };
        assert_eq!(bin_link_path(&bins_dir, "tool"), expected);
    }

    #[test]
    fn links_bins_under_the_unpack_targets_executable_names() {
        use crate::backend::static_helpers::for_target;
        let bins_dir = Path::new("install").join(MISE_BINS_DIR);
        let target = |platform| PlatformTarget::new(Platform::parse(platform).unwrap());
        assert_eq!(
            for_target(&target("windows-x64"), || bin_link_path(&bins_dir, "tool")),
            bins_dir.join("tool.exe")
        );
        assert_eq!(
            for_target(&target("linux-x64"), || bin_link_path(&bins_dir, "tool")),
            bins_dir.join("tool")
        );
    }
}

#[cfg(test)]
mod tree_tests {
    use super::*;

    #[test]
    fn packslip_records_install_trees() {
        let backend =
            PackslipBackend::from_arg(BackendArg::from("packslip:github.com/jdx/packslip"));
        let tv = crate::backend::static_helpers::test_tool_version(&backend, "0.2.0", &[]);
        assert!(backend.records_install_tree(&tv));
    }

    #[cfg(unix)]
    #[test]
    fn listed_packslip_tree_hashes_files_the_statement_wrote() {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;

        let data = b"#!/bin/sh\necho packslip\n";
        let mut builder = jdx_tar::Builder::new(Vec::new());
        let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::File);
        header.set_mode(0o755);
        header.set_size(data.len() as u64);
        builder
            .append_data(&mut header, "bin/packslip", data.as_slice())
            .unwrap();
        let tar = builder.into_inner().unwrap();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&tar).unwrap();
        let bytes = encoder.finish().unwrap();

        let list = mise_archive_list::list(mise_archive_list::Format::TarGz, &bytes).unwrap();
        let stand_in = mise_archive_list::stand_in(0, &list).unwrap();
        let mut archive = jdx_tar::Archive::new(flate2::read::GzDecoder::new(stand_in.as_slice()));
        let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
        let mut placeholder = Vec::new();
        entry.read_to_end(&mut placeholder).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let listed = dir.path().join("listed");
        for (root, contents) in [(&real, data.as_slice()), (&listed, placeholder.as_slice())] {
            std::fs::create_dir_all(root.join("bin")).unwrap();
            std::fs::write(root.join("bin/packslip"), contents).unwrap();
            std::fs::set_permissions(
                root.join("bin/packslip"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            std::fs::write(root.join(STATEMENT_FILE), b"{\"project\":\"example\"}").unwrap();
            std::fs::write(root.join(SELECTED_ARTIFACT_FILE), b"packslip.tar.gz").unwrap();
        }

        assert!(
            crate::install_tree::digest_listed(
                &listed,
                std::slice::from_ref(&list),
                crate::install_tree::Rule::Unix
            )
            .is_err()
        );
        assert_eq!(
            crate::install_tree::digest(&real, crate::install_tree::Rule::Unix).unwrap(),
            crate::install_tree::digest_listed_with_local_files(
                &listed,
                std::slice::from_ref(&list),
                crate::install_tree::Rule::Unix,
            )
            .unwrap()
        );
        let backend =
            PackslipBackend::from_arg(BackendArg::from("packslip:github.com/jdx/packslip"));
        assert_eq!(
            backend
                .digest_listed_tree(
                    &listed,
                    std::slice::from_ref(&list),
                    crate::install_tree::Rule::Unix
                )
                .unwrap(),
            crate::install_tree::digest(&real, crate::install_tree::Rule::Unix).unwrap()
        );
    }
}
