use crate::args::BackendArg;
use crate::backend::backend_type::BackendType;
use crate::backend::options::BackendOptions;
use crate::backend::platform_target::PlatformTarget;
use crate::backend::static_helpers::{lock_url, with_login_of};
use crate::backend::{MISE_BINS_DIR, VersionInfo, runtime_path_for_install_path};
use crate::config::Config;
use crate::config::Settings;
use crate::file::ExtractLimit;
use crate::http::decode_limit::{
    Compression, DecodeBudget, DecodeFailure, DecodeLimits, DecodePlan, bound_decoding,
};
use crate::http::{HTTP, HTTP_FETCH, apply_url_replacements};
use crate::install_context::InstallContext;
use crate::lockfile::{Lockfile, PlatformInfo};
use crate::toolset::{ToolVersion, ToolVersionOptions};
use crate::{backend::Backend, dirs, parallel};
use crate::{file, hash};
use async_trait::async_trait;
use base64::{Engine, prelude::BASE64_STANDARD};
use http::header::{
    ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, HeaderValue, TRANSFER_ENCODING,
};
use http::{Extensions, Method, StatusCode};
use itertools::Itertools;
use jdx_err::{Result, WrapErr};
use mise_util::untrusted_hosts::{current_tool_scope, in_tool_scope};
use rattler::install::{InstallDriver, InstallOptions, PythonInfo, link_package};
use rattler_conda_types::package::{
    IndexJson, LinkJson, NoArchLinks, PackageFile, PathType, PathsJson, PythonEntryPoints,
};
use rattler_conda_types::{
    Channel, ChannelConfig, GenericVirtualPackage, MatchSpec, Matches, PackageRecord,
    ParseStrictness, RepoDataRecord, Subdir as CondaPlatform, prefix::Prefix,
    prefix_record::PathsEntry,
};
use rattler_repodata_gateway::{Gateway, RepoData};
use rattler_solve::{
    ChannelPriority, RepoDataIter, SolveError, SolveStrategy, SolverImpl, SolverTask,
    resolvo::Solver as ResolvoSolver,
};
use rattler_virtual_packages::{VirtualPackageOverrides, VirtualPackages};
use reqwest_middleware::{ClientBuilder as MiddlewareClientBuilder, Middleware, Next};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// Where rattler links the files of a package whose path an earlier package already owns,
/// as `__clobbers__/<package name>/<path>` (its `CLOBBERS_DIR_NAME`, which is not exported).
const CLOBBERS_DIR: &str = "__clobbers__";

/// The prefix of the directory each install keeps its own archives in, in the
/// conda data dir.
const PRIVATE_ARCHIVE_DIR_PREFIX: &str = ".install-";

/// The package search of the site that hosts conda-forge and most other channels.
const ANACONDA_SEARCH_URL: &str = "https://api.anaconda.org/search";

/// How long after its last write an install's directory is left behind, well
/// past the time any install takes to download and extract its archives.
const PRIVATE_ARCHIVE_DIR_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Conda package info stored in the shared conda-packages section of lockfiles
#[derive(Debug, Clone, Serialize, Deserialize, Eq)]
pub struct CondaPackageInfo {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    /// The checksum is the sha256 of a download, not one the channel gave:
    /// it does not replace a pin `mise.lock` has, which is checked instead.
    #[serde(skip)]
    pub computed: bool,
}

/// Two records are the same when they name the same archive and pin, however
/// the checksum was found: `computed` is never written to `mise.lock`.
impl PartialEq for CondaPackageInfo {
    fn eq(&self, other: &Self) -> bool {
        self.url == other.url && self.checksum == other.checksum
    }
}

/// A package linked into the prefix: what it is and the files it put there.
struct InstalledPackage {
    index: IndexJson,
    paths: Vec<PathsEntry>,
}

/// The `extract_max_ratio` limit of one install. The solve chooses how many packages
/// an environment has, so they share the limit for their archives' combined size. It
/// is counted for two things, because the second can be far more than the first.
struct InstallLimit {
    /// The tar streams the packages decode to, which rattler unpacks.
    unpacked: ExtractLimit,
    /// What linking the unpacked packages into the environment writes.
    linked: ExtractLimit,
}

impl InstallLimit {
    fn for_archives(archives: &[PathBuf]) -> Result<Self> {
        Ok(Self::of(ExtractLimit::for_inputs(archives)?))
    }

    fn of(limit: ExtractLimit) -> Self {
        Self {
            unpacked: limit.clone(),
            linked: limit,
        }
    }
}

#[derive(Debug)]
pub(crate) struct CondaBackend {
    ba: Arc<BackendArg>,
}

#[derive(Debug, Clone, Copy)]
struct CondaOptions<'a> {
    values: BackendOptions<'a>,
}

/// Does for rattler's repodata requests what [`crate::http::Client`] does for mise's
/// own: applies `url_replacements`, then netrc, and bounds what a response
/// decompresses to.
#[derive(Debug)]
struct HttpPolicyMiddleware {
    /// The safe mode scope of the tool the gateway was made for. rattler fetches on
    /// tasks it spawns, which the scope does not pass to.
    tool_scope: Option<bool>,
    /// What the responses to the gateway's requests may decompress to between them.
    budget: Arc<DecodeBudget>,
}

/// A `url_replacements` rewrite that [`HttpPolicyMiddleware`] refused to send.
///
/// `reqwest_middleware` wants a `std::error::Error`, which `jdx_err::Report` is not.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct UrlReplacementRefused(String);

/// A response that [`HttpPolicyMiddleware`] did not hand to rattler.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ResponseRefused(String);

/// The names rattler fetches the whole index of a subdir under (its
/// `Variant::file_name`), as they are or with `.zst` or `.bz2` added.
const REPODATA_FILES: [&str; 3] = [
    "repodata.json",
    "repodata_from_packages.json",
    "current_repodata.json",
];

/// What rattler's repodata gateway does with the body of `response`, the
/// answer to its `method` request for `requested`, so that [`bound_decoding`]
/// can count what rattler will decompress. The gateway chooses by the URL it
/// asked for, not by the one that answered.
///
/// - The index of a subdir (`repodata.json`, `.zst`, `.bz2`) is streamed to a
///   file in the cache when the status is a success, through a gzip decoder
///   when the response says it was sent as gzip and then through the decoder
///   for the file's suffix. With any other status, such as a redirect that
///   was not followed, its body is read into memory as it is, for rattler's
///   message.
/// - A `.zst` under any other name is read into memory and decompressed
///   there: the shard index (`repodata_shards.msgpack.zst`), a shard
///   (`<sha256>.msgpack.zst`), `run_exports.json.zst`.
/// - Anything else is read into memory as it is, as is the body of an error
///   status, which rattler quotes in its message.
///
/// The answer to a HEAD, and a 304, have no body. Their headers describe the
/// one they stand for, so they are not read as saying anything of this one.
///
/// The gateway can also download a package a spec names by URL. mise builds
/// its specs from names and versions only, so there is no such request; one
/// would be held to the limit of a body that is read into memory.
///
/// Fails for a `Content-Encoding` of `gzip` or `zstd` that rattler will not
/// decode. mise's client decoded those two for rattler until it was told to
/// decode nothing; the request asked for neither, and rattler could not read
/// the body. Any other value is left to rattler, as it always was: a server
/// may send `x-bzip2` with a `.bz2`.
fn repodata_decode_plan(
    method: &Method,
    requested: &url::Url,
    response: &reqwest::Response,
) -> Result<DecodePlan, DecodeFailure> {
    let (status, headers) = (response.status(), response.headers());
    let name = requested
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or_default();
    let (stem, file) = match name.rsplit_once('.') {
        Some((stem, "zst")) => (stem, Some(Compression::Zstd)),
        Some((stem, "bz2")) => (stem, Some(Compression::Bzip2)),
        _ => (name, None),
    };
    let mut plan = DecodePlan {
        layers: vec![],
        in_memory: true,
        bodiless: method == Method::HEAD || status == StatusCode::NOT_MODIFIED,
    };
    if status.is_client_error() || status.is_server_error() {
        return Ok(plan);
    }
    // rattler streams the index of a subdir from a success only. It quotes
    // the body of any other status in its message, and reads none of a 304.
    let index = REPODATA_FILES.contains(&stem);
    let streamed = index && status.is_success() && !plan.bodiless;
    if index && !streamed {
        return Ok(plan);
    }
    plan.in_memory = !streamed;
    // As rattler's `Encoding::from(&Response)` reads it, which it does for
    // the index of a subdir only.
    let sent_as_gzip = [CONTENT_ENCODING, TRANSFER_ENCODING]
        .iter()
        .any(|header| headers.get_all(header).iter().any(|value| value == "gzip"));
    if streamed && sent_as_gzip {
        plan.layers.push(Compression::Gzip);
    }
    if !plan.bodiless
        && let Some(encoding) = headers
            .get_all(CONTENT_ENCODING)
            .iter()
            .find(|value| (*value == "gzip" && !streamed) || *value == "zstd")
    {
        return Err(DecodeFailure::unrequested_encoding(
            response.url(),
            encoding,
        ));
    }
    if streamed {
        plan.layers.extend(file);
    } else if file == Some(Compression::Zstd) {
        plan.layers.push(Compression::Zstd);
    }
    Ok(plan)
}

/// Apply `url_replacements` to a repodata/package request, applying the same credential
/// rules [`crate::http::Client`] applies to a rewritten URL: refuse a transport downgrade
/// that would expose credentials, then drop credentials scoped to the original host.
///
/// Rattler drives its own client, so these requests never reach `crate::http::Client` and
/// would otherwise bypass both rules.
fn rewrite_request_url(
    request: &mut reqwest::Request,
    rewriter: impl FnOnce(&mut url::Url),
) -> Result<()> {
    let original = request.url().clone();
    rewriter(request.url_mut());
    // `headers_mut` and `url` cannot be borrowed at once, so scope the headers through a copy.
    let url = request.url().clone();
    crate::http::clear_cross_host_credentials(request.headers_mut(), &original, &url);
    crate::http::ensure_secure_replacement_credentials(&original, &url, request.headers())?;
    Ok(())
}

/// Add the netrc login for the URL `request` goes to, which
/// [`rewrite_request_url`] may have moved from `original`. Returns the request as it
/// was when a login was added, to send if the server rejects that login.
fn add_netrc_login(
    request: &mut reqwest::Request,
    original: &url::Url,
) -> Result<Option<reqwest::Request>> {
    let url = request.url().clone();
    let headers = crate::http::with_netrc_fallback(request.headers().clone(), original, &url)?;
    if headers.get(AUTHORIZATION) == request.headers().get(AUTHORIZATION) {
        return Ok(None);
    }
    let anonymous = request.try_clone();
    *request.headers_mut() = headers;
    Ok(anonymous)
}

/// Send the login in the request's URL, such as one a `url_replacements` rule wrote,
/// unless the request already has an `Authorization` header. reqwest reads a URL's
/// login only when it builds a request, so one a rewrite added would not be sent.
fn add_url_login(request: &mut reqwest::Request) -> Result<()> {
    let url = request.url();
    if request.headers().contains_key(AUTHORIZATION)
        || (url.username().is_empty() && url.password().is_none())
    {
        return Ok(());
    }
    let decode = |part: &str| urlencoding::decode(part).map(Cow::into_owned);
    let login = format!(
        "{}:{}",
        decode(url.username())?,
        decode(url.password().unwrap_or_default())?
    );
    let mut value = HeaderValue::from_str(&format!("Basic {}", BASE64_STANDARD.encode(login)))?;
    value.set_sensitive(true);
    request.headers_mut().insert(AUTHORIZATION, value);
    Ok(())
}

#[async_trait]
impl Middleware for HttpPolicyMiddleware {
    async fn handle(
        &self,
        mut request: reqwest::Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> reqwest_middleware::Result<reqwest::Response> {
        // rattler retries a download whose body failed. One that failed
        // because it decompresses to too much would do so again, and a server
        // that sent it is not asked for anything else.
        if let Some(failure) = self.budget.failure() {
            return Err(reqwest_middleware::Error::middleware(failure.clone()));
        }
        let original = request.url().clone();
        let method = request.method().clone();
        let refused = |err: jdx_err::Report| {
            reqwest_middleware::Error::middleware(UrlReplacementRefused(format!("{err:#}")))
        };
        // The client decodes no `Content-Encoding`, so that the bytes a
        // response is sent in can be counted. rattler asks for gzip where it
        // decodes gzip itself; anywhere else it has to be sent the file as it is.
        request
            .headers_mut()
            .entry(ACCEPT_ENCODING)
            .or_insert(HeaderValue::from_static("identity"));
        rewrite_request_url(&mut request, apply_url_replacements).map_err(refused)?;
        let anonymous = in_tool_scope(self.tool_scope, || add_netrc_login(&mut request, &original))
            .map_err(refused)?;
        add_url_login(&mut request).map_err(refused)?;
        let url = request.url().clone();
        let response = next.clone().run(request, extensions).await?;
        // As in `crate::http::Client`: a stale netrc login earns a 401 even from a
        // server that serves the channel anonymously, so try once without it. A
        // response from another origin after a redirect never saw the login.
        let response = match anonymous {
            Some(anonymous)
                if response.status() == StatusCode::UNAUTHORIZED
                    && response.url().origin() == url.origin() =>
            {
                debug!("retrying conda request without netrc credentials after 401");
                next.run(anonymous, extensions).await?
            }
            _ => response,
        };
        let plan = repodata_decode_plan(&method, &original, &response)
            .map_err(|failure| reqwest_middleware::Error::middleware(self.budget.fail(failure)))?;
        bound_decoding(response, &plan, &self.budget).map_err(|err| {
            reqwest_middleware::Error::middleware(ResponseRefused(format!("{err:#}")))
        })
    }
}

/// rattler's repodata gateway on a client that bounds what the channel's
/// responses decompress to.
///
/// rattler decompresses what it fetches without a limit of its own: the shard
/// index and shards into memory, the `repodata.json` of a subdir into the
/// cache. A channel, which a project's `mise.toml` may name in safe mode,
/// could otherwise have a few kilobytes take gigabytes of both.
struct RepodataGateway {
    gateway: Gateway,
    budget: Arc<DecodeBudget>,
}

impl RepodataGateway {
    fn new(cache_dir: &Path, limits: DecodeLimits) -> Result<Self> {
        let budget = DecodeBudget::new(limits);
        let client = MiddlewareClientBuilder::new(HTTP.undecoded()?.clone())
            .with(HttpPolicyMiddleware {
                tool_scope: current_tool_scope(),
                budget: budget.clone(),
            })
            .build();
        let gateway = Gateway::builder()
            .with_client(client)
            .with_cache_dir(cache_dir)
            .finish();
        Ok(Self { gateway, budget })
    }

    /// Why a query failed: the response that went over a limit if one did,
    /// which rattler's own error for the body it could not finish reading
    /// does not name, and otherwise `err`.
    fn failure(&self, err: impl std::fmt::Display) -> String {
        match self.budget.failure() {
            Some(failure) => failure.to_string(),
            None => err.to_string(),
        }
    }
}

#[cfg(test)]
mod repodata_tests;

impl<'a> CondaOptions<'a> {
    fn new(raw: &'a ToolVersionOptions) -> Self {
        Self {
            values: BackendOptions::new(raw),
        }
    }

    fn channel_name(&self) -> String {
        self.values
            .str("channel")
            .map(str::to_string)
            .unwrap_or_else(|| Settings::get().conda.channel.clone())
    }

    fn channel(&self) -> Result<Channel> {
        let name = self.channel_name();
        let root_dir = std::env::current_dir().unwrap_or_else(|_| dirs::HOME.to_path_buf());
        let config = ChannelConfig::default_with_root_dir(root_dir);
        Channel::from_str(&name, &config)
            .map_err(|e| jdx_err::err!("invalid conda channel '{}': {}", name, e))
    }

    fn lockfile_options(&self) -> BTreeMap<String, String> {
        BTreeMap::from([("channel".to_string(), self.channel_name())])
    }
}

impl CondaBackend {
    fn next_temp_id() -> u64 {
        static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    }

    fn temp_download_path(dest: &std::path::Path) -> PathBuf {
        dest.with_extension(format!(
            "tmp.{}.{}",
            std::process::id(),
            Self::next_temp_id()
        ))
    }

    pub(crate) fn from_arg(ba: BackendArg) -> Self {
        Self { ba: Arc::new(ba) }
    }

    fn create_gateway() -> Result<RepodataGateway> {
        RepodataGateway::new(&dirs::CACHE.join("conda"), DecodeLimits::default())
    }

    /// Map a mise PlatformTarget to a rattler conda Platform
    fn target_to_conda_platform(target: &PlatformTarget) -> CondaPlatform {
        match (target.os_name(), target.arch_name()) {
            ("linux", "x64") => CondaPlatform::Linux64,
            ("linux", "arm64") => CondaPlatform::LinuxAarch64,
            ("macos", "x64") => CondaPlatform::Osx64,
            ("macos", "arm64") => CondaPlatform::OsxArm64,
            ("windows", "x64") => CondaPlatform::Win64,
            _ => CondaPlatform::NoArch,
        }
    }

    /// The conda platform of the running host
    pub(crate) fn current_conda_platform() -> Result<CondaPlatform> {
        CondaPlatform::current()
            .ok_or_else(|| jdx_err::err!("conda backend does not support this platform"))
    }

    pub(crate) fn detect_virtual_packages(
        platform: CondaPlatform,
    ) -> Result<Vec<GenericVirtualPackage>> {
        VirtualPackages::detect_for_platform(
            platform,
            &VirtualPackageOverrides::from_env(),
            Some(&dirs::CACHE.join("conda")),
        )
        .map(|vp| vp.into_generic_virtual_packages().collect())
        .map_err(|e| jdx_err::err!("failed to detect conda virtual packages: {e}"))
    }

    /// Deduplicate records that share the same archive identifier
    /// (name-version-build plus archive type) — the same key rattler-solve uses
    /// to detect duplicates, so URL-only dedup isn't sufficient when conda-forge
    /// serves the same archive under multiple URLs (e.g. distinct CDN paths).
    fn dedup_records_by_identifier<'a, I>(records: I) -> Vec<RepoDataRecord>
    where
        I: IntoIterator<Item = &'a RepoDataRecord>,
    {
        let mut seen = HashSet::new();
        records
            .into_iter()
            .filter(|r| seen.insert(&r.identifier))
            .cloned()
            .collect()
    }

    /// Flatten gateway RepoData into owned records for the solver, deduplicating
    /// by archive identifier. See [`Self::dedup_records_by_identifier`].
    fn flatten_repodata(repodata: &[RepoData]) -> Vec<RepoDataRecord> {
        Self::dedup_records_by_identifier(repodata.iter().flat_map(|rd| rd.iter()))
    }

    /// When the channel released `record`: when it first listed it, or else the
    /// build start the builder recorded. A record with neither, or with a
    /// non-positive one, has no release date.
    pub(crate) fn record_released_at(record: &PackageRecord) -> Option<jiff::Timestamp> {
        record
            .indexed_timestamp
            .or(record.timestamp)
            // rattler hands back a jiff 0.2 timestamp; both versions span the same range.
            .and_then(|t| jiff::Timestamp::from_nanosecond(t.jiff_timestamp().as_nanosecond()).ok())
            .filter(|t| t.as_second() > 0)
    }

    /// The records a solve under the `minimum_release_age` `cutoff` starts with:
    /// none released after it, whether a build of the tool or of a dependency. A
    /// record with no release date is kept, as it is when versions are listed.
    ///
    /// The exception is a version the request names exactly that has no build
    /// old enough: naming it asks for it whatever its age, so its builds are
    /// kept. A pattern such as `3.12.*` names no version.
    fn released_before<'a>(
        records: &'a [RepoDataRecord],
        specs: &[MatchSpec],
        cutoff: Option<ReleaseCutoff>,
    ) -> Vec<&'a RepoDataRecord> {
        let Some(cutoff) = cutoff else {
            return records.iter().collect();
        };
        let old_enough = |record: &RepoDataRecord| cutoff.is_old_enough(&record.package_record);
        let newer_builds = cutoff.exact_version
            && specs.iter().all(names_one_version)
            && !records
                .iter()
                .any(|record| is_requested(specs, record) && old_enough(record));
        records
            .iter()
            .filter(|record| old_enough(record) || newer_builds && is_requested(specs, record))
            .collect()
    }

    /// Fetch repodata and solve the conda environment for the given specs and platform,
    /// choosing from the packages the `minimum_release_age` `cutoff` admits.
    async fn solve_packages(
        &self,
        specs: Vec<MatchSpec>,
        platform: CondaPlatform,
        opts: CondaOptions<'_>,
        cutoff: Option<ReleaseCutoff>,
    ) -> Result<Vec<RepoDataRecord>> {
        let records = Self::fetch_records(&specs, platform, opts).await?;
        Self::solve_records(records, specs, platform, cutoff)
    }

    /// Fetch the channel's repodata for `specs` and their dependencies on
    /// `platform` and noarch: the records [`Self::solve_records`] chooses from.
    async fn fetch_records(
        specs: &[MatchSpec],
        platform: CondaPlatform,
        opts: CondaOptions<'_>,
    ) -> Result<Vec<RepoDataRecord>> {
        let repodata = Self::query_channel(specs, platform, opts.channel()?).await?;
        Ok(Self::flatten_repodata(&repodata))
    }

    // Native package groups check conflicting archive identities before
    // deduplication. Keep the raw records available to that verifier.
    pub(crate) async fn query_channel(
        specs: &[MatchSpec],
        platform: CondaPlatform,
        channel: Channel,
    ) -> Result<Vec<RepoData>> {
        let gateway = Self::create_gateway()?;
        let repodata: Vec<RepoData> = gateway
            .gateway
            .query([channel], [platform, CondaPlatform::NoArch], specs.to_vec())
            .recursive(true)
            .await
            .map_err(|e| jdx_err::err!("failed to fetch repodata: {}", gateway.failure(e)))?
            .to_vec();
        Ok(repodata)
    }

    /// Fetch the channel's repodata for one package on this platform and noarch,
    /// without its dependencies.
    async fn query_package(
        name: rattler_conda_types::PackageName,
        channel: Channel,
    ) -> Result<Vec<RepoData>> {
        let platform = Self::current_conda_platform()?;
        let gateway = Self::create_gateway()?;
        let repodata = gateway
            .gateway
            .query(
                [channel],
                [platform, CondaPlatform::NoArch],
                [MatchSpec::from(name)],
            )
            .await
            .map_err(|e| jdx_err::err!("{}", gateway.failure(e)))?;
        Ok(repodata.to_vec())
    }

    /// The records `mise lock` locks: those `fetch` returns, solved for `specs` on
    /// `platform` under the `minimum_release_age` `cutoff`. Each failure says which step failed. The
    /// fetch's and the solver's own errors can quote a channel URL with a token in it,
    /// so they are dropped, chain and all, rather than masked.
    async fn lock_records(
        fetch: impl std::future::Future<Output = Result<Vec<RepoDataRecord>>>,
        specs: Vec<MatchSpec>,
        platform: CondaPlatform,
        tool_name: &str,
        target: &str,
        cutoff: Option<ReleaseCutoff>,
    ) -> Result<Vec<RepoDataRecord>> {
        let fetched = fetch.await.map_err(|_| {
            jdx_err::err!("failed to fetch conda repodata for {tool_name} for {target}")
        })?;
        // Of all the records, so a build the cutoff holds back still counts as one.
        let has_build = fetched.iter().any(|record| is_requested(&specs, record));
        Self::solve_records(fetched, specs, platform, cutoff).map_err(|_| {
            let before = cutoff.map(|c| c.before);
            let message = lock_solve_failure(tool_name, target, before);
            if has_build {
                crate::errors::Unsolvable(message).into()
            } else {
                NoBuild(message).into()
            }
        })
    }

    /// Whether the channel has a build of `spec` for any platform but `platform`, for which it
    /// has none. Without one the version may just be wrong, which says nothing about
    /// `platform`. A channel that can't be asked again counts as having none.
    async fn has_build_elsewhere(
        spec: &MatchSpec,
        platform: CondaPlatform,
        opts: CondaOptions<'_>,
    ) -> bool {
        let query = async {
            let current = Self::current_conda_platform()?;
            let platforms = LOCKED_CONDA_PLATFORMS
                .into_iter()
                .chain([current])
                .filter(|other| *other != platform)
                .unique()
                .collect::<Vec<_>>();
            let gateway = Self::create_gateway()?;
            let repodata = gateway
                .gateway
                .query([opts.channel()?], platforms, [spec.clone()])
                .await
                .map_err(|e| jdx_err::err!("{}", gateway.failure(e)))?;
            jdx_err::Ok(!Self::flatten_repodata(&repodata).is_empty())
        };
        query.await.unwrap_or_else(|_| {
            // The error can quote a channel URL with a token in it.
            debug!("conda: could not look for builds of {spec} for other platforms");
            false
        })
    }

    /// Solve the conda environment for `specs` on `platform` from `records`,
    /// choosing from the packages [`Self::released_before`] keeps. Where those
    /// include newer builds of an exact version and they cannot be solved, newer
    /// dependencies are let in as far as the solve cannot do without them.
    fn solve_records(
        records: Vec<RepoDataRecord>,
        specs: Vec<MatchSpec>,
        platform: CondaPlatform,
        cutoff: Option<ReleaseCutoff>,
    ) -> Result<Vec<RepoDataRecord>> {
        let virtual_packages = Self::detect_virtual_packages(platform)?;
        let start = Self::released_before(&records, &specs, cutoff);
        let Some(cutoff) = cutoff else {
            return Self::solve_available(start, &specs, &virtual_packages)
                .map_err(|e| jdx_err::err!("conda solve failed: {}", e));
        };
        let has_newer_builds = start
            .iter()
            .any(|record| !cutoff.is_old_enough(&record.package_record));
        let failed = |e: SolveError| {
            jdx_err::err!(
                "conda solve failed under the minimum_release_age cutoff {}: {e}",
                cutoff.before
            )
        };
        match Self::solve_available(start, &specs, &virtual_packages) {
            Ok(solved) => Ok(solved),
            // The error of the solve that could take newer dependencies says
            // what stands in the way even with them.
            Err(_) if has_newer_builds => {
                Self::solve_with_newer_dependencies(&records, &specs, &virtual_packages, cutoff)
                    .map_err(failed)
            }
            Err(e) => Err(failed(e)),
        }
    }

    /// Solves with newer dependencies allowed, then takes away the newer records
    /// of one package after another for as long as a solve without them exists.
    /// Each newer dependency left is one the others cannot be solved without, so
    /// the solver, which knows every rule a package sets, decides what is needed.
    /// A package may only be given up, never traded for other newer ones.
    fn solve_with_newer_dependencies(
        records: &[RepoDataRecord],
        specs: &[MatchSpec],
        virtual_packages: &[GenericVirtualPackage],
        cutoff: ReleaseCutoff,
    ) -> std::result::Result<Vec<RepoDataRecord>, SolveError> {
        let newer_dependency = |record: &RepoDataRecord| {
            !cutoff.is_old_enough(&record.package_record) && !is_requested(specs, record)
        };
        // `allowed` names the packages whose newer records may be chosen; all
        // of them may when it is `None`.
        let solve = |allowed: Option<&BTreeSet<String>>| {
            let available = records
                .iter()
                .filter(|record| {
                    !newer_dependency(record)
                        || allowed.is_none_or(|allowed| {
                            allowed.contains(record.package_record.name.as_normalized())
                        })
                })
                .collect();
            Self::solve_available(available, specs, virtual_packages)
        };
        let taken = |solved: &[RepoDataRecord]| -> BTreeSet<String> {
            solved
                .iter()
                .filter(|record| newer_dependency(record))
                .map(|record| record.package_record.name.as_normalized().to_string())
                .collect()
        };
        let mut solved = solve(None)?;
        let mut allowed = taken(&solved);
        let mut needed = BTreeSet::new();
        // Each pass finds one more package needed or allows fewer, so this ends.
        while let Some(name) = allowed.difference(&needed).next().cloned() {
            let mut without = allowed.clone();
            without.remove(&name);
            match solve(Some(&without)) {
                Ok(fewer) => {
                    allowed = taken(&fewer);
                    solved = fewer;
                }
                Err(_) => {
                    needed.insert(name);
                }
            }
        }
        Ok(solved)
    }

    /// One solve of `specs` choosing from `available`.
    fn solve_available(
        available: Vec<&RepoDataRecord>,
        specs: &[MatchSpec],
        virtual_packages: &[GenericVirtualPackage],
    ) -> std::result::Result<Vec<RepoDataRecord>, SolveError> {
        let task = SolverTask {
            available_packages: [RepoDataIter(available)],
            specs: specs.to_vec(),
            virtual_packages: virtual_packages.to_vec(),
            locked_packages: vec![],
            pinned_packages: vec![],
            additional_packages: vec![],
            constraints: vec![],
            timeout: None,
            channel_priority: ChannelPriority::Strict,
            exclude_newer: None,
            strategy: SolveStrategy::Highest,
            dependency_overrides: vec![],
            excluded_candidates: Default::default(),
            cancellation_token: None,
        };

        let mut solver = ResolvoSolver;
        Ok(solver.solve(task)?.records)
    }

    /// Shared data dir for all conda package archives (shared across tools)
    fn conda_data_dir() -> PathBuf {
        dirs::DATA.join("conda-packages")
    }

    /// Where the archive downloaded from `url` is cached. Channels can publish
    /// different archives under the same file name, so each source URL has its
    /// own directory, and one channel's archive does not evict another's. An
    /// install extracts its own copy, never this path (see
    /// [`Self::download_to`]). The login and a default port are no part of the
    /// key, so the same package keeps one cache entry.
    pub(crate) fn archive_cache_path(url: &str) -> PathBuf {
        let source = lock_url(url);
        let source = url::Url::parse(&source)
            .map(|u| u.to_string())
            .unwrap_or(source);
        let filename = source
            .split(['?', '#'])
            .next()
            .and_then(|path| path.rsplit('/').next())
            .filter(|name| !name.is_empty())
            .unwrap_or("package")
            .to_string();
        let key = hash::hash_sha256_to_str(&source);
        Self::conda_data_dir().join(&key[..16]).join(filename)
    }

    /// Get the filename portion of a package URL
    fn url_filename(url: &url::Url) -> String {
        url.path_segments()
            .and_then(|mut s| s.next_back())
            .unwrap_or("package")
            .to_string()
    }

    /// The channel subdir a package URL points into: the URL without its file name.
    fn channel_subdir(url: &str) -> &str {
        url.rsplit_once('/').map_or(url, |(dir, _)| dir)
    }

    /// The channel a package URL points into: the URL without its subdir and file name.
    /// A tool solves against one channel, so its own package and all its dependencies,
    /// whether platform-specific or noarch, share this. The login is no part of it:
    /// mise.lock records URLs without one.
    fn channel_root(url: &str) -> String {
        let url = lock_url(url);
        let subdir = Self::channel_subdir(&url);
        subdir
            .rsplit_once('/')
            .map_or(subdir, |(root, _)| root)
            .to_string()
    }

    /// Hash of the channel subdir a package URL points into.
    ///
    /// A conda file name (`<name>-<version>-<build>`) identifies a package only within
    /// one channel subdir, while tools from different channels share the lockfile's
    /// `conda-packages` section and the archive store. Both are qualified with this, so
    /// that one channel's package cannot replace the package another channel has under
    /// the same name. A channel's owner chooses its URL, so the tag is 128 bits of a
    /// sha256: too long to search for a URL whose tag equals another channel's. The
    /// login is no part of it, so the key a fresh install writes, from a URL with the
    /// channel's login, is the key of the URL mise.lock records without it.
    pub(crate) fn channel_tag(url: &str) -> String {
        hash::hash_sha256_to_str(Self::channel_subdir(&lock_url(url)))[..32].to_string()
    }

    /// Key of a package in the lockfile's shared `conda-packages` section: the file name
    /// without its .conda or .tar.bz2 extension, then `@` and the [`Self::channel_tag`].
    fn record_basename(record: &RepoDataRecord) -> String {
        let filename = Self::url_filename(&record.url);
        let basename = filename
            .strip_suffix(".conda")
            .or_else(|| filename.strip_suffix(".tar.bz2"))
            .unwrap_or(&filename);
        format!("{basename}@{}", Self::channel_tag(record.url.as_str()))
    }

    /// Checks that the `[conda-packages]` entry `key` may be installed as a dependency of
    /// the tool package at `main_url`: it comes from the tool's channel, and a key that
    /// names a channel names the one its URL points into. A key without a channel was
    /// written before keys named one, and is accepted only from the tool's channel.
    pub(crate) fn check_locked_dependency(
        key: &str,
        package: &CondaPackageInfo,
        main_url: &str,
    ) -> Result<()> {
        if Self::channel_root(&package.url) != Self::channel_root(main_url) {
            jdx_err::bail!(
                "refusing the conda package {key} in mise.lock: its url is not in the channel of the tool, which all its dependencies come from. Run `mise lock` to resolve the tool again"
            );
        }
        match key.rsplit_once('@') {
            Some((_, tag)) => {
                if tag != Self::channel_tag(&package.url) {
                    jdx_err::bail!(
                        "refusing the conda package {key} in mise.lock: its key names another channel than its url. Run `mise lock` to resolve the tool again"
                    );
                }
            }
            None => {
                remove_by!("2027.11.0", "conda-package-keys-without-channel");
            }
        }
        Ok(())
    }

    /// The checksum the channel declares for `record`, as "<algorithm>:<hex>":
    /// its sha256, or its md5 when the channel lists no sha256. Downloads and
    /// lockfile entries are verified against it, so a package with either is
    /// never installed unverified.
    fn format_checksum(record: &RepoDataRecord) -> Option<String> {
        let package = &record.package_record;
        package
            .sha256
            .as_ref()
            .map(|h| format!("sha256:{}", hex::encode(h)))
            .or_else(|| {
                package
                    .md5
                    .as_ref()
                    .map(|h| format!("md5:{}", hex::encode(h)))
            })
    }

    /// Verify a file against an expected "<algorithm>:<hex>" checksum.
    /// Returns Ok(true) if it matches, Ok(false) if it does not, and Ok(true)
    /// if no checksum is expected. A checksum without an algorithm, or with one
    /// that cannot be computed, is an error, never a match.
    fn verify_checksum(path: &std::path::Path, expected: Option<&str>) -> Result<bool> {
        let Some(expected) = expected else {
            return Ok(true);
        };
        let Some((algo, expected_hex)) = expected.split_once(':') else {
            jdx_err::bail!(
                "invalid checksum {expected:?} for {}: expected <algorithm>:<hex>",
                path.display()
            );
        };
        match hash::ensure_checksum(path, expected_hex, None, algo) {
            Ok(()) => Ok(true),
            Err(err) if err.is::<hash::ChecksumMismatch>() => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// A directory for this install's own copies of its archives, which no
    /// other install writes, removed when dropped.
    fn private_archive_dir() -> Result<tempfile::TempDir> {
        Self::private_archive_dir_in(&Self::conda_data_dir())
    }

    /// [`Self::private_archive_dir`] in `data_dir`, so a copy of a cached
    /// archive is a hard link. A `data_dir` this install cannot write, such as
    /// a read-only cache, still serves its archives: they are copied to a
    /// directory in the system temp dir instead.
    fn private_archive_dir_in(data_dir: &Path) -> Result<tempfile::TempDir> {
        let in_data_dir = file::create_dir_all(data_dir).and_then(|()| {
            if let Some(before) = SystemTime::now().checked_sub(PRIVATE_ARCHIVE_DIR_MAX_AGE) {
                Self::remove_stale_private_dirs(data_dir, before);
            }
            Ok(tempfile::Builder::new()
                .prefix(PRIVATE_ARCHIVE_DIR_PREFIX)
                .tempdir_in(data_dir)?)
        });
        match in_data_dir {
            Ok(dir) => Ok(dir),
            Err(err) => {
                debug!(
                    "copying conda archives to the temp dir, as {} is not writable: {err:#}",
                    data_dir.display()
                );
                Ok(tempfile::Builder::new().prefix("mise-conda-").tempdir()?)
            }
        }
    }

    /// Remove the directories of installs last written to before `before`. An
    /// install that was killed leaves its directory, and so does one that
    /// failed while a download was copying an archive into it: the copy runs
    /// on a blocking thread cancelling the install does not stop, and it
    /// creates the directory again after the install removed it.
    fn remove_stale_private_dirs(data_dir: &Path, before: SystemTime) {
        let Ok(entries) = std::fs::read_dir(data_dir) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(PRIVATE_ARCHIVE_DIR_PREFIX)
            {
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|modified| modified < before);
            if stale && let Err(err) = file::remove_all(entry.path()) {
                debug!("failed to remove {}: {err:#}", entry.path().display());
            }
        }
    }

    /// Where this install keeps its copy of the archive cached at `dest`, in
    /// `private_dir`. The copy keeps the archive's file name, which says how to
    /// extract it.
    fn private_archive_path(dest: &Path, private_dir: &Path) -> PathBuf {
        let name = dest.file_name().unwrap_or(std::ffi::OsStr::new("package"));
        private_dir
            .join(Self::next_temp_id().to_string())
            .join(name)
    }

    /// Whether a copy of `from` was put at `private` and matches the sha256
    /// `checksum` pins it by. A cached file with no sha256 to check it by may
    /// be an older copy of the package, so it is not used. The copy is
    /// checked, not `from`, so another install replacing `from` meanwhile
    /// cannot slip other bytes in. The copy is a hard link when `may_link`,
    /// which is safe only for a file every writer replaces rather than
    /// rewrites. Any failure leaves the archive to be downloaded.
    fn take_verified_copy(
        from: &Path,
        private: &Path,
        checksum: Option<&str>,
        may_link: bool,
    ) -> bool {
        if !checksum.is_some_and(|c| c.starts_with("sha256:")) || !from.is_file() {
            return false;
        }
        let taken = private
            .parent()
            .map_or(Ok(()), file::create_dir_all)
            .and_then(|()| {
                if may_link {
                    file::hard_link_or_copy(from, private)
                } else {
                    file::copy(from, private)
                }
            })
            .and_then(|()| Self::verify_checksum(private, checksum));
        match taken {
            Ok(true) => true,
            Ok(false) => {
                let _ = file::remove_all(private);
                false
            }
            Err(err) => {
                debug!("not reusing {}: {err:#}", from.display());
                let _ = file::remove_all(private);
                false
            }
        }
    }

    /// The archive an older mise cached by file name alone, directly in the
    /// conda data dir (`dest`'s grandparent), for the archive cached at `dest`
    /// now. A file name does not say which channel the archive came from, so
    /// it is only used through [`Self::take_verified_copy`].
    fn flat_cached_archive_path(dest: &Path) -> Option<PathBuf> {
        crate::remove_by!("2027.12.0", "conda-flat-cache");
        let name = dest.file_name()?;
        Some(dest.parent()?.parent()?.join(name))
    }

    /// Cache this install's archive at `dest` for later installs. Another
    /// install may replace it at any time, so nothing extracts from `dest`; a
    /// failure only leaves the next install to download the archive again.
    fn cache_archive(private: &Path, dest: &Path) {
        let temp = Self::temp_download_path(dest);
        let cached = dest
            .parent()
            .map_or(Ok(()), file::create_dir_all)
            .and_then(|()| file::hard_link_or_copy(private, &temp))
            .and_then(|()| file::rename(&temp, dest));
        if let Err(err) = cached {
            debug!("not caching {}: {err:#}", dest.display());
            let _ = file::remove_all(&temp);
        }
    }

    /// The archive downloaded from `url`, checked against `checksum`, at a path
    /// in `private_dir` that this install alone writes, so the bytes it
    /// extracts and hashes are the bytes checked. An archive cached at `dest`
    /// that a sha256 pins is reused with no download, and a new download is
    /// cached there.
    async fn download_to(
        url: &str,
        dest: &Path,
        checksum: Option<&str>,
        private_dir: &Path,
    ) -> Result<PathBuf> {
        Self::download_to_with_limit(url, dest, checksum, private_dir, None).await
    }

    pub(crate) async fn download_to_with_limit(
        url: &str,
        dest: &Path,
        checksum: Option<&str>,
        private_dir: &Path,
        limit: Option<u64>,
    ) -> Result<PathBuf> {
        let within_limit = |path: &Path| {
            limit.is_none_or(|max| {
                path.symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() <= max)
            })
        };
        let private = Self::private_archive_path(dest, private_dir);
        let take_within_limit = |source: &Path, hard_link: bool| -> bool {
            if !within_limit(source)
                || !Self::take_verified_copy(source, &private, checksum, hard_link)
            {
                return false;
            }
            if !within_limit(&private) {
                let _ = file::remove_all(&private);
                return false;
            }
            true
        };
        // Every cache write here replaces the file, so a hard link keeps the
        // checked bytes.
        if take_within_limit(dest, true) {
            return Ok(private);
        }
        // An older mise may write its flat archive in place, so it is copied.
        if let Some(flat) = Self::flat_cached_archive_path(dest)
            && take_within_limit(&flat, false)
        {
            Self::cache_archive(&private, dest);
            return Ok(private);
        }

        if let Some(parent) = private.parent() {
            file::create_dir_all(parent)?;
        }
        if let Some(limit) = limit {
            HTTP.download_file_limited(url, &private, limit, None)
                .await?;
        } else {
            HTTP.download_file_pinned(url, &private, checksum, None)
                .await?;
        }
        let verified = Self::verify_checksum(&private, checksum);
        if !matches!(verified, Ok(true)) {
            let _ = file::remove_all(&private);
            verified?;
            let display_checksum = checksum.unwrap_or("unknown");
            // The file name, not the URL: a channel can carry its token in the path.
            let path = url.split(['?', '#']).next().unwrap_or(url);
            let filename = path.rsplit('/').next().unwrap_or(path);
            return Err(jdx_err::err!(
                "checksum mismatch for {filename}: expected {display_checksum}"
            ));
        }
        Self::cache_archive(&private, dest);
        Ok(private)
    }

    /// Download a single package archive for this install, as [`Self::download_to`].
    async fn download_record((record, private_dir): (RepoDataRecord, PathBuf)) -> Result<PathBuf> {
        let url_str = record.url.to_string();
        let dest = Self::archive_cache_path(&url_str);
        let checksum = Self::format_checksum(&record);

        Self::download_to(&url_str, &dest, checksum.as_deref(), &private_dir).await
    }

    /// Download a package by URL with optional checksum (for locked installs).
    pub(crate) async fn download_url_with_checksum(
        (url_str, checksum, private_dir): (String, Option<String>, PathBuf),
    ) -> Result<PathBuf> {
        let dest = Self::archive_cache_path(&url_str);

        Self::download_to(&url_str, &dest, checksum.as_deref(), &private_dir).await
    }

    /// Extract a downloaded conda package archive into dest using rattler.
    ///
    /// rattler writes whatever a package decodes to, so the package is first decoded
    /// without being written, and refused if that is more than `limit` has left.
    async fn extract_package(
        archive: &std::path::Path,
        dest: &std::path::Path,
        limit: &mut ExtractLimit,
    ) -> Result<()> {
        file::run_blocking(|| Self::count_unpacked(archive, limit))
            .wrap_err_with(|| format!("failed to extract {}", archive.display()))?;
        rattler_package_streaming::tokio::fs::extract(archive, dest)
            .await
            .map_err(|e| jdx_err::err!("failed to extract {}: {}", archive.display(), e))?;
        Ok(())
    }

    /// Reads the package `archive` through the decoders rattler extracts it with, so
    /// that the tar streams it writes the package's files from count against `limit`.
    /// Those streams hold every byte rattler writes: it leaves the holes of a sparse
    /// member as holes and makes a hard link a link.
    fn count_unpacked(archive: &Path, limit: &mut ExtractLimit) -> Result<()> {
        use rattler_conda_types::package::CondaArchiveType;

        let mut package = std::fs::File::open(archive)?;
        let mut sink = std::io::sink();
        match CondaArchiveType::try_from(archive) {
            Some(CondaArchiveType::TarBz2) => {
                let tar = rattler_package_streaming::read::stream_tar_bz2(package).into_inner();
                std::io::copy(&mut limit.reader(tar), &mut sink)?;
            }
            // A zip that rattler reads from front to back. Its `.tar.zst` members
            // hold the package's files, and rattler reads the others and drops them.
            Some(CondaArchiveType::Conda) => {
                while let Some(mut member) = zip::read::read_zipfile_from_stream(&mut package)? {
                    let is_tar_zst = member
                        .mangled_name()?
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().ends_with(".tar.zst"));
                    if is_tar_zst {
                        let tar = zstd::stream::read::Decoder::new(&mut member)?;
                        std::io::copy(&mut limit.reader(tar), &mut sink)?;
                    } else {
                        std::io::copy(&mut limit.reader(&mut member), &mut sink)?;
                    }
                }
            }
            // Not a package: rattler refuses it.
            None => {}
        }
        Ok(())
    }

    /// Counts what linking the package unpacked at `package_dir` can write into the
    /// environment against `limit`. That can be more than the package's tar streams
    /// hold:
    ///
    /// - rattler copies a file it cannot link, as when the environment is on another
    ///   file system. A copy fills the holes of a sparse file, each name of a
    ///   hard-linked file is copied in full, and where a symlink cannot be made, what
    ///   it points to is copied in its place.
    /// - A file with a prefix placeholder is written with the placeholder replaced by
    ///   the path of the environment, wherever it occurs.
    /// - A noarch python package gets a script for each of its entry points, which
    ///   is far longer than the line of `info/link.json` that asks for it.
    ///
    /// `paths_json` is what [`Self::read_package_paths`] returned, so its paths stay
    /// inside the package.
    fn count_linked(
        package_dir: &Path,
        index_json: &IndexJson,
        paths_json: &PathsJson,
        prefix: &Prefix,
        python_info: Option<&PythonInfo>,
        limit: &mut ExtractLimit,
    ) -> std::io::Result<()> {
        // rattler refuses a noarch python package in an environment with no python
        if let Some(python_info) = python_info.filter(|_| index_json.noarch.is_python()) {
            Self::count_entry_points(package_dir, prefix, python_info, limit)?;
        }
        let prefix_len = prefix.path().as_os_str().len() as u64;
        for entry in &paths_json.paths {
            // of the file itself, or of the file a symlink leads to
            let Ok(metadata) = package_dir.join(&entry.relative_path).metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let placeholder = entry
                .prefix_placeholder
                .as_ref()
                .map(|placeholder| placeholder.placeholder.as_str());
            let path = package_dir.join(&entry.relative_path);
            Self::count_linked_file(&path, metadata.len(), placeholder, prefix_len, limit)?;
        }
        Ok(())
    }

    /// Counts what linking the file of `len` bytes at `path` can write against `limit`.
    fn count_linked_file(
        path: &Path,
        len: u64,
        placeholder: Option<&str>,
        prefix_len: u64,
        limit: &mut ExtractLimit,
    ) -> std::io::Result<()> {
        // the size alone is counted first, so a file that cannot fit is never read
        let unread = Self::linked_size(len, placeholder, prefix_len, 0);
        limit.take(unread)?;
        if placeholder.is_some() {
            let shebang_len = Self::shebang_line_len(path)?;
            let linked = Self::linked_size(len, placeholder, prefix_len, shebang_len);
            limit.take(linked.saturating_sub(unread))?;
        }
        Ok(())
    }

    /// The length of the first line of the file at `path` when rattler reads it as a shebang,
    /// else 0.
    fn shebang_line_len(path: &Path) -> std::io::Result<u64> {
        use std::io::{BufRead, Read};

        let mut file = std::io::BufReader::new(std::fs::File::open(path)?);
        let mut start = Vec::new();
        (&mut file).take(2).read_to_end(&mut start)?;
        if start != b"#!" {
            return Ok(0);
        }
        Ok(2 + file.skip_until(b'\n')? as u64)
    }

    /// The most a file of `len` bytes can take once linked into an environment whose path is
    /// `prefix_len` bytes long. `shebang_len` is what [`Self::shebang_line_len`] found.
    fn linked_size(len: u64, placeholder: Option<&str>, prefix_len: u64, shebang_len: u64) -> u64 {
        // the fixed text of the `'''exec'` lines rattler can turn a python shebang into
        const SHEBANG_WRAPPER: u64 = 64;

        // rattler looks for the placeholder as UTF-8, UTF-16 and UTF-32. In each
        // of them the path is at most this many times as long as the placeholder,
        // and it skips an empty one.
        let chars = placeholder.map_or(0, |placeholder| placeholder.chars().count() as u64);
        if chars == 0 {
            return len;
        }
        let linked = len.saturating_mul(prefix_len.div_ceil(chars).max(1));
        if shebang_len == 0 {
            return linked;
        }
        // rattler reads a shebang line lossily, so each byte of it that is not UTF-8 is
        // written as the three bytes of a replacement character
        linked
            .saturating_add(shebang_len.saturating_mul(2))
            .saturating_add(SHEBANG_WRAPPER)
    }

    /// Counts what rattler writes for the entry points of the noarch python package
    /// unpacked at `package_dir`: the script it generates for each one that
    /// `info/link.json` lists and, on Windows, a copy of the launcher beside it.
    fn count_entry_points(
        package_dir: &Path,
        prefix: &Prefix,
        python_info: &PythonInfo,
        limit: &mut ExtractLimit,
    ) -> std::io::Result<()> {
        use rattler::install::{get_windows_launcher, python_entry_point_template};

        let entry_points = match LinkJson::from_package_directory(package_dir) {
            Ok(LinkJson {
                noarch: NoArchLinks::Python(entry_points),
                ..
            }) => entry_points.entry_points,
            Ok(_) => return Ok(()),
            // a package need not have the file
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        // as rattler chooses between the two kinds of entry point
        let windows = CondaPlatform::current().filter(|platform| platform.is_windows());
        let launcher = windows.map_or(0, |platform| get_windows_launcher(&platform).len() as u64);
        let prefix = prefix.path().to_string_lossy();
        for entry_point in &entry_points {
            let script =
                python_entry_point_template(&prefix, windows.is_some(), entry_point, python_info);
            limit.take((script.len() as u64).saturating_add(launcher))?;
        }
        Ok(())
    }

    /// Reads the index and the paths of an extracted package, which say what rattler
    /// links and where.
    ///
    /// rattler joins the paths onto the prefix as they are, and tells by their spelling
    /// alone whether an earlier package owns a path or a directory above it. If one does,
    /// the file is not linked through what is there, such as a symlink of that package,
    /// but to `__clobbers__/<package name>/<path>`. That holds only while every path is
    /// spelled one way and nothing else is in that directory, so a package is refused if
    /// it names a path otherwise, ships `__clobbers__`, or has a name that leads out of
    /// there or under which an earlier package has files there.
    fn read_package_paths(
        archive: &Path,
        package_dir: &Path,
        prefix: &Prefix,
        python_info: Option<&PythonInfo>,
    ) -> Result<(IndexJson, PathsJson)> {
        let index_json = IndexJson::from_package_directory(package_dir)
            .wrap_err_with(|| format!("failed to read the index of {}", archive.display()))?;
        let paths_json = PathsJson::from_package_directory_with_deprecated_fallback(package_dir)
            .wrap_err_with(|| format!("failed to read the paths of {}", archive.display()))?;
        for entry in &paths_json.paths {
            // where rattler links the entry (its `compute_paths`)
            let path = match python_info {
                Some(python_info) if index_json.noarch.is_python() => {
                    python_info.get_python_noarch_target_path(&entry.relative_path)
                }
                _ => Cow::Borrowed(entry.relative_path.as_path()),
            };
            // rattler keeps clobbered files in `__clobbers__`, which a case-insensitive
            // file system also opens under any other case
            let in_clobbers = path.components().next().is_some_and(|first| {
                first
                    .as_os_str()
                    .to_str()
                    .is_some_and(|first| first.eq_ignore_ascii_case(CLOBBERS_DIR))
            });
            if !path.to_str().is_some_and(file::is_safe_relative_path) || in_clobbers {
                jdx_err::bail!(
                    "refusing to install conda package {}: it has the unsafe path {}, which is not a plain path inside the environment",
                    archive.display(),
                    path.display()
                );
            }
        }
        let name = index_json.name.as_normalized();
        let clobbers = prefix.path().join(CLOBBERS_DIR).join(name);
        if !file::is_plain_file_name(name) || clobbers.symlink_metadata().is_ok() {
            jdx_err::bail!(
                "refusing to install conda package {}: it cannot be linked under the name {name:?}, which is not a plain file name or is already used by another package in the environment",
                archive.display()
            );
        }
        Ok((index_json, paths_json))
    }

    /// Extract a package to a temp dir and link it into the prefix using rattler.
    ///
    /// This handles text and binary prefix replacement (replacing conda build
    /// placeholders with the actual install path), file permissions, and macOS
    /// code signing — all via rattler's link_package.
    ///
    /// rattler links a package's symlinks whatever their target and opens every
    /// destination by name, so a link that leaves the prefix redirects what is written
    /// after it. A link that stays inside its own package can still leave the prefix
    /// through the links of the packages before it. The symlinks of a package are
    /// therefore linked first and the whole prefix is checked before any of its files
    /// are written, and no package is linked after a check fails.
    ///
    /// `limit` is the `extract_max_ratio` limit of the whole install. A package that
    /// takes the install over it is refused before it is unpacked, or else before any
    /// of it is linked.
    async fn install_package(
        archive: &Path,
        prefix: &Prefix,
        driver: &InstallDriver,
        python_info: Option<PythonInfo>,
        limit: &mut InstallLimit,
    ) -> Result<InstalledPackage> {
        let temp_dir = tempfile::tempdir()?;
        let package_dir = temp_dir.path();
        Self::extract_package(archive, package_dir, &mut limit.unpacked).await?;
        file::ensure_symlinks_stay_within(package_dir).wrap_err_with(|| {
            format!(
                "refusing to install conda package {}: it has a symlink that leads outside the package",
                archive.display()
            )
        })?;
        let (index_json, paths_json) =
            Self::read_package_paths(archive, package_dir, prefix, python_info.as_ref())?;
        Self::count_linked(
            package_dir,
            &index_json,
            &paths_json,
            prefix,
            python_info.as_ref(),
            &mut limit.linked,
        )
        .wrap_err_with(|| format!("failed to link {}", archive.display()))?;
        let paths_version = paths_json.paths_version;
        let (links, files): (Vec<_>, Vec<_>) = paths_json
            .paths
            .into_iter()
            .partition(|entry| package_dir.join(&entry.relative_path).is_symlink());

        let mut paths = Vec::new();
        if !links.is_empty() {
            // A symlink is linked as one whatever paths.json calls it. As a file that is
            // to be copied, rattler would write what it points to, following a link that
            // another entry has just put at the same destination.
            let links = links
                .into_iter()
                .map(|mut entry| {
                    entry.path_type = PathType::SoftLink;
                    entry.no_link = false;
                    entry.prefix_placeholder = None;
                    entry
                })
                .collect();
            let install_options = InstallOptions {
                python_info: python_info.clone(),
                index_json: Some(index_json.clone()),
                paths_json: Some(PathsJson {
                    paths: links,
                    paths_version,
                }),
                // the entry points of a noarch python package are written with its files
                link_json: Some(Some(LinkJson {
                    noarch: NoArchLinks::Python(PythonEntryPoints {
                        entry_points: vec![],
                    }),
                    package_metadata_version: 1,
                })),
                ..InstallOptions::default()
            };
            paths = link_package(package_dir, prefix, driver, install_options)
                .await
                .map_err(|e| jdx_err::err!("failed to link {}: {}", archive.display(), e))?;
            file::ensure_symlinks_stay_within(prefix.path()).wrap_err_with(|| {
                format!(
                    "refusing to install conda package {}: together with the packages linked before it, it has a symlink that leads outside the environment",
                    archive.display()
                )
            })?;
        }
        let install_options = InstallOptions {
            python_info,
            index_json: Some(index_json.clone()),
            paths_json: Some(PathsJson {
                paths: files,
                paths_version,
            }),
            ..InstallOptions::default()
        };
        let files = link_package(package_dir, prefix, driver, install_options)
            .await
            .map_err(|e| jdx_err::err!("failed to link {}: {}", archive.display(), e))?;
        paths.extend(files);
        Ok(InstalledPackage {
            index: index_json,
            paths,
        })
    }

    /// Whether `package` was split out of `main`: `main` names it `<main>-...`, gives it
    /// its own version and depends on that exact build. conda-forge moved `psql` and
    /// `pg_isready` out of `postgresql` into such a `postgresql-client`.
    fn is_split_package(main: &IndexJson, package: &IndexJson) -> bool {
        let name = package.name.as_normalized();
        let version = package.version.as_str();
        package.version == main.version
            && name
                .strip_prefix(main.name.as_normalized())
                .is_some_and(|rest| rest.starts_with('-'))
            && main.depends.iter().any(|spec| {
                spec.split_whitespace()
                    .map(|part| part.trim_start_matches('='))
                    .eq([name, &*version, package.build.as_str()])
            })
    }

    /// The files of the requested tool: those of its own package, which is installed
    /// last, and of the packages split out of it. Other dependencies are left out.
    fn requested_paths(mut packages: Vec<InstalledPackage>) -> Vec<PathsEntry> {
        let Some(main) = packages.pop() else {
            return Vec::new();
        };
        let mut paths = main.paths;
        for package in packages {
            if Self::is_split_package(&main.index, &package.index) {
                paths.extend(package.paths);
            }
        }
        paths
    }

    /// Extract PythonInfo from the solved records if a python package is present.
    /// This is needed to correctly install noarch python packages.
    fn python_info_from_records(
        records: &[RepoDataRecord],
        platform: CondaPlatform,
    ) -> Option<PythonInfo> {
        records
            .iter()
            .find(|r| r.package_record.name.as_normalized() == "python")
            .and_then(|r| {
                PythonInfo::from_version(
                    r.package_record.version.version(),
                    r.package_record.python_site_packages_path.as_deref(),
                    platform,
                )
                .ok()
            })
    }

    /// Extract PythonInfo from conda package basenames (for locked installs).
    /// Parses basenames using `ArchiveIdentifier` (`<name>-<version>-<build>` format).
    fn python_info_from_basenames(
        basenames: &[String],
        platform: CondaPlatform,
    ) -> Option<PythonInfo> {
        use rattler_conda_types::Version;
        use rattler_conda_types::package::ArchiveIdentifier;
        use std::str::FromStr;
        basenames.iter().find_map(|b| {
            let id = ArchiveIdentifier::from_str(b).ok()?;
            if id.name != "python" {
                return None;
            }
            let version = Version::from_str(&id.version).ok()?;
            PythonInfo::from_version(&version, None, platform).ok()
        })
    }

    fn read_lockfile_for_tool(&self, ctx: &InstallContext, tv: &ToolVersion) -> Result<Lockfile> {
        tv.request.read_lockfile(&ctx.config)
    }

    /// The `<name>==<version>` spec the solver is asked for.
    fn exact_match_spec(&self, version: &str) -> Result<MatchSpec> {
        exact_match_spec(&self.tool_name(), version)
    }

    /// Install from a fresh solve (no lockfile deps).
    async fn install_fresh(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
        platform_key: &str,
    ) -> Result<()> {
        let tool_name = self.tool_name();
        let match_spec = self.exact_match_spec(&tv.version)?;

        ctx.pr.set_message("fetching repodata".to_string());
        let raw_opts = tv.request.options().literal();
        let opts = CondaOptions::new(&raw_opts);
        // The tool's cutoff, not `ctx.before_date`, which an exact pin clears: an exact
        // version names no build, so a newer one is still held back where an older one
        // exists, and the install solves the same packages as `mise lock`.
        let records = self
            .solve_packages(
                vec![match_spec],
                Self::current_conda_platform()?,
                opts,
                ReleaseCutoff::of(tv),
            )
            .await?;

        // Separate main package from deps
        let tool_name_norm = tool_name.to_lowercase();
        let (main_vec, dep_records): (Vec<_>, Vec<_>) = records
            .into_iter()
            .partition(|r| r.package_record.name.as_normalized() == tool_name_norm);

        let main_record = main_vec
            .into_iter()
            .next()
            .ok_or_else(|| jdx_err::err!("main package {} not found in solve result", tool_name))?;

        // Build ordered list: deps first, main last
        let mut all_records = dep_records;
        all_records.push(main_record.clone());

        // Extract python info from solved records for noarch python packages
        let python_info =
            Self::python_info_from_records(&all_records, Self::current_conda_platform()?);

        // Download all in parallel
        ctx.pr
            .set_message(format!("downloading {} packages", all_records.len()));
        let private_dir = Self::private_archive_dir()?;
        let downloads = all_records
            .iter()
            .map(|record| (record.clone(), private_dir.path().to_path_buf()))
            .collect();
        let downloaded = parallel::parallel(downloads, Self::download_record).await?;

        // Create conda prefix and install driver
        let install_path = tv.install_path();
        file::remove_all(&install_path)?;
        file::create_dir_all(&install_path)?;
        let prefix = Prefix::create(&install_path)
            .map_err(|e| jdx_err::err!("failed to create conda prefix: {}", e))?;
        let driver = InstallDriver::default();

        let mut packages = Vec::new();
        let mut limit = InstallLimit::for_archives(&downloaded)?;
        for (record, archive) in all_records.iter().zip(downloaded.iter()) {
            let name = record.package_record.name.as_normalized();
            ctx.pr.set_message(format!("installing {name}"));
            let python_info = python_info.clone();
            let package =
                Self::install_package(archive, &prefix, &driver, python_info, &mut limit).await?;
            packages.push(package);
        }

        Self::make_bins_executable(&install_path)?;
        self.create_bin_launcher_dir(tv, &Self::requested_paths(packages))?;

        // Store lockfile info
        let n_deps = all_records.len() - 1; // all except main
        let dep_basenames: Vec<String> = all_records[..n_deps]
            .iter()
            .map(Self::record_basename)
            .collect();

        // The lockfile names packages without the login of the channel.
        let main_checksum = Self::checksum_for_lock(
            main_record.url.as_str(),
            Self::format_checksum(&main_record),
            &downloaded[n_deps],
        )?;
        let platform_info = tv
            .lock_platforms
            .entry(platform_key.to_string())
            .or_default();
        platform_info.url = Some(lock_url(main_record.url.as_str()));
        platform_info.checksum = main_checksum;
        platform_info.conda_deps = Some(dep_basenames.clone());

        // Store dep package info in tv.conda_packages for lockfile update. A package
        // whose channel publishes no checksum is pinned by the sha256 of the copy
        // just installed, so that `--locked` installs can check it.
        for (record, archive) in all_records[..n_deps].iter().zip(&downloaded) {
            let basename = Self::record_basename(record);
            let checksum = Self::format_checksum(record);
            let computed = checksum.is_none();
            tv.conda_packages.insert(
                (platform_key.to_string(), basename),
                CondaPackageInfo {
                    url: lock_url(record.url.as_str()),
                    checksum: Some(Self::pinned_checksum(checksum, archive)?),
                    computed,
                },
            );
        }

        Ok(())
    }

    /// Why `--locked` refuses the checksum the lockfile entry of `tool` on
    /// `platform_key` records for the tool's own package: the download is verified
    /// against the whole digest, so one that is not a full digest of its algorithm
    /// would fail only after downloading.
    fn locked_main_checksum_problem(
        tool: &str,
        platform_key: &str,
        checksum: Option<&str>,
    ) -> Option<jdx_err::Report> {
        let checksum = checksum.filter(|c| !hash::is_well_formed_checksum(c))?;
        Some(jdx_err::err!(
            "Invalid lockfile checksum {checksum:?} for {tool} on platform {platform_key} (--locked mode)\n\
            hint: Run `mise lock` to record checksums"
        ))
    }

    /// Why `--locked` refuses the dependency packages `deps` that the lockfile entry of
    /// `tool` on `platform_key`, whose own package is at `main_url`, names in
    /// `[conda-packages]`: one is missing, comes from another channel, has a checksum
    /// that cannot be verified, or, when `require_checksum`, has none.
    fn locked_dependencies_problem(
        lockfile: &Lockfile,
        tool: &str,
        platform_key: &str,
        main_url: &str,
        deps: &[String],
        require_checksum: bool,
    ) -> Option<jdx_err::Report> {
        for key in deps {
            let Some(package) = lockfile.get_conda_package(platform_key, key) else {
                return Some(jdx_err::err!(
                    "conda package {key} of {tool} is not in the [conda-packages] section of mise.lock for platform {platform_key} (--locked mode)\n\
                    hint: Run `mise lock` to record it"
                ));
            };
            if let Err(err) = Self::check_locked_dependency(key, package, main_url) {
                return Some(err);
            }
            match package.checksum.as_deref() {
                Some(checksum) if !hash::is_well_formed_checksum(checksum) => {
                    return Some(jdx_err::err!(
                        "Invalid lockfile checksum {checksum:?} for conda package {key} of {tool} on platform {platform_key} (--locked mode)\n\
                        hint: Run `mise lock` to record checksums"
                    ));
                }
                None if require_checksum => {
                    return Some(jdx_err::err!(
                        "No lockfile checksum found for conda package {key} of {tool} on platform {platform_key} (--locked mode)\n\
                        hint: Run `mise lock` to record checksums, or set locked_require_checksum = false"
                    ));
                }
                _ => {}
            }
        }
        None
    }

    /// The URL a locked install of a tool with `options` downloads `url`, a
    /// package URL from mise.lock, from: with the login of the tool's channel,
    /// which the lockfile leaves out, for a package on the channel's server, and
    /// as it is otherwise. The channel is read as plain text (`literal`), as
    /// the install reads it.
    pub(crate) fn locked_download_url(options: &ToolVersionOptions, url: &str) -> String {
        match (
            url::Url::parse(&CondaOptions::new(&options.literal()).channel_name()),
            url::Url::parse(url),
        ) {
            (Ok(channel), Ok(parsed)) => with_login_of(parsed, &channel).to_string(),
            _ => url.to_string(),
        }
    }

    /// Install using URLs stored in the lockfile (deterministic/reproducible path).
    async fn install_from_locked(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
        platform_key: &str,
    ) -> Result<()> {
        ctx.pr.set_message("using locked dependencies".to_string());

        let platform_info = tv
            .lock_platforms
            .get(platform_key)
            .ok_or_else(|| jdx_err::err!("no lock info for platform {}", platform_key))?;

        let main_url = platform_info
            .url
            .as_ref()
            .ok_or_else(|| jdx_err::err!("no URL in lockfile for {}", self.tool_name()))?
            .clone();
        let main_checksum = platform_info.checksum.clone();

        let dep_basenames = platform_info.conda_deps.clone().unwrap_or_default();
        let lockfile = self.read_lockfile_for_tool(ctx, tv)?;

        // Extract python info from basenames for noarch python packages
        let python_info =
            Self::python_info_from_basenames(&dep_basenames, Self::current_conda_platform()?);

        // Collect dep (url, checksum) pairs from lockfile (deps first, main last)
        let mut downloads: Vec<(String, Option<String>)> = vec![];
        for basename in &dep_basenames {
            if let Some(pkg_info) = lockfile.get_conda_package(platform_key, basename) {
                Self::check_locked_dependency(basename, pkg_info, &main_url)?;
                downloads.push((pkg_info.url.clone(), pkg_info.checksum.clone()));
            } else {
                return Err(jdx_err::err!(
                    "conda package {} not found in lockfile for {}",
                    basename,
                    platform_key
                ));
            }
        }
        downloads.push((main_url, main_checksum));
        let raw_opts = tv.request.options();
        for (url, _) in &mut downloads {
            *url = Self::locked_download_url(&raw_opts, url);
        }

        // The URL each archive came from, dependencies first and the main package last.
        let download_urls = downloads.iter().map(|(url, _)| url.clone()).collect_vec();
        ctx.pr
            .set_message(format!("downloading {} packages", downloads.len()));
        let private_dir = Self::private_archive_dir()?;
        let downloads = downloads
            .into_iter()
            .map(|(url, checksum)| (url, checksum, private_dir.path().to_path_buf()))
            .collect();
        let downloaded = parallel::parallel(downloads, Self::download_url_with_checksum).await?;

        let install_path = tv.install_path();
        file::remove_all(&install_path)?;
        file::create_dir_all(&install_path)?;
        let prefix = Prefix::create(&install_path)
            .map_err(|e| jdx_err::err!("failed to create conda prefix: {}", e))?;
        let driver = InstallDriver::default();

        let mut packages = Vec::new();
        let mut limit = InstallLimit::for_archives(&downloaded)?;
        for archive in &downloaded {
            let filename = archive.file_name().and_then(|n| n.to_str()).unwrap_or("?");
            ctx.pr.set_message(format!("installing {filename}"));
            let python_info = python_info.clone();
            let package =
                Self::install_package(archive, &prefix, &driver, python_info, &mut limit).await?;
            packages.push(package);
        }

        Self::make_bins_executable(&install_path)?;
        self.create_bin_launcher_dir(tv, &Self::requested_paths(packages))?;

        // Repopulate tv.conda_packages from lockfile so downstream lockfile update preserves entries
        for ((basename, url), archive) in dep_basenames.iter().zip(&download_urls).zip(&downloaded)
        {
            if let Some(pkg_info) = lockfile.get_conda_package(platform_key, basename) {
                tv.conda_packages.insert(
                    (platform_key.to_string(), basename.clone()),
                    Self::locked_dependency(pkg_info, url, archive)?,
                );
            }
        }
        if let Some(info) = tv.lock_platforms.get_mut(platform_key) {
            if let (Some(url), Some(archive)) = (download_urls.last(), downloaded.last()) {
                info.checksum = Self::checksum_for_lock(url, info.checksum.take(), archive)?;
            }
            Self::forget_locked_login(info);
        }

        Ok(())
    }

    /// Leave the channel login out of the main package URL an older lockfile
    /// recorded, as [`Self::locked_dependency`] does for the dependencies', so
    /// the lockfile update does not write it back. The package is the same, so
    /// its checksum stays.
    fn forget_locked_login(info: &mut PlatformInfo) {
        info.url = info.url.as_deref().map(lock_url);
    }

    /// A dependency entry from mise.lock as a locked install hands it to the
    /// lockfile update, after downloading `archive` from `url`: without the
    /// channel login an older lockfile may hold, which the install took back
    /// from the configured channel, and with a checksum, as for the main
    /// package ([`Self::checksum_for_lock`]). The writer drops the login too;
    /// this keeps it out of `tv.conda_packages` as well.
    fn locked_dependency(
        pkg_info: &CondaPackageInfo,
        url: &str,
        archive: &Path,
    ) -> Result<CondaPackageInfo> {
        Ok(CondaPackageInfo {
            url: lock_url(&pkg_info.url),
            checksum: Self::checksum_for_lock(url, pkg_info.checksum.clone(), archive)?,
            computed: false,
        })
    }

    /// The checksum to record for a dependency package whose `archive` this install
    /// downloaded and verified: `checksum`, the one its channel declares, or the sha256
    /// of that copy, which this install alone wrote, when the channel declares none.
    fn pinned_checksum(checksum: Option<String>, archive: &Path) -> Result<String> {
        match checksum {
            Some(checksum) => Ok(checksum),
            None => Ok(format!("sha256:{}", hash::file_hash_sha256(archive, None)?)),
        }
    }

    /// The checksum to record for `archive`, downloaded from `url`, when the
    /// lockfile names it without the login `url` holds. With none, `mise lock`
    /// would hash the archive again through the recorded URL, which the channel
    /// refuses without the login, so the downloaded archive is hashed now. A
    /// checksum the channel or lockfile gave stays as it is.
    fn checksum_for_lock(
        url: &str,
        checksum: Option<String>,
        archive: &Path,
    ) -> Result<Option<String>> {
        if checksum.is_some() || lock_url(url) == url {
            return Ok(checksum);
        }
        Ok(Some(format!(
            "sha256:{}",
            hash::file_hash_sha256(archive, None)?
        )))
    }

    fn make_bins_executable(install_path: &std::path::Path) -> Result<()> {
        let bin_path = if cfg!(windows) {
            install_path.join("Library").join("bin")
        } else {
            install_path.join("bin")
        };
        if bin_path.exists() {
            for entry in std::fs::read_dir(&bin_path)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_file() {
                    file::make_executable(&path)?;
                }
            }
        }
        Ok(())
    }

    /// Creates a `.mise-bins` directory with entries only for binaries from the requested
    /// tool: the main package and the packages split out of it (see `requested_paths`).
    /// Uses the PathsEntry lists returned by rattler's link_package to identify which files
    /// belong to them (excluding other transitive dependency binaries). Commands that
    /// need the package prefix get a launcher that activates it only for the command they
    /// start, so dependencies are available to that command without exposing their binaries
    /// on the user's PATH; the rest are plain symlinks. See `package_needs_activation`.
    fn create_bin_launcher_dir(&self, tv: &ToolVersion, main_paths: &[PathsEntry]) -> Result<()> {
        // `MISE_DATA_DIR` is only tilde-expanded, never absolutized, so `install_path()` can
        // be relative. Neither entry kind survives that: a relative symlink target resolves
        // against the link's own directory, and a relative path inside a launcher resolves
        // against whatever cwd the caller happens to have. Pin both to an absolute prefix.
        let install_path = std::path::absolute(tv.install_path()).wrap_err_with(|| {
            format!(
                "failed to resolve {}",
                file::display_path(tv.install_path())
            )
        })?;
        let symlink_dir = install_path.join(MISE_BINS_DIR);
        file::create_dir_all(&symlink_dir)?;
        let bin_dirs: &[&std::path::Path] = if cfg!(windows) {
            &[
                std::path::Path::new("Library/bin"),
                std::path::Path::new("Scripts"),
                std::path::Path::new("bin"),
            ]
        } else {
            &[std::path::Path::new("bin")]
        };

        let main_bin_names: BTreeSet<std::ffi::OsString> = main_paths
            .iter()
            .filter(|entry| {
                bin_dirs
                    .iter()
                    .any(|dir| entry.relative_path.starts_with(dir))
            })
            .filter_map(|entry| entry.relative_path.file_name().map(|name| name.to_owned()))
            .collect();

        // Windows always gets a launcher. There it does more than activate the prefix: the
        // entries in this directory are copies rather than symlinks, and the `.cmd` is what
        // keeps a copied `.exe` able to find the dependency DLLs brought along below.
        let needs_launcher =
            cfg!(windows) || Self::package_needs_activation(&install_path, &main_bin_names)?;

        for entry in main_paths {
            if !bin_dirs
                .iter()
                .any(|dir| entry.relative_path.starts_with(dir))
            {
                continue;
            }
            let Some(bin_name) = entry.relative_path.file_name() else {
                continue;
            };
            let src = install_path.join(&entry.relative_path);
            let dst = Self::bin_launcher_path(&symlink_dir, bin_name, cfg!(windows));
            if src.exists() && !dst.exists() {
                Self::place_bin_entry(
                    &install_path,
                    &src,
                    &dst,
                    needs_launcher,
                    file::make_symlink_or_copy,
                )?;
            }
        }

        // On Windows the entries above are copies, and a copied executable resolves its
        // imports from its own directory before anything on PATH. The DLLs it needs sit
        // next to the original and mostly belong to dependency packages, so the
        // main-package filter leaves them behind and the copy dies with
        // STATUS_DLL_NOT_FOUND (`conda:postgresql` needs 91 of them). Bring every DLL
        // along: they are libraries, not commands, so this does not put dependency
        // executables on PATH, which is what this directory exists to prevent.
        //
        // unix does not need it — the entries there are symlinks, and `$ORIGIN` in an
        // ELF RPATH resolves against the *target's* directory, so `../lib` still lands
        // inside the install.
        if cfg!(windows) {
            for dir in bin_dirs {
                let bin_dir = install_path.join(dir);
                // Only some of these exist in any given package. Anything other than a
                // missing directory has to surface: swallowing it would drop a DLL and
                // still report the install as a success, which lands the user right back
                // on the STATUS_DLL_NOT_FOUND this is meant to prevent.
                let entries = match std::fs::read_dir(&bin_dir) {
                    Ok(entries) => entries,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(err).wrap_err_with(|| {
                            format!("failed to read {}", file::display_path(&bin_dir))
                        });
                    }
                };
                for entry in entries {
                    let entry = entry.wrap_err_with(|| {
                        format!(
                            "failed to read an entry in {}",
                            file::display_path(&bin_dir)
                        )
                    })?;
                    let src = entry.path();
                    if !src
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
                    {
                        continue;
                    }
                    // Asked of the `DirEntry` rather than the path: `Path::is_file`
                    // reports a metadata failure as "not a file", which would skip a DLL
                    // that antivirus or a permission problem merely made unreadable for a
                    // moment. Anything not a directory is fair game, including a symlink.
                    let file_type = entry.file_type().wrap_err_with(|| {
                        format!(
                            "failed to stat {} in {}",
                            entry.file_name().to_string_lossy(),
                            file::display_path(&bin_dir)
                        )
                    })?;
                    if file_type.is_dir() {
                        continue;
                    }
                    let Some(name) = src.file_name() else {
                        continue;
                    };
                    let dst = symlink_dir.join(name);
                    if dst.exists() {
                        // First writer wins, and the order is deliberate: the main
                        // package's own DLLs are placed above, then `Library/bin` before
                        // `Scripts` and `bin`. A name reaching here twice means two bin
                        // directories disagree, which is worth seeing under --verbose.
                        trace!(
                            "conda: {} already present in {}, keeping the earlier one",
                            name.to_string_lossy(),
                            file::display_path(&symlink_dir)
                        );
                        continue;
                    }
                    file::hard_link_or_copy(&src, &dst)?;
                }
            }
        }
        Ok(())
    }

    /// Places one of the package's commands in `.mise-bins`.
    ///
    /// A command that needs the prefix activated gets a launcher; the rest are symlinked.
    /// A symlinked command is invoked as `<prefix>/.mise-bins/<name>` rather than
    /// `<prefix>/bin/<name>`, so its `argv[0]` differs from the launcher's. That is safe
    /// only because the two directories sit at the same depth: `dirname(argv[0])/../share`
    /// reaches `<prefix>/share` either way, and a sibling lookup finds the package's other
    /// commands, which this directory holds in full whenever it is symlinked. See
    /// `mise_bins_dir_sits_beside_bin`.
    ///
    /// Not everything in `bin` is a command. `conda:clangxx` ships its clang configuration,
    /// `arm64-apple-darwin-clang++.cfg`, beside the compiler, and clang reads that file from
    /// the directory of the driver path it is given. A tool that reads `compile_commands.json`
    /// (clang-tidy, clang-query, clang-check) takes that path as `.mise-bins/c++` and reads
    /// the `.cfg` there, so a launcher in its place hands clang a shell script as options.
    /// On unix a file that is neither a script nor a native executable therefore gets a
    /// symlink even when the commands get launchers. Windows decides this in
    /// `create_bin_launcher`, by extension.
    ///
    /// `link` is the symlink step, taken as an argument so the fallback below can be tested.
    fn place_bin_entry(
        prefix: &Path,
        src: &Path,
        dst: &Path,
        needs_launcher: bool,
        link: impl FnOnce(&Path, &Path) -> Result<()>,
    ) -> Result<()> {
        let is_command = cfg!(windows) || Self::is_unix_executable(src)?;
        if needs_launcher && is_command {
            return Self::create_bin_launcher(prefix, src, dst);
        }
        if let Err(err) = link(src, dst) {
            if !is_command {
                // A launcher would turn the file into a script. A copy reads the same as
                // the original, and anything it names relative to its own directory still
                // resolves, because `.mise-bins` is as deep in the prefix as `bin`.
                debug!(
                    "conda: symlinking {} failed, copying it instead: {err:#}",
                    file::display_path(dst)
                );
                return file::copy(src, dst);
            }
            // A filesystem that refuses symlinks would otherwise fail an install that used
            // to work, since every command was a written file before. Fall back to the
            // launcher: for this package its activation is unnecessary rather than wrong,
            // which is a better trade than no install at all.
            debug!(
                "conda: symlinking {} failed, falling back to a launcher: {err:#}",
                file::display_path(dst)
            );
            return Self::create_bin_launcher(prefix, src, dst);
        }
        Ok(())
    }

    /// Whether the commands in this package have to run through an activation launcher
    /// rather than a plain symlink in `.mise-bins`.
    ///
    /// The launcher activates the prefix for one command: it exports `CONDA_PREFIX`, sources
    /// `etc/conda/activate.d`, and puts the prefix's `bin` ahead of the user's `PATH` so the
    /// command can reach executables from its dependencies. Both of those carry a cost. The
    /// `PATH` is exported, so it survives the `exec` into the command and is inherited by
    /// everything the command spawns — a pager, an editor, a git hook — where the prefix's
    /// binaries shadow the user's. And the shell that does it is another process on every
    /// invocation.
    ///
    /// A package that ships no activation scripts, no dependency executables and no script
    /// entry points has nothing for any of that to do, so its commands are symlinked instead.
    /// That is the shape of a single-binary tool such as `conda:ripgrep` or `conda:onefetch`,
    /// where the prefix's `bin` holds only the tool itself: a symlink still resolves the
    /// package's own libraries, because `$ORIGIN` in an ELF RPATH is relative to the target.
    fn package_needs_activation(
        prefix: &Path,
        main_bin_names: &BTreeSet<std::ffi::OsString>,
    ) -> Result<bool> {
        // An activate.d script can export anything, PATH included, so its mere presence
        // means the command has to be started through the launcher.
        let activate_d = prefix.join("etc").join("conda").join("activate.d");
        match std::fs::read_dir(&activate_d) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.wrap_err_with(|| {
                        format!(
                            "failed to read an entry in {}",
                            file::display_path(&activate_d)
                        )
                    })?;
                    if entry
                        .path()
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("sh"))
                    {
                        return Ok(true);
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).wrap_err_with(|| {
                    format!("failed to read {}", file::display_path(&activate_d))
                });
            }
        }

        let bin_dir = prefix.join("bin");
        let entries = match std::fs::read_dir(&bin_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(err)
                    .wrap_err_with(|| format!("failed to read {}", file::display_path(&bin_dir)));
            }
        };
        for entry in entries {
            let entry = entry.wrap_err_with(|| {
                format!(
                    "failed to read an entry in {}",
                    file::display_path(&bin_dir)
                )
            })?;
            let file_type = entry.file_type().wrap_err_with(|| {
                format!(
                    "failed to stat {} in {}",
                    entry.file_name().to_string_lossy(),
                    file::display_path(&bin_dir)
                )
            })?;
            if file_type.is_dir() {
                continue;
            }
            if !main_bin_names.contains(&entry.file_name()) {
                // A dependency's executable. The command may shell out to it, and it is
                // reachable only while the launcher puts this directory on PATH.
                return Ok(true);
            }
            if Self::is_script(&entry.path())? {
                // A script entry point can expand `${CONDA_PREFIX}` (the bug `.mise-bins`
                // was introduced for) or take its interpreter off PATH.
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether `path` begins with a `#!` line.
    fn is_script(path: &Path) -> Result<bool> {
        Ok(Self::magic(path)?.starts_with(b"#!"))
    }

    /// Whether unix can `exec` the file at `path`: a `#!` script, an ELF binary, or a
    /// Mach-O binary, thin or universal.
    fn is_unix_executable(path: &Path) -> Result<bool> {
        const NATIVE: [[u8; 4]; 7] = [
            *b"\x7fELF",
            [0xfe, 0xed, 0xfa, 0xce],
            [0xfe, 0xed, 0xfa, 0xcf],
            [0xce, 0xfa, 0xed, 0xfe],
            [0xcf, 0xfa, 0xed, 0xfe],
            [0xca, 0xfe, 0xba, 0xbe],
            [0xca, 0xfe, 0xba, 0xbf],
        ];
        let magic = Self::magic(path)?;
        Ok(magic.starts_with(b"#!") || NATIVE.iter().any(|native| magic == native))
    }

    /// Up to the first four bytes of `path`, enough to tell scripts and native executables
    /// from data. Empty for a dangling symlink or a directory (a `bin` entry can be a
    /// symlink to one): neither is a command anyone can run, so the decision is left to
    /// the other checks rather than failing an install over it.
    fn magic(path: &Path) -> Result<Vec<u8>> {
        use std::io::Read;

        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => return Ok(Vec::new()),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err)
                    .wrap_err_with(|| format!("failed to stat {}", file::display_path(path)));
            }
        }
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err)
                    .wrap_err_with(|| format!("failed to open {}", file::display_path(path)));
            }
        };
        let mut magic = Vec::with_capacity(4);
        file.take(4)
            .read_to_end(&mut magic)
            .wrap_err_with(|| format!("failed to read {}", file::display_path(path)))?;
        Ok(magic)
    }

    fn bin_launcher_path(
        launcher_dir: &Path,
        bin_name: &std::ffi::OsStr,
        windows: bool,
    ) -> PathBuf {
        let launcher = launcher_dir.join(bin_name);
        if windows
            && launcher
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            launcher.with_extension("cmd")
        } else {
            launcher
        }
    }

    fn create_bin_launcher(prefix: &Path, target: &Path, launcher: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            file::write(launcher, Self::render_unix_launcher(prefix, target))?;
            file::make_executable(launcher)?;
        }

        #[cfg(windows)]
        {
            let needs_activation_launcher = target
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("exe")
                        || ext.eq_ignore_ascii_case("cmd")
                        || ext.eq_ignore_ascii_case("bat")
                });
            if needs_activation_launcher {
                file::write(launcher, Self::render_windows_launcher(prefix, target))?;
            } else {
                // Preserve the existing fallback for uncommon executable formats. Native
                // .exe files remain at their original path and are invoked by a .cmd launcher
                // so their adjacent dependency DLLs and prefix activation are both available.
                file::make_symlink_or_copy(target, launcher)?;
            }
        }

        Ok(())
    }

    #[cfg(any(unix, test))]
    fn render_unix_launcher(prefix: &Path, target: &Path) -> String {
        let prefix = shell_quote(&prefix.to_string_lossy());
        let target = shell_quote(&target.to_string_lossy());
        format!(
            "#!/bin/sh\n\
             export CONDA_PREFIX={prefix}\n\
             export CONDA_DEFAULT_ENV={prefix}\n\
             export CONDA_SHLVL=1\n\
             export PATH=\"$CONDA_PREFIX/bin${{PATH:+:$PATH}}\"\n\
             for _mise_conda_script in \"$CONDA_PREFIX\"/etc/conda/activate.d/*.sh; do\n\
             \tif [ -f \"$_mise_conda_script\" ]; then\n\
             \t\t. \"$_mise_conda_script\" || exit $?\n\
             \tfi\n\
             done\n\
             unset _mise_conda_script\n\
             exec {target} \"$@\"\n"
        )
    }

    #[cfg(any(windows, test))]
    fn render_windows_launcher(prefix: &Path, target: &Path) -> String {
        let prefix = cmd_escape_value(&prefix.to_string_lossy());
        let target = cmd_escape_value(&target.to_string_lossy());
        format!(
            "@echo off\r\n\
             setlocal\r\n\
             set \"CONDA_PREFIX={prefix}\"\r\n\
             set \"CONDA_DEFAULT_ENV={prefix}\"\r\n\
             set \"CONDA_SHLVL=1\"\r\n\
             set \"PATH={prefix};{prefix}\\Library\\mingw-w64\\bin;{prefix}\\Library\\usr\\bin;{prefix}\\Library\\bin;{prefix}\\Scripts;{prefix}\\bin;%PATH%\"\r\n\
             for %%F in (\"{prefix}\\etc\\conda\\activate.d\\*.bat\") do if exist \"%%~fF\" call \"%%~fF\"\r\n\
             for %%F in (\"{prefix}\\etc\\conda\\activate.d\\*.cmd\") do if exist \"%%~fF\" call \"%%~fF\"\r\n\
             call \"{target}\" %*\r\n\
             exit /b %ERRORLEVEL%\r\n"
        )
    }

    /// Resolve conda packages for lockfile's shared conda-packages section.
    /// Returns a map of basename -> CondaPackageInfo for deps of this tool on the given platform.
    pub(crate) async fn resolve_conda_packages(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<BTreeMap<String, CondaPackageInfo>> {
        let platform = Self::target_to_conda_platform(target);
        let tool_name = self.tool_name();
        let match_spec = self.exact_match_spec(&tv.version)?;

        let raw_opts = tv.request.options().literal();
        let opts = CondaOptions::new(&raw_opts);
        // As in `resolve_lock_info`, the errors leave out the fetch's and the solver's
        // own, which can quote a channel URL with a token in it.
        let specs = vec![match_spec];
        let records = Self::lock_records(
            Self::fetch_records(&specs, platform, opts),
            specs.clone(),
            platform,
            &tool_name,
            &target.to_key(),
            ReleaseCutoff::of(tv),
        )
        .await?;

        let tool_name_norm = tool_name.to_lowercase();
        let mut result = BTreeMap::new();
        for record in &records {
            if record.package_record.name.as_normalized() == tool_name_norm {
                continue;
            }
            let basename = Self::record_basename(record);
            let (checksum, computed) = match Self::format_checksum(record) {
                Some(checksum) => (checksum, false),
                None => (
                    Self::download_checksum(record.url.as_str())
                        .await
                        .wrap_err_with(|| {
                            format!("failed to download conda package {basename} to hash it")
                        })?,
                    true,
                ),
            };
            result.insert(
                basename,
                CondaPackageInfo {
                    url: lock_url(record.url.as_str()),
                    checksum: Some(checksum),
                    computed,
                },
            );
        }

        Ok(result)
    }

    /// The sha256 of the package at `url`, for a package whose channel publishes no
    /// checksum, so that `mise.lock` still pins it and `--locked` installs can check it.
    /// The archive is downloaded afresh to a copy of this run's own: the archive cache
    /// is reused only for a package a sha256 pins.
    async fn download_checksum(url: &str) -> Result<String> {
        let private_dir = Self::private_archive_dir()?;
        let dest = Self::archive_cache_path(url);
        let archive = Self::download_to(url, &dest, None, private_dir.path()).await?;
        Ok(format!(
            "sha256:{}",
            hash::file_hash_sha256(&archive, None)?
        ))
    }
}

/// The conda subdirs of the platforms mise locks by default.
const LOCKED_CONDA_PLATFORMS: [CondaPlatform; 5] = [
    CondaPlatform::Linux64,
    CondaPlatform::LinuxAarch64,
    CondaPlatform::Osx64,
    CondaPlatform::OsxArm64,
    CondaPlatform::Win64,
];

/// A solve that failed since the channel has no build of the requested version for the platform.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct NoBuild(String);

/// The `minimum_release_age` cutoff a solve chooses under.
#[derive(Debug, Clone, Copy)]
struct ReleaseCutoff {
    before: jiff::Timestamp,
    /// The request names the version being solved, rather than the cutoff
    /// having chosen it from a prefix or `latest`.
    exact_version: bool,
}

impl ReleaseCutoff {
    /// Whether `record` was released by the cutoff, or has no release date.
    fn is_old_enough(&self, record: &PackageRecord) -> bool {
        CondaBackend::record_released_at(record).is_none_or(|t| t <= self.before)
    }

    fn of(tv: &ToolVersion) -> Option<Self> {
        tv.before_date.map(|before| Self {
            before,
            exact_version: tv.request_pinned_this_version(),
        })
    }
}

/// Whether `record` is one of those `specs` ask for.
fn is_requested(specs: &[MatchSpec], record: &RepoDataRecord) -> bool {
    specs
        .iter()
        .any(|spec| spec.matches(&record.package_record))
}

/// Whether `spec` asks for one version, rather than any that starts like it.
fn names_one_version(spec: &MatchSpec) -> bool {
    use rattler_conda_types::{EqualityOperator, VersionSpec};
    matches!(
        spec.version,
        Some(VersionSpec::Exact(EqualityOperator::Equals, _))
    )
}

/// The message `mise lock` shows when solving `tool_name` for `target` fails:
/// it names the `minimum_release_age` cutoff the solver chose under, if any.
fn lock_solve_failure(tool_name: &str, target: &str, before: Option<jiff::Timestamp>) -> String {
    match before {
        Some(before) => format!(
            "failed to solve {tool_name} for {target} under the minimum_release_age cutoff {before}"
        ),
        None => format!("failed to solve {tool_name} for {target}"),
    }
}

/// Builds one `VersionInfo` per distinct version from repodata records.
///
/// A version has many builds and platform records, each with its own upload
/// `timestamp`. The earliest one is the date the version first became available,
/// which is the release date `minimum_release_age` should judge. A record's
/// `indexed_timestamp` (when the channel first listed it) is preferred over
/// `timestamp` (the build start, which the builder supplies). Records with
/// neither, or with a non-positive one, don't date the version.
fn collect_version_infos<'a>(
    records: impl IntoIterator<Item = &'a PackageRecord>,
) -> Vec<VersionInfo> {
    type Entry = (rattler_conda_types::Version, Option<jiff::Timestamp>);
    let mut by_version: BTreeMap<String, Entry> = BTreeMap::new();
    for record in records {
        let ts = CondaBackend::record_released_at(record);
        let (_, earliest) = by_version
            .entry(record.version.to_string())
            .or_insert_with(|| (record.version.version().clone(), None));
        *earliest = match (*earliest, ts) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    // Conda's own version order (conda's `VersionOrder`), not semver: channels
    // spell some versions in ways only conda orders right, such as tmux's
    // `3.7_`, `3.7b_`, `3.7c_`, `3.8_`, where the trailing underscore puts the
    // plain release before its letter releases. Versions conda considers
    // equal (`1.0` and `1.0.0`) keep their spelling order.
    by_version
        .into_iter()
        .sorted_by(|(a, (va, _)), (b, (vb, _))| va.cmp(vb).then_with(|| a.cmp(b)))
        .map(|(version, (_, ts))| VersionInfo {
            version,
            created_at: ts.map(|t| t.to_string()),
            ..Default::default()
        })
        .collect()
}

/// Whether `version` belongs to the fuzzy `query` for a conda package.
///
/// conda-forge appends `_` to some versions so that conda orders a plain
/// release before its letter releases (tmux publishes `3.7_`, `3.7b_`, `3.8_`;
/// conda puts `3.7` after `3.7b`). Such a version is the release its spelling
/// without the underscore names, so the query `3.8` selects `3.8_` as it
/// would `3.8`.
fn conda_fuzzy_version_matches(query: &str, version: &str) -> bool {
    crate::backend::fuzzy_version_matches(query, version)
        || version
            .strip_suffix('_')
            .is_some_and(|v| !v.is_empty() && crate::backend::fuzzy_version_matches(query, v))
}

#[async_trait]
impl Backend for CondaBackend {
    fn option_spec(&self) -> Option<crate::backend::OptionSpec> {
        Some(crate::backend::OptionSpec::new(&["tool_conda_options"]))
    }

    fn get_type(&self) -> BackendType {
        BackendType::Conda
    }

    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    fn locked_dependencies_error(
        &self,
        config: &Config,
        tv: &ToolVersion,
        platform_key: &str,
        locked_platform: Option<&PlatformInfo>,
    ) -> Option<jdx_err::Report> {
        let locked_platform = locked_platform?;
        if let Some(err) = Self::locked_main_checksum_problem(
            &tv.style(),
            platform_key,
            locked_platform.checksum.as_deref(),
        ) {
            return Some(err);
        }
        let deps = locked_platform.conda_deps.as_deref()?;
        let main_url = locked_platform.url.as_deref()?;
        if deps.is_empty() {
            return None;
        }
        let lockfile = match tv.request.read_lockfile(config) {
            Ok(lockfile) => lockfile,
            Err(err) => return Some(err),
        };
        let settings = Settings::get();
        let require_checksum = settings
            .locked_require_checksum
            .unwrap_or(settings.generate_lockfiles());
        Self::locked_dependencies_problem(
            &lockfile,
            &tv.style(),
            platform_key,
            main_url,
            deps,
            require_checksum,
        )
    }

    fn remote_version_listing_tool_option_keys(&self) -> &'static [&'static str] {
        &["channel"]
    }

    fn resolve_lockfile_options(
        &self,
        request: &crate::toolset::ToolRequest,
        _target: &PlatformTarget,
    ) -> Result<BTreeMap<String, String>> {
        let raw_opts = request.options().literal();
        Ok(CondaOptions::new(&raw_opts).lockfile_options())
    }

    async fn _list_remote_versions(&self, config: &Arc<Config>) -> Result<Vec<VersionInfo>> {
        let raw_opts = config
            .get_tool_opts_with_overrides(&self.ba)
            .await?
            .literal();
        let opts = CondaOptions::new(&raw_opts);
        let channel = opts.channel()?;
        let tool_name = self.tool_name();
        let repodata = Self::query_package(conda_package_name(&tool_name)?, channel)
            .await
            .map_err(|e| jdx_err::err!("failed to list versions for '{tool_name}': {e}"))?;

        let versions = collect_version_infos(
            repodata
                .iter()
                .flat_map(|data| data.into_iter().map(|record| &record.package_record)),
        );

        Ok(versions)
    }

    /// Versions are not marked as pre-releases by the channel, so the shared
    /// listing marks the ones whose version looks like one.
    fn mark_prereleases_from_version_pattern(&self) -> bool {
        true
    }

    /// The shared matcher, plus conda-forge's trailing-underscore spellings:
    /// `3.8` selects `3.8_`. See `conda_fuzzy_version_matches`.
    fn fuzzy_match_filter(
        &self,
        versions: Vec<String>,
        query: &str,
        filter_prereleases: bool,
    ) -> Vec<String> {
        versions
            .into_iter()
            .filter(|v| {
                v == query
                    || (!(filter_prereleases
                        && (crate::plugins::VERSION_REGEX.is_match(v)
                            || self.is_backend_prerelease(v)))
                        && conda_fuzzy_version_matches(query, v))
            })
            .collect()
    }

    /// `3.8` also selects `3.8_`, which the shared matcher does not.
    fn fuzzy_match_stays_within_shared_matcher(&self) -> bool {
        false
    }

    /// The versions available depend on the channel (the `channel` option or
    /// `conda.channel`) and on this machine's platform, which the shared
    /// versions host's one list cannot describe, so conda lists from its
    /// channel and caches per channel and platform.
    async fn remote_version_cache_context(&self, config: &Arc<Config>) -> Result<Option<String>> {
        let raw_opts = config
            .get_tool_opts_with_overrides(&self.ba)
            .await?
            .literal();
        let channel = CondaOptions::new(&raw_opts).channel_name();
        Ok(Some(format!(
            "{channel}@{}",
            Self::current_conda_platform()?
        )))
    }

    async fn install_version_(
        &self,
        ctx: &InstallContext,
        mut tv: ToolVersion,
    ) -> Result<ToolVersion> {
        let platform_key = self.get_platform_key();
        let has_locked = tv
            .lock_platforms
            .get(&platform_key)
            .and_then(|p| p.url.as_ref())
            .is_some();

        if has_locked {
            self.install_from_locked(ctx, &mut tv, &platform_key)
                .await?;
        } else {
            self.install_fresh(ctx, &mut tv, &platform_key).await?;
        }

        Ok(tv)
    }

    async fn resolve_lock_info(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        let platform = Self::target_to_conda_platform(target);
        let tool_name = self.tool_name();
        let match_spec = self.exact_match_spec(&tv.version)?;

        let raw_opts = tv.request.options().literal();
        let opts = CondaOptions::new(&raw_opts);
        // `mise lock` shows only these errors' own messages, so they say which
        // step failed and, for the solve, name the `minimum_release_age` cutoff
        // themselves. The fetch's and the solver's errors stay out of them: they
        // can quote a channel URL with a token in its path or query.
        let specs = vec![match_spec];
        let records = Self::lock_records(
            Self::fetch_records(&specs, platform, opts),
            specs.clone(),
            platform,
            &tool_name,
            &target.to_key(),
            ReleaseCutoff::of(tv),
        )
        .await;
        let records = match records {
            Err(e)
                if e.is::<NoBuild>()
                    && Self::has_build_elsewhere(&specs[0], platform, opts).await =>
            {
                return Err(crate::errors::Error::UnsupportedTarget(format!(
                    "conda package {tool_name}@{} has no build for {}",
                    tv.version,
                    target.to_key()
                ))
                .into());
            }
            records => records?,
        };

        let tool_name_norm = tool_name.to_lowercase();
        let mut main_record = None;
        let mut dep_basenames: Vec<String> = vec![];

        for record in &records {
            if record.package_record.name.as_normalized() == tool_name_norm {
                main_record = Some(record.clone());
            } else {
                dep_basenames.push(Self::record_basename(record));
            }
        }

        let main = main_record.ok_or_else(|| {
            jdx_err::err!(
                "conda solve for {tool_name} on {} did not return the requested package",
                target.to_key()
            )
        })?;
        // A channel that leaves out the sha256 has the archive hashed through
        // the URL that still holds the channel login.
        let mut checksum = Self::format_checksum(&main);
        let url = crate::backend::static_helpers::resolve_lock_url(
            main.url.as_str(),
            None,
            &mut checksum,
        )
        .await?;
        Ok(PlatformInfo {
            download_url: crate::lockfile::LoginUrl::of(main.url.as_str()),
            url: Some(url),
            checksum,
            size: None,
            url_api: None,
            conda_deps: Some(dep_basenames),
            ..Default::default()
        })
    }

    async fn list_bin_paths(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Result<Vec<PathBuf>> {
        let install_path = tv.install_path();
        let mise_bins = install_path.join(MISE_BINS_DIR);
        if mise_bins.exists() {
            return Ok(vec![runtime_path_for_install_path(tv, mise_bins)]);
        }

        // Fallback for tools installed before this change
        let bin_paths = if cfg!(windows) {
            // Conda packages on Windows can put binaries in either location
            // depending on the build variant (MSVC vs MSYS2/MinGW)
            vec![
                install_path.join("Library").join("bin"),
                install_path.join("bin"),
            ]
        } else {
            vec![install_path.join("bin")]
        };

        Ok(bin_paths
            .into_iter()
            .map(|path| runtime_path_for_install_path(tv, path))
            .collect())
    }
}

#[cfg(any(unix, test))]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(any(windows, test))]
fn cmd_escape_value(value: &str) -> String {
    value
        .replace('^', "^^")
        .replace('%', "%%")
        .replace('&', "^&")
        .replace('|', "^|")
        .replace('<', "^<")
        .replace('>', "^>")
        .replace('"', "^\"")
}

/// The conda package name of a tool.
fn conda_package_name(tool_name: &str) -> Result<rattler_conda_types::PackageName> {
    use std::str::FromStr;
    rattler_conda_types::PackageName::from_str(tool_name)
        .map_err(|e| jdx_err::err!("invalid conda package name '{tool_name}': {e}"))
}

/// Search the `conda.channel` channel for packages matching `query`.
///
/// anaconda.org's search covers every channel on the site and returns at most
/// 100 packages in alphabetical order, so for a common word it can leave out the
/// channel's package of exactly that name. When it does, or when anaconda.org
/// does not host the channel, that one name is looked up in the channel itself.
///
/// A failure of either fails the search, so that partial results are not cached.
pub(crate) async fn search_tools(query: &str, limit: usize) -> Result<Vec<vfox::BackendTool>> {
    let channel = search_channel()?;
    let mut channel_url = url::Url::clone(channel.base_url.url());
    apply_url_replacements(&mut channel_url);
    let mut tools = match anaconda_owner(&channel_url) {
        Some(owner) => search_anaconda(query, &owner).await?,
        None => vec![],
    };
    if let Ok(name) = conda_package_name(query)
        && !tools.iter().any(|t| t.name == name.as_normalized())
    {
        // The error can quote a channel URL with a token in it, so it is dropped.
        let repodata = CondaBackend::query_package(name.clone(), channel)
            .await
            .map_err(|_| jdx_err::err!("failed to fetch repodata from the conda channel"))?;
        if repodata.iter().any(|data| !data.is_empty()) {
            tools.push(vfox::BackendTool {
                name: name.as_normalized().to_string(),
                description: None,
            });
        }
    }
    rank_search_results(&mut tools, query);
    tools.truncate(limit);
    Ok(tools)
}

fn search_channel() -> Result<Channel> {
    CondaOptions::new(&ToolVersionOptions::default()).channel()
}

/// What a search's results depend on besides the query, so that cached ones are not
/// reused after it changes: the channel, resolved because a relative `conda.channel`
/// depends on the current directory, and `url_replacements`, whole because a rule can
/// match any of the requests a search makes.
pub(crate) fn search_registry() -> Result<String> {
    let channel = search_channel()?;
    let replacements = &Settings::get().url_replacements;
    Ok(format!("{} {replacements:?}", channel.base_url.url()))
}

/// The anaconda.org account that owns the channel at `url`, or `None` for one the
/// search cannot answer for: served from somewhere else, such as the mirror
/// `url_replacements` sends it to, or limited to a label.
fn anaconda_owner(url: &url::Url) -> Option<String> {
    if url.host_str() != Some("conda.anaconda.org") {
        return None;
    }
    let mut segments = url.path_segments()?.filter(|s| !s.is_empty());
    let owner = segments.next()?.to_string();
    segments.next().is_none().then_some(owner)
}

async fn search_anaconda(query: &str, owner: &str) -> Result<Vec<vfox::BackendTool>> {
    #[derive(Deserialize)]
    struct SearchPackage {
        name: String,
        summary: Option<String>,
        owner: String,
        #[serde(default)]
        package_types: Vec<String>,
    }

    let url = url::Url::parse_with_params(ANACONDA_SEARCH_URL, [("name", query)])?;
    let packages: Vec<SearchPackage> = HTTP_FETCH.json(url).await?;
    Ok(packages
        .into_iter()
        .filter(|p| p.owner == owner && p.package_types.iter().any(|t| t == "conda"))
        .map(|p| vfox::BackendTool {
            name: p.name,
            description: p.summary,
        })
        .collect())
}

/// Order alphabetical results so that a limit keeps the closest names: the exact
/// one, then those starting with `query`, then the shortest.
fn rank_search_results(tools: &mut [vfox::BackendTool], query: &str) {
    let query = query.to_lowercase();
    tools.sort_by_cached_key(|tool| {
        let name = tool.name.to_lowercase();
        (name != query, !name.starts_with(&query), name.len(), name)
    });
}

/// Build the `<name>==<version>` match spec from its parts.
///
/// Formatting the version into a match spec string and parsing that would
/// honour the match spec grammar inside the version (`[url=...]`, `channel::`,
/// a build string), and the version can come from a plain tool list that loads
/// without trust. Only the version spec grammar applies to the version here,
/// and only to name one version or a `.*` prefix of one: a group such as
/// `3.46.0|>=0` would widen the request to other versions.
fn exact_match_spec(tool_name: &str, version: &str) -> Result<MatchSpec> {
    use rattler_conda_types::{EqualityOperator, StrictRangeOperator, VersionSpec};
    let name = conda_package_name(tool_name)?;
    let invalid = |reason: String| {
        jdx_err::err!("invalid conda version '{version}' for {tool_name}: {reason}")
    };
    let spec = VersionSpec::from_str(&format!("=={version}"), ParseStrictness::Lenient)
        .map_err(|e| invalid(e.to_string()))?;
    if !matches!(
        spec,
        VersionSpec::Exact(EqualityOperator::Equals, _)
            | VersionSpec::StrictRange(StrictRangeOperator::StartsWith, _)
    ) {
        return Err(invalid("not a single version".to_string()));
    }
    Ok(MatchSpec {
        name: rattler_conda_types::PackageNameMatcher::Exact(name),
        version: Some(spec),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::InstallLimit;
    use super::{CondaBackend, CondaOptions, CondaPackageInfo, MISE_BINS_DIR, rewrite_request_url};
    #[cfg(unix)]
    use crate::file;
    use crate::file::ExtractLimit;
    use crate::toolset::ToolVersionOptions;
    use itertools::Itertools;
    use rattler_conda_types::package::{
        ArchiveIdentifier, CondaArchiveType, DistArchiveType, IndexJson,
    };
    use rattler_conda_types::{
        PackageName, PackageRecord, RepoDataRecord, Version, package::DistArchiveIdentifier,
    };
    use std::collections::BTreeMap;
    #[cfg(unix)]
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    #[cfg(unix)]
    use std::process::Command;
    use std::str::FromStr;
    use url::Url;

    #[test]
    fn anaconda_owner_names_only_channels_the_search_covers() {
        for (channel, owner) in [
            ("conda-forge", Some("conda-forge")),
            ("https://conda.anaconda.org/my-team", Some("my-team")),
            ("https://conda.anaconda.org/my-team/label/dev", None),
            ("https://conda.anaconda.org/t/secret/my-team", None),
            ("https://conda.example.com/my-team", None),
        ] {
            let mut raw = ToolVersionOptions::default();
            raw.opts
                .insert("channel".to_string(), toml::Value::String(channel.into()));
            let parsed = CondaOptions::new(&raw).channel().unwrap();
            assert_eq!(
                super::anaconda_owner(parsed.base_url.url()).as_deref(),
                owner,
                "{channel}"
            );
        }
    }

    #[test]
    fn search_results_put_the_closest_names_first() {
        let mut tools = [
            "dagster-postgres",
            "postgresql-client",
            "postgresql",
            "postgres",
        ]
        .map(|name| vfox::BackendTool {
            name: name.to_string(),
            description: None,
        });
        super::rank_search_results(&mut tools, "Postgres");
        assert_eq!(
            tools.map(|t| t.name),
            [
                "postgres",
                "postgresql",
                "postgresql-client",
                "dagster-postgres"
            ]
        );
    }

    /// An older lockfile may hold the channel login in the main package URL;
    /// a locked install leaves it out and keeps the checksum.
    #[test]
    fn locked_install_leaves_the_channel_login_out_of_the_main_package() {
        let mut info = crate::lockfile::PlatformInfo {
            url: Some("https://ci:token@conda.example/main/linux-64/tool-1.0-0.conda".to_string()),
            checksum: Some("sha256:abcd".to_string()),
            ..Default::default()
        };
        CondaBackend::forget_locked_login(&mut info);
        assert_eq!(
            info.url.as_deref(),
            Some("https://conda.example/main/linux-64/tool-1.0-0.conda")
        );
        assert_eq!(info.checksum.as_deref(), Some("sha256:abcd"));
    }

    /// The same for a dependency entry the locked install copies from
    /// mise.lock. One an older lockfile recorded with the login and no
    /// checksum gets the checksum of the archive downloaded through the login,
    /// as the main package does, since `mise lock` could not fetch it again
    /// through the recorded URL.
    #[test]
    fn locked_install_leaves_the_channel_login_out_of_the_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("libfoo-1.0-0.conda");
        std::fs::write(&archive, b"archive").unwrap();
        let url = "https://ci:token@conda.example/main/linux-64/libfoo-1.0-0.conda";
        let plain = "https://conda.example/main/linux-64/libfoo-1.0-0.conda";
        let dependency = CondaPackageInfo {
            url: url.to_string(),
            checksum: Some("sha256:abcd".to_string()),
            computed: false,
        };
        assert_eq!(
            CondaBackend::locked_dependency(&dependency, url, &archive).unwrap(),
            CondaPackageInfo {
                url: plain.to_string(),
                checksum: Some("sha256:abcd".to_string()),
                computed: false,
            }
        );

        let unhashed = CondaPackageInfo {
            checksum: None,
            ..dependency
        };
        let sha256 = format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&archive, None).unwrap()
        );
        assert_eq!(
            CondaBackend::locked_dependency(&unhashed, url, &archive).unwrap(),
            CondaPackageInfo {
                url: plain.to_string(),
                checksum: Some(sha256),
                computed: false,
            }
        );
    }

    /// An archive fetched through the channel login with no checksum is hashed
    /// before the lockfile drops the login, since `mise lock` could not fetch
    /// it again through the recorded URL.
    #[test]
    fn archive_without_a_checksum_is_hashed_before_its_login_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("tool-1.0-0.conda");
        std::fs::write(&archive, b"archive").unwrap();
        let sha256 = format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&archive, None).unwrap()
        );
        let login = "https://ci:token@conda.example/main/linux-64/tool-1.0-0.conda";
        let plain = "https://conda.example/main/linux-64/tool-1.0-0.conda";

        assert_eq!(
            CondaBackend::checksum_for_lock(login, None, &archive).unwrap(),
            Some(sha256)
        );
        assert_eq!(
            CondaBackend::checksum_for_lock(login, Some("sha256:abcd".to_string()), &archive)
                .unwrap()
                .as_deref(),
            Some("sha256:abcd")
        );
        assert_eq!(
            CondaBackend::checksum_for_lock(plain, None, &archive).unwrap(),
            None
        );
    }

    /// The version can come from a plain tool list that loads without trust,
    /// so the match spec grammar must not apply to it.
    #[test]
    fn exact_match_spec_reads_the_version_as_a_version_only() {
        let spec = super::exact_match_spec("sqlite", "3.46.0").unwrap();
        assert_eq!(spec.to_string(), "sqlite ==3.46.0");
        assert!(spec.url.is_none());
        assert!(super::exact_match_spec("sqlite", "3.12.*").is_ok());
        for version in [
            "ref:sqlite[url=http://127.0.0.1:20319/sqlite-3.46.0-h0.tar.bz2]",
            "3.46.0[url=/proc/self/cwd/sqlite-3.46.0-h0.tar.bz2]",
            "3.46.0[url=http://example.invalid/x.tar.bz2]",
            "3.46.0 h0",
            "conda-forge::3.46.0",
            "3.46.0|>=0",
            "3.46.0,>=0",
            "*",
        ] {
            assert!(
                super::exact_match_spec("sqlite", version).is_err(),
                "{version}"
            );
        }
        assert!(super::exact_match_spec("sqlite[url=http://example.invalid/x]", "1").is_err());
    }

    fn make_record(name: &str, version: &str, build: &str, url: &str) -> RepoDataRecord {
        let archive_id = ArchiveIdentifier {
            name: name.to_string(),
            version: version.to_string(),
            build_string: build.to_string(),
        };
        let conda_type = if url.ends_with(".conda") {
            CondaArchiveType::Conda
        } else {
            CondaArchiveType::TarBz2
        };
        RepoDataRecord {
            package_record: PackageRecord::new(
                PackageName::from_str(name).unwrap(),
                Version::from_str(version).unwrap(),
                rattler_conda_types::package::BuildString::new_unchecked(build),
            ),
            identifier: DistArchiveIdentifier::new(archive_id, DistArchiveType::Conda(conda_type)),
            url: Url::parse(url).unwrap(),
            channel: None,
        }
    }

    #[test]
    fn version_infos_use_earliest_timestamp() {
        use rattler_conda_types::utils::TimestampMs;
        let ms =
            |s: &str| TimestampMs::from_timestamp_millis(s.parse::<jiff_0_2::Timestamp>().unwrap());
        let mut a = make_record("vim", "9.1.0", "a_0", "https://x.invalid/a.conda").package_record;
        a.timestamp = Some(ms("2024-03-02T00:00:00Z"));
        let mut b = make_record("vim", "9.1.0", "b_1", "https://x.invalid/b.conda").package_record;
        b.timestamp = Some(ms("2024-03-01T00:00:00Z"));
        let c = make_record("vim", "9.1.0", "c_2", "https://x.invalid/c.conda").package_record;
        let undated =
            make_record("vim", "9.0.0", "a_0", "https://x.invalid/d.conda").package_record;
        let infos = super::collect_version_infos([&a, &b, &c, &undated]);
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].version, "9.0.0");
        assert_eq!(infos[0].created_at, None);
        assert_eq!(infos[1].version, "9.1.0");
        assert_eq!(infos[1].created_at.as_deref(), Some("2024-03-01T00:00:00Z"));
    }

    fn listed_order(versions: &[&str]) -> Vec<String> {
        let records: Vec<_> = versions
            .iter()
            .map(|v| make_record("pkg", v, "h0_0", "https://x.invalid/a.conda").package_record)
            .collect();
        super::collect_version_infos(&records)
            .into_iter()
            .map(|v| v.version)
            .collect()
    }

    #[test]
    fn version_infos_follow_conda_order_for_tmux() {
        // conda-forge's tmux appends `_` so conda orders `3.7_` before `3.7b_`;
        // without it `3.6` sorts after `3.6a` and `3.6b`. Checked against
        // conda's `VersionOrder`.
        let order = listed_order(&[
            "3.8_", "2.2", "3.6b", "3.7c_", "3.0a", "3.6a", "3.7_", "3.7b_", "3.0", "2.9a", "3.6",
        ]);
        assert_eq!(
            order,
            [
                "2.2", "2.9a", "3.0a", "3.0", "3.6a", "3.6b", "3.6", "3.7_", "3.7b_", "3.7c_",
                "3.8_"
            ]
        );
    }

    #[test]
    fn version_infos_follow_conda_order_for_plain_versions() {
        let order = listed_order(&[
            "1.10.0",
            "1.2.0",
            "1.9.1",
            "2.0.0rc1",
            "1.2.0.post1",
            "2.0.0",
            "1.2.0dev1",
            "0.9",
        ]);
        assert_eq!(
            order,
            [
                "0.9",
                "1.2.0dev1",
                "1.2.0",
                "1.2.0.post1",
                "1.9.1",
                "1.10.0",
                "2.0.0rc1",
                "2.0.0"
            ]
        );
    }

    #[test]
    fn prefix_query_selects_trailing_underscore_version() {
        use super::conda_fuzzy_version_matches as m;
        assert!(m("3.8", "3.8_"));
        assert!(m("3", "3.8_"));
        assert!(m("3.8_", "3.8_"));
        assert!(m("latest", "3.8_"));
        assert!(m("3.7", "3.7_"));
        assert!(!m("3.7", "3.7b_"));
        assert!(!m("3.8", "3.80_"));
        assert!(!m("3.8", "3.7_"));
        assert!(m("3.8", "3.8.1"));
        assert!(!m("3.8", "3.81"));
    }

    #[test]
    fn version_infos_prefer_indexed_timestamp() {
        use rattler_conda_types::utils::TimestampMs;
        let ms = |s: &str| TimestampMs::from_timestamp_millis(s.parse().unwrap());
        let mut a = make_record("vim", "9.1.0", "a_0", "https://x.invalid/a.conda").package_record;
        a.timestamp = Some(ms("2020-01-01T00:00:00Z"));
        a.indexed_timestamp = Some(ms("2024-03-01T00:00:00Z"));
        let infos = super::collect_version_infos([&a]);
        assert_eq!(infos[0].created_at.as_deref(), Some("2024-03-01T00:00:00Z"));
    }

    #[test]
    fn minimum_release_age_hides_too_new_conda_version() {
        use rattler_conda_types::utils::TimestampMs;
        let mut new =
            make_record("vim", "9.2.0", "a_0", "https://x.invalid/a.conda").package_record;
        new.timestamp = Some(TimestampMs::from_timestamp_millis(
            "2024-06-10T00:00:00Z".parse().unwrap(),
        ));
        let mut old =
            make_record("vim", "9.1.0", "a_0", "https://x.invalid/b.conda").package_record;
        old.timestamp = Some(TimestampMs::from_timestamp_millis(
            "2024-01-01T00:00:00Z".parse().unwrap(),
        ));
        let infos = super::collect_version_infos([&new, &old]);
        let cutoff: jiff::Timestamp = "2024-06-01T00:00:00Z".parse().unwrap();
        let kept = crate::backend::VersionInfo::filter_by_date(infos, cutoff);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].version, "9.1.0");
    }

    #[tokio::test]
    async fn a_lock_solve_names_the_cutoff_it_solved_under() {
        use super::{CondaPlatform, exact_match_spec};
        use rattler_conda_types::utils::TimestampMs;
        let mut new = make_record(
            "vim",
            "9.2.0",
            "a_0",
            "https://conda.anaconda.org/conda-forge/noarch/a.conda",
        );
        new.package_record.timestamp = Some(TimestampMs::from_timestamp_millis(
            "2024-06-10T00:00:00Z".parse().unwrap(),
        ));
        new.package_record.subdir = "noarch".to_string();
        let cutoff: jiff::Timestamp = "2024-06-01T00:00:00Z".parse().unwrap();
        let spec = || vec![exact_match_spec("vim", "9.2.0").unwrap()];
        let lock = |fetched: jdx_err::Result<Vec<_>>, before: Option<jiff::Timestamp>| {
            CondaBackend::lock_records(
                async { fetched },
                spec(),
                CondaPlatform::NoArch,
                "vim",
                "linux-x64",
                before.map(|before| super::ReleaseCutoff {
                    before,
                    exact_version: false,
                }),
            )
        };

        // The solver chose under the cutoff, so the failure names it.
        let err = lock(Ok(vec![new.clone()]), Some(cutoff)).await.unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "failed to solve vim for linux-x64 under the minimum_release_age cutoff 2024-06-01T00:00:00Z"
        );
        // A fetch failure says so, with nothing of the fetch's own error, chain
        // included, left to print a channel token.
        let err = lock(
            Err(jdx_err::err!("https://example.invalid/conda?token=secret")),
            Some(cutoff),
        )
        .await
        .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "failed to fetch conda repodata for vim for linux-x64"
        );
        // Without the cutoff the same records solve.
        let solved = lock(Ok(vec![new]), None).await.unwrap();
        assert_eq!(solved.len(), 1);
    }

    /// Only a version with no build at all may be recorded as one the platform does not have.
    /// One that is too new, or whose dependencies are missing, has a build.
    #[tokio::test]
    async fn a_failed_lock_solve_tells_a_missing_build_from_an_unsolvable_one() {
        use super::{CondaPlatform, NoBuild, exact_match_spec};
        use crate::errors::Unsolvable;
        let lock = |fetched: Vec<_>, before: Option<jiff::Timestamp>| {
            CondaBackend::lock_records(
                async { Ok(fetched) },
                vec![exact_match_spec("vim", "9.2.0").unwrap()],
                CondaPlatform::NoArch,
                "vim",
                "macos-arm64",
                before.map(|before| super::ReleaseCutoff {
                    before,
                    exact_version: false,
                }),
            )
        };
        let old = released("vim-9.1.0-0", OLD, &[]);
        let new = released("vim-9.2.0-0", NEW, &[]);
        let needs_missing = released("vim-9.2.0-0", OLD, &["not-there"]);

        for fetched in [vec![], vec![old]] {
            let err = lock(fetched, None).await.unwrap_err();
            assert!(err.is::<NoBuild>(), "{err:#}");
        }
        let cutoff = Some("2024-06-01T00:00:00Z".parse().unwrap());
        for (fetched, before) in [(new, cutoff), (needs_missing, None)] {
            let err = lock(vec![fetched], before).await.unwrap_err();
            assert!(err.is::<Unsolvable>(), "{err:#}");
        }
    }

    #[test]
    fn minimum_release_age_holds_back_too_new_builds_of_a_version() {
        use rattler_conda_types::utils::TimestampMs;
        let at = |s: &str| Some(TimestampMs::from_timestamp_millis(s.parse().unwrap()));
        let channel = "https://conda.anaconda.org/conda-forge/linux-64";
        let mut old_build = make_record("vim", "9.1.0", "a_0", &format!("{channel}/a.conda"));
        old_build.package_record.timestamp = at("2024-01-01T00:00:00Z");
        let mut new_build = make_record("vim", "9.1.0", "b_1", &format!("{channel}/b.conda"));
        new_build.package_record.timestamp = at("2024-06-10T00:00:00Z");
        let mut new_dep = make_record("zlib", "1.3.1", "h_2", &format!("{channel}/z.conda"));
        new_dep.package_record.timestamp = at("2020-01-01T00:00:00Z");
        new_dep.package_record.indexed_timestamp = at("2024-06-10T00:00:00Z");
        let undated = make_record("ncurses", "6.5", "h_0", &format!("{channel}/n.conda"));
        let records = vec![old_build, new_build, new_dep, undated];

        let cutoff: jiff::Timestamp = "2024-06-01T00:00:00Z".parse().unwrap();
        let builds = |kept: Vec<&RepoDataRecord>| {
            kept.iter()
                .map(|r| r.package_record.build.to_string())
                .collect::<Vec<_>>()
        };
        let spec = [super::exact_match_spec("vim", "9.1.0").unwrap()];
        // An exact request with a build old enough takes that one.
        for exact_version in [false, true] {
            let cutoff = Some(super::ReleaseCutoff {
                before: cutoff,
                exact_version,
            });
            assert_eq!(
                builds(CondaBackend::released_before(&records, &spec, cutoff)),
                ["a_0", "h_0"]
            );
        }
        assert_eq!(
            builds(CondaBackend::released_before(&records, &spec, None)).len(),
            4
        );
    }

    const OLD: &str = "2024-01-01T00:00:00Z";
    const NEW: &str = "2024-06-10T00:00:00Z";

    /// A noarch record `name-version-build` released at `released`.
    fn released(package: &str, released: &str, depends: &[&str]) -> RepoDataRecord {
        use rattler_conda_types::utils::TimestampMs;
        let mut parts = package.rsplitn(3, '-');
        let (build, version, name) = (
            parts.next().unwrap(),
            parts.next().unwrap(),
            parts.next().unwrap(),
        );
        let url = format!("https://conda.anaconda.org/conda-forge/noarch/{package}.conda");
        let mut record = make_record(name, version, build, &url);
        record.package_record.subdir = "noarch".to_string();
        record.package_record.timestamp = Some(TimestampMs::from_timestamp_millis(
            released.parse().unwrap(),
        ));
        record.package_record.depends = depends.iter().map(|d| d.to_string()).collect();
        record
    }

    /// What an exact request for `vim` `version` solves to from `records`, under
    /// a cutoff between [`OLD`] and [`NEW`].
    fn solve_exact(records: Vec<RepoDataRecord>, version: &str) -> jdx_err::Result<Vec<String>> {
        let solved = CondaBackend::solve_records(
            records,
            vec![super::exact_match_spec("vim", version).unwrap()],
            super::CondaPlatform::NoArch,
            Some(super::ReleaseCutoff {
                before: "2024-06-01T00:00:00Z".parse().unwrap(),
                exact_version: true,
            }),
        )?;
        Ok(solved
            .iter()
            .map(|r| r.url.path().rsplit('/').next().unwrap().to_string())
            .map(|file| file.trim_end_matches(".conda").to_string())
            .sorted()
            .collect())
    }

    #[test]
    fn an_exact_version_with_no_old_build_takes_only_the_newer_packages_it_needs() {
        let records = vec![
            released(
                "vim-9.2-a_0",
                NEW,
                &["libfoo >=2", "readline >=8", "bridge"],
            ),
            released("libfoo-1.0-h_0", OLD, &[]),
            released("libfoo-2.0-h_0", NEW, &[]),
            released("readline-8.2-h_0", OLD, &[]),
            released("readline-8.3-h_0", NEW, &[]),
            // an old package can be what needs a newer one
            released("bridge-1.0-h_0", OLD, &["leaf"]),
            released("leaf-1.0-h_0", NEW, &[]),
        ];
        assert_eq!(
            solve_exact(records, "9.2").unwrap(),
            [
                "bridge-1.0-h_0",
                "leaf-1.0-h_0",
                "libfoo-2.0-h_0",
                "readline-8.2-h_0",
                "vim-9.2-a_0",
            ]
        );
    }

    #[test]
    fn a_build_the_solve_does_not_choose_lets_no_newer_dependency_in() {
        let mut unusable = released("vim-9.2-b_1", NEW, &["libfoo >=2", "absent"]);
        unusable.package_record.build_number = 1;
        let records = vec![
            released("vim-9.2-a_0", NEW, &["libfoo >=1"]),
            unusable,
            released("libfoo-1.0-h_0", OLD, &[]),
            released("libfoo-2.0-h_0", NEW, &[]),
        ];
        assert_eq!(
            solve_exact(records, "9.2").unwrap(),
            ["libfoo-1.0-h_0", "vim-9.2-a_0"]
        );
    }

    #[test]
    fn a_newer_package_is_kept_where_the_old_one_that_would_do_cannot_be_installed() {
        let mut preferred = released("helper-1.0-a_1", NEW, &["libfoo >=1"]);
        preferred.package_record.build_number = 1;
        let records = vec![
            released("vim-9.2-a_0", NEW, &["helper"]),
            preferred,
            released("helper-1.0-b_0", NEW, &["libfoo >=2"]),
            released("libfoo-1.0-h_0", OLD, &["absent"]),
            released("libfoo-2.0-h_0", NEW, &[]),
        ];
        assert_eq!(
            solve_exact(records, "9.2").unwrap(),
            ["helper-1.0-a_1", "libfoo-2.0-h_0", "vim-9.2-a_0"]
        );
    }

    #[test]
    fn a_constraint_no_old_package_meets_lets_a_newer_one_in() {
        let mut main = released("vim-9.2-a_0", NEW, &["libfoo"]);
        main.package_record.constrains = vec!["libfoo >=2".to_string()];
        let records = vec![
            main,
            released("libfoo-1.0-h_0", OLD, &[]),
            released("libfoo-2.0-h_0", NEW, &[]),
        ];
        assert_eq!(
            solve_exact(records, "9.2").unwrap(),
            ["libfoo-2.0-h_0", "vim-9.2-a_0"]
        );
    }

    #[test]
    fn dropping_a_newer_package_brings_in_no_other() {
        let records = vec![
            released("vim-9.2-a_0", NEW, &["helper"]),
            released("helper-2.0-h_0", NEW, &["x"]),
            // would do without x, at the price of two other newer packages
            released("helper-1.0-h_0", NEW, &["y", "z"]),
            released("x-1.0-h_0", NEW, &[]),
            released("y-1.0-h_0", NEW, &[]),
            released("z-1.0-h_0", NEW, &[]),
        ];
        assert_eq!(
            solve_exact(records, "9.2").unwrap(),
            ["helper-2.0-h_0", "vim-9.2-a_0", "x-1.0-h_0"]
        );
    }

    #[test]
    fn a_failed_exact_solve_names_what_blocked_it_with_newer_dependencies() {
        let records = vec![
            released("vim-9.2-a_0", NEW, &["bridge"]),
            released("bridge-1.0-h_0", NEW, &["leaf"]),
        ];
        let err = solve_exact(records, "9.2").unwrap_err();
        assert!(err.to_string().contains("leaf"), "{err}");
    }

    #[test]
    fn a_version_pattern_gets_no_newer_builds() {
        let records = vec![released("vim-9.2.1-a_0", NEW, &[])];
        let err = solve_exact(records, "9.2.*").unwrap_err();
        assert!(err.to_string().contains("minimum_release_age"), "{err}");
    }

    #[test]
    fn request_url_rewrite_preserves_request_data() {
        let original = Url::parse("https://upstream.invalid/channel/noarch/repodata.json").unwrap();
        let mut request = reqwest::Request::new(reqwest::Method::POST, original);
        request.headers_mut().insert(
            "x-conda-test",
            reqwest::header::HeaderValue::from_static("preserved"),
        );
        *request.body_mut() = Some("request-body".into());

        rewrite_request_url(&mut request, |url| {
            *url = Url::parse("https://mirror.invalid/conda/noarch/repodata.json").unwrap();
        })
        .unwrap();

        assert_eq!(
            request.url().as_str(),
            "https://mirror.invalid/conda/noarch/repodata.json"
        );
        assert_eq!(request.method(), reqwest::Method::POST);
        assert_eq!(request.headers()["x-conda-test"], "preserved");
        assert_eq!(
            request.body().and_then(reqwest::Body::as_bytes),
            Some(&b"request-body"[..])
        );
    }

    #[test]
    fn request_url_rewrite_can_be_a_noop() {
        let original = Url::parse("https://upstream.invalid/channel/noarch/repodata.json").unwrap();
        let mut request = reqwest::Request::new(reqwest::Method::GET, original.clone());

        rewrite_request_url(&mut request, |_| {}).unwrap();

        assert_eq!(request.url(), &original);
    }

    #[test]
    fn request_url_rewrite_rejects_credential_downgrade() {
        let original = Url::parse("https://upstream.invalid/channel/noarch/repodata.json").unwrap();
        let mut request = reqwest::Request::new(reqwest::Method::GET, original);
        request.headers_mut().insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("Bearer channel-token"),
        );

        let err = rewrite_request_url(&mut request, |url| {
            *url = Url::parse("http://upstream.invalid/conda/noarch/repodata.json").unwrap();
        })
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("refusing to send credentials over an HTTPS-to-HTTP URL replacement")
        );
    }

    #[test]
    fn request_url_rewrite_allows_unauthenticated_downgrade() {
        let original = Url::parse("https://upstream.invalid/channel/noarch/repodata.json").unwrap();
        let mut request = reqwest::Request::new(reqwest::Method::GET, original);

        rewrite_request_url(&mut request, |url| {
            *url = Url::parse("http://mirror.invalid/conda/noarch/repodata.json").unwrap();
        })
        .unwrap();

        assert_eq!(
            request.url().as_str(),
            "http://mirror.invalid/conda/noarch/repodata.json"
        );
    }

    #[test]
    fn request_url_rewrite_scopes_credentials_to_the_original_host() {
        let original =
            Url::parse("https://user:password@upstream.invalid/channel/noarch/repodata.json")
                .unwrap();
        let mut request = reqwest::Request::new(reqwest::Method::GET, original);
        request.headers_mut().insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("Bearer channel-token"),
        );
        request.headers_mut().insert(
            "x-conda-test",
            reqwest::header::HeaderValue::from_static("preserved"),
        );

        // As `apply_url_replacements` does, the rewrite leaves the URL's login behind.
        rewrite_request_url(&mut request, |url| {
            *url = Url::parse("http://mirror.invalid/channel/noarch/repodata.json").unwrap();
        })
        .unwrap();

        assert!(
            !request
                .headers()
                .contains_key(reqwest::header::AUTHORIZATION)
        );
        assert_eq!(request.headers()["x-conda-test"], "preserved");
        assert_eq!(request.url().scheme(), "http");
        assert_eq!(request.url().username(), "");
        assert_eq!(request.url().password(), None);
    }

    #[test]
    fn request_url_rewrite_keeps_credentials_on_the_same_host() {
        let original =
            Url::parse("https://user:password@upstream.invalid/channel/noarch/repodata.json")
                .unwrap();
        let mut request = reqwest::Request::new(reqwest::Method::GET, original);
        request.headers_mut().insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("Bearer channel-token"),
        );

        rewrite_request_url(&mut request, |url| {
            url.set_path("/mirror/noarch/repodata.json");
        })
        .unwrap();

        assert_eq!(
            request.headers()[reqwest::header::AUTHORIZATION],
            "Bearer channel-token"
        );
        assert_eq!(request.url().username(), "user");
        assert_eq!(request.url().password(), Some("password"));
    }

    #[test]
    fn conda_options_reads_channel() {
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "channel".to_string(),
            toml::Value::String("conda-forge".to_string()),
        );

        assert_eq!(CondaOptions::new(&opts).channel_name(), "conda-forge");
    }

    /// A channel login a template substituted is stored with its template syntax escaped; a
    /// locked download puts back the login as the user wrote it.
    #[test]
    fn locked_download_url_takes_the_literal_channel_login() {
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "channel".to_string(),
            toml::Value::String(r#"https://user:pw{{ "{" }}@conda.example/main"#.to_string()),
        );

        let url = CondaBackend::locked_download_url(
            &opts,
            "https://conda.example/main/linux-64/zlib-1.3-h0_0.conda",
        );
        let url = url::Url::parse(&url).unwrap();
        assert_eq!(url.username(), "user");
        assert_eq!(url.password(), Some("pw%7B"));
    }

    #[test]
    fn conda_lockfile_options_include_channel() {
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "channel".to_string(),
            toml::Value::String("bioconda".to_string()),
        );

        assert_eq!(
            CondaOptions::new(&opts).lockfile_options(),
            BTreeMap::from([("channel".to_string(), "bioconda".to_string())])
        );
    }

    #[test]
    fn temp_download_path_is_unique_per_call() {
        let tmpdir = tempfile::tempdir().unwrap();
        let dest = tmpdir.path().join("libgcc-15.2.0-he0feb66_18.conda");

        let first = CondaBackend::temp_download_path(&dest);
        let second = CondaBackend::temp_download_path(&dest);

        assert_ne!(first, second);
        assert_eq!(first.parent(), dest.parent());
        assert_eq!(second.parent(), dest.parent());
    }

    #[test]
    fn unix_launcher_quotes_prefix_and_target() {
        let launcher = CondaBackend::render_unix_launcher(
            Path::new("/tmp/prefix with ' quote"),
            Path::new("/tmp/prefix with ' quote/bin/tool"),
        );

        assert!(launcher.contains("export CONDA_PREFIX='/tmp/prefix with '\\'' quote'"));
        assert!(launcher.contains("exec '/tmp/prefix with '\\'' quote/bin/tool' \"$@\""));
    }

    #[test]
    fn windows_launcher_escapes_cmd_metacharacters() {
        let launcher = CondaBackend::render_windows_launcher(
            Path::new(r"C:\prefix&tools%name%"),
            Path::new(r"C:\prefix&tools%name%\Scripts\tool.cmd"),
        );

        assert!(launcher.contains(r#"set "CONDA_PREFIX=C:\prefix^&tools%%name%%""#));
        assert!(launcher.contains(r#"call "C:\prefix^&tools%%name%%\Scripts\tool.cmd" %*"#));
    }

    #[test]
    fn windows_native_executable_uses_cmd_launcher_path() {
        let launcher = CondaBackend::bin_launcher_path(
            Path::new("/prefix/.mise-bins"),
            std::ffi::OsStr::new("tool.exe"),
            true,
        );

        assert_eq!(launcher, Path::new("/prefix/.mise-bins/tool.cmd"));
        assert_eq!(
            CondaBackend::bin_launcher_path(
                Path::new("/prefix/.mise-bins"),
                std::ffi::OsStr::new("tool.cmd"),
                true,
            ),
            Path::new("/prefix/.mise-bins/tool.cmd")
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_launcher_activates_only_its_own_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path().join("prefix with ' quote");
        let bin_dir = prefix.join("bin");
        let activate_dir = prefix.join("etc/conda/activate.d");
        let target = bin_dir.join("tool");
        let dependency = bin_dir.join("dependency-command");
        let launcher = temp.path().join("launcher");
        file::create_dir_all(&bin_dir).unwrap();
        file::create_dir_all(&activate_dir).unwrap();
        file::write(
            &target,
            "#!/bin/sh\nprintf '%s\\n' \"$CONDA_PREFIX\" \"$CONDA_DEFAULT_ENV\" \"$CONDA_SHLVL\" \"$CONDA_TEST_ACTIVATED\" \"$(dependency-command)\" \"$1\"\nexit 23\n",
        )
        .unwrap();
        file::make_executable(&target).unwrap();
        file::write(&dependency, "#!/bin/sh\nprintf dependency-output\n").unwrap();
        file::make_executable(&dependency).unwrap();
        file::write(
            activate_dir.join("test.sh"),
            "export CONDA_TEST_ACTIVATED=activated\n",
        )
        .unwrap();
        CondaBackend::create_bin_launcher(&prefix, &target, &launcher).unwrap();

        let output = Command::new(&launcher)
            .arg("forwarded argument")
            .env("CONDA_PREFIX", "/wrong/prefix")
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(23));
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "{0}\n{0}\n1\nactivated\ndependency-output\nforwarded argument\n",
                prefix.display()
            )
        );
    }

    /// Installing onto a filesystem that refuses symlinks must not fail a package that
    /// would otherwise be symlinked — before this, every command was a written file.
    #[cfg(unix)]
    #[test]
    fn a_refused_symlink_falls_back_to_a_launcher() {
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path().join("prefix");
        let target = prefix.join("bin/tool");
        let dst = prefix.join(MISE_BINS_DIR).join("tool");
        file::create_dir_all(target.parent().unwrap()).unwrap();
        file::create_dir_all(dst.parent().unwrap()).unwrap();
        file::write(&target, "\x7fELF-ish binary").unwrap();

        CondaBackend::place_bin_entry(&prefix, &target, &dst, false, |_, _| {
            Err(jdx_err::err!("read-only or symlink-hostile filesystem"))
        })
        .unwrap();

        assert!(!dst.is_symlink());
        let launcher = std::fs::read_to_string(&dst).unwrap();
        assert!(launcher.contains("export CONDA_PREFIX"));
        assert!(launcher.contains("exec '"));
    }

    /// Places `bin/<name>` holding `contents` in `.mise-bins` for a package whose commands
    /// need launchers, and reports whether the entry became a launcher.
    #[cfg(unix)]
    fn gets_a_launcher(temp: &Path, name: &str, contents: &[u8]) -> bool {
        let prefix = temp.join("prefix");
        let src = prefix.join("bin").join(name);
        let dst = prefix.join(MISE_BINS_DIR).join(name);
        file::create_dir_all(src.parent().unwrap()).unwrap();
        file::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::write(&src, contents).unwrap();
        file::make_executable(&src).unwrap();

        CondaBackend::place_bin_entry(&prefix, &src, &dst, true, file::make_symlink_or_copy)
            .unwrap();

        if dst.is_symlink() {
            assert_eq!(std::fs::read_link(&dst).unwrap(), src);
            false
        } else {
            assert!(
                std::fs::read_to_string(&dst)
                    .unwrap()
                    .contains("export CONDA_PREFIX")
            );
            true
        }
    }

    /// https://github.com/jdx/mise/issues/16517: clang reads `<target>-clang++.cfg` from
    /// the directory of the driver path. A tool that takes that path from
    /// `compile_commands.json` reads it from `.mise-bins`, where a launcher in its place
    /// fed clang a shell script as options.
    #[cfg(unix)]
    #[test]
    fn a_data_file_beside_launchers_is_symlinked() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!gets_a_launcher(
            temp.path(),
            "arm64-apple-darwin-clang++.cfg",
            b"-isystem <CFGDIR>/../include\n"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn scripts_and_native_executables_get_launchers() {
        let cases: [(&str, &[u8]); 5] = [
            ("script", b"#!/bin/sh\nexit 0\n"),
            ("elf", b"\x7fELF\x02\x01\x01"),
            (
                "macho-arm64",
                &[0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01],
            ),
            (
                "macho-x86",
                &[0xce, 0xfa, 0xed, 0xfe, 0x07, 0x00, 0x00, 0x00],
            ),
            (
                "macho-universal",
                &[0xca, 0xfe, 0xba, 0xbe, 0x00, 0x00, 0x00, 0x02],
            ),
        ];
        for (name, contents) in cases {
            let temp = tempfile::tempdir().unwrap();
            assert!(gets_a_launcher(temp.path(), name, contents), "{name}");
        }
    }

    /// On a filesystem that refuses symlinks, a data file is copied, not wrapped in a
    /// launcher, so it still reads the same from `.mise-bins`.
    #[cfg(unix)]
    #[test]
    fn a_refused_symlink_copies_a_data_file() {
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path().join("prefix");
        let src = prefix.join("bin/clang++.cfg");
        let dst = prefix.join(MISE_BINS_DIR).join("clang++.cfg");
        file::create_dir_all(src.parent().unwrap()).unwrap();
        file::create_dir_all(dst.parent().unwrap()).unwrap();
        file::write(&src, "-isystem <CFGDIR>/../include\n").unwrap();

        CondaBackend::place_bin_entry(&prefix, &src, &dst, true, |_, _| {
            Err(jdx_err::err!("read-only or symlink-hostile filesystem"))
        })
        .unwrap();

        assert!(!dst.is_symlink());
        assert_eq!(
            std::fs::read_to_string(&dst).unwrap(),
            "-isystem <CFGDIR>/../include\n"
        );
    }

    /// A `bin` entry that is a symlink to a directory is not a command, and reading it to
    /// find out must not fail the install.
    #[cfg(unix)]
    #[test]
    fn a_directory_symlink_in_bin_is_linked() {
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path().join("prefix");
        let resources = prefix.join("share/resources");
        let src = prefix.join("bin/resources");
        let dst = prefix.join(MISE_BINS_DIR).join("resources");
        file::create_dir_all(&resources).unwrap();
        file::create_dir_all(src.parent().unwrap()).unwrap();
        file::create_dir_all(dst.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("../share/resources", &src).unwrap();

        let main_bin_names = BTreeSet::from([std::ffi::OsString::from("resources")]);
        assert!(!CondaBackend::package_needs_activation(&prefix, &main_bin_names).unwrap());
        CondaBackend::place_bin_entry(&prefix, &src, &dst, true, file::make_symlink_or_copy)
            .unwrap();

        assert_eq!(std::fs::read_link(&dst).unwrap(), src);
    }

    /// A tool that resolves its resources relative to `argv[0]` without following the
    /// symlink — `dirname(argv[0])/../share` is the common shape — keeps working through
    /// `.mise-bins` only while that directory is as deep in the prefix as `bin` is. Moving
    /// it deeper would send those lookups outside the package, and nothing about a compiled
    /// binary would reveal the breakage at install time.
    #[test]
    fn mise_bins_dir_sits_beside_bin() {
        assert_eq!(
            Path::new(MISE_BINS_DIR).components().count(),
            Path::new("bin").components().count()
        );
    }

    /// Builds a prefix with `bin/tool` plus whatever extra files the case needs, and
    /// reports whether its commands would be launchers or plain symlinks.
    #[cfg(unix)]
    fn needs_activation_for(
        temp: &Path,
        extra_bins: &[&str],
        tool_contents: &str,
        activate_scripts: &[&str],
    ) -> bool {
        let prefix = temp.join("prefix");
        let bin_dir = prefix.join("bin");
        file::create_dir_all(&bin_dir).unwrap();
        file::write(bin_dir.join("tool"), tool_contents).unwrap();
        for name in extra_bins {
            file::write(bin_dir.join(name), "").unwrap();
        }
        if !activate_scripts.is_empty() {
            let activate_dir = prefix.join("etc/conda/activate.d");
            file::create_dir_all(&activate_dir).unwrap();
            for name in activate_scripts {
                file::write(activate_dir.join(name), "").unwrap();
            }
        }
        let main_bin_names = BTreeSet::from([std::ffi::OsString::from("tool")]);
        CondaBackend::package_needs_activation(&prefix, &main_bin_names).unwrap()
    }

    /// A single-binary package (`conda:ripgrep`, `conda:onefetch`) has nothing to activate:
    /// no activate.d, no dependency executables, no script entry point.
    #[cfg(unix)]
    #[test]
    fn self_contained_package_skips_the_launcher() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!needs_activation_for(
            temp.path(),
            &[],
            "\x7fELF-ish binary",
            &[]
        ));
    }

    /// `conda:curl` ships 54 dependency executables in the prefix's bin. The command may
    /// shell out to one, and only the launcher's PATH makes them reachable.
    #[cfg(unix)]
    #[test]
    fn dependency_executables_require_the_launcher() {
        let temp = tempfile::tempdir().unwrap();
        assert!(needs_activation_for(
            temp.path(),
            &["openssl"],
            "\x7fELF-ish binary",
            &[]
        ));
    }

    /// The `conda:jdtls` case from https://github.com/jdx/mise/discussions/8576: the entry
    /// point is a shell script that expands `${CONDA_PREFIX}`.
    #[cfg(unix)]
    #[test]
    fn script_entry_point_requires_the_launcher() {
        let temp = tempfile::tempdir().unwrap();
        assert!(needs_activation_for(
            temp.path(),
            &[],
            "#!/bin/sh\nexec ${CONDA_PREFIX}/libexec/tool \"$@\"\n",
            &[]
        ));
    }

    /// An activate.d script can export anything, including PATH, so its presence alone
    /// means the command has to start through the launcher.
    #[cfg(unix)]
    #[test]
    fn activate_scripts_require_the_launcher() {
        let temp = tempfile::tempdir().unwrap();
        assert!(needs_activation_for(
            temp.path(),
            &[],
            "\x7fELF-ish binary",
            &["libxml2-split_activate.sh"]
        ));
    }

    fn index_json(name: &str, version: &str, build: &str, depends: &[&str]) -> IndexJson {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "version": version,
            "build": build,
            "build_number": 0,
            "depends": depends,
        }))
        .unwrap()
    }

    #[test]
    fn split_package_is_part_of_the_requested_tool() {
        let main = index_json(
            "postgresql",
            "19.0",
            "hd68c0a2_4",
            &[
                "libpq 19.0 hf93e2bc_4",
                "postgresql-client 19.0 h14bf09d_4",
                "postgresql-pinned >=19.0",
                "readline >=8.3,<9.0a0",
            ],
        );
        let split = |name, version, build| {
            CondaBackend::is_split_package(&main, &index_json(name, version, build, &[]))
        };
        assert!(split("postgresql-client", "19.0", "h14bf09d_4"));
        // not named after the tool
        assert!(!split("libpq", "19.0", "hf93e2bc_4"));
        assert!(!split("readline", "8.3", "h853b02a_0"));
        // not pinned to one build
        assert!(!split("postgresql-pinned", "19.0", "h14bf09d_4"));
        // not the build or version the tool depends on
        assert!(!split("postgresql-client", "19.0", "h14bf09d_3"));
        assert!(!split("postgresql-client", "18.6", "h14bf09d_4"));
        // not a dependency of the tool
        assert!(!split("postgresql-devel", "19.0", "h14bf09d_4"));
    }

    /// Only `.sh` scripts are sourced by the unix launcher, so a stray `.bat` beside them
    /// is not a reason to build one.
    #[cfg(unix)]
    #[test]
    fn non_shell_activate_scripts_do_not_require_the_launcher() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!needs_activation_for(
            temp.path(),
            &[],
            "\x7fELF-ish binary",
            &["windows_only.bat"]
        ));
    }

    /// Regression test for https://github.com/jdx/mise/discussions/9829:
    /// conda-forge can serve the same archive under multiple URLs, so URL-based
    /// dedup leaves duplicates that the solver rejects. Dedup must use the
    /// archive identifier (name-version-build + archive type).
    #[test]
    fn dedup_records_collapses_same_identifier_different_urls() {
        let records = [
            make_record(
                "adwaita-icon-theme",
                "40.1.1",
                "ha770c72_1",
                "https://conda.anaconda.org/conda-forge/noarch/adwaita-icon-theme-40.1.1-ha770c72_1.tar.bz2",
            ),
            make_record(
                "adwaita-icon-theme",
                "40.1.1",
                "ha770c72_1",
                "https://mirror.example.com/conda-forge/noarch/adwaita-icon-theme-40.1.1-ha770c72_1.tar.bz2",
            ),
        ];

        let deduped = CondaBackend::dedup_records_by_identifier(records.iter());
        assert_eq!(deduped.len(), 1);
        assert_eq!(
            deduped[0].identifier.to_string(),
            "adwaita-icon-theme-40.1.1-ha770c72_1.tar.bz2"
        );
    }

    /// .conda and .tar.bz2 variants of the same name-version-build are distinct
    /// archives (the solver prefers .conda); dedup must preserve both so the
    /// solver's archive-type preference logic still applies.
    #[test]
    fn dedup_records_preserves_conda_and_tarbz2_variants() {
        let records = [
            make_record(
                "foo",
                "1.0",
                "h0_0",
                "https://example.com/foo-1.0-h0_0.tar.bz2",
            ),
            make_record(
                "foo",
                "1.0",
                "h0_0",
                "https://example.com/foo-1.0-h0_0.conda",
            ),
        ];

        let deduped = CondaBackend::dedup_records_by_identifier(records.iter());
        assert_eq!(deduped.len(), 2);
    }

    /// Writes a `.tar.bz2` conda package with the given files and symlinks (path, target).
    /// A file whose name is not a plain relative path is only listed in paths.json.
    #[cfg(unix)]
    fn write_conda_package(
        dir: &Path,
        name: &str,
        files: &[&str],
        links: &[(&str, &str)],
    ) -> std::path::PathBuf {
        use rattler_conda_types::compression_level::CompressionLevel;

        let root = dir.join("package");
        file::remove_all(&root).unwrap();
        let mut members = vec![];
        let mut write = |path: &str, content: String| {
            let member = root.join(path);
            file::create_dir_all(member.parent().unwrap()).unwrap();
            file::write(&member, content).unwrap();
            members.push(member);
        };
        let entries: Vec<_> = links
            .iter()
            .map(|(path, _)| (*path, "softlink"))
            .chain(files.iter().map(|path| (*path, "hardlink")))
            .map(|(path, kind)| serde_json::json!({"_path": path, "path_type": kind}))
            .collect();
        write(
            "info/index.json",
            serde_json::json!({"name": name, "version": "1.0", "build": "0", "build_number": 0})
                .to_string(),
        );
        write(
            "info/paths.json",
            serde_json::json!({"paths": entries, "paths_version": 1}).to_string(),
        );
        for path in files
            .iter()
            .filter(|path| file::is_safe_relative_path(path))
        {
            write(path, format!("{path} of {name}"));
        }
        for (path, target) in links {
            let member = root.join(path);
            file::create_dir_all(member.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, &member).unwrap();
            members.push(member);
        }

        let archive = dir.join(format!("{name}-1.0-0.tar.bz2"));
        rattler_package_streaming::write::write_tar_bz2_package(
            std::fs::File::create(&archive).unwrap(),
            &root,
            &members,
            CompressionLevel::Lowest,
            None,
            None,
        )
        .unwrap();
        archive
    }

    /// Links the packages into a fresh prefix in the given order, as an install does.
    #[cfg(unix)]
    async fn link_packages(dir: &Path, archives: &[&Path]) -> jdx_err::Result<()> {
        link_packages_within(dir, archives, ExtractLimit::of(u64::MAX)).await
    }

    /// [`link_packages`] for an install with the given `extract_max_ratio` limit, into
    /// an environment that has a python.
    #[cfg(unix)]
    async fn link_packages_within(
        dir: &Path,
        archives: &[&Path],
        limit: ExtractLimit,
    ) -> jdx_err::Result<()> {
        use rattler::install::{InstallDriver, PythonInfo};
        use rattler_conda_types::prefix::Prefix;
        use rattler_conda_types::{Subdir, Version};
        use std::str::FromStr;

        let python = Version::from_str("3.12.0")?;
        let python = PythonInfo::from_version(&python, None, Subdir::current().unwrap())?;

        let prefix = dir.join("prefix");
        file::remove_all(&prefix)?;
        let prefix = Prefix::create(prefix)?;
        let driver = InstallDriver::default();
        let mut limit = InstallLimit::of(limit);
        for archive in archives {
            let python = Some(python.clone());
            CondaBackend::install_package(archive, &prefix, &driver, python, &mut limit).await?;
        }
        Ok(())
    }

    /// Writes a conda package of the format `file_name` ends in, holding one file of
    /// `len` zeroes.
    fn write_package_of_zeroes(dir: &Path, file_name: &str, len: u64) -> PathBuf {
        use rattler_conda_types::compression_level::CompressionLevel;
        use rattler_package_streaming::write::{write_conda_package, write_tar_bz2_package};

        let root = dir.join(format!("{file_name}.d"));
        let member = root.join("share/zeroes");
        std::fs::create_dir_all(member.parent().unwrap()).unwrap();
        std::fs::File::create(&member)
            .unwrap()
            .set_len(len)
            .unwrap();
        let archive = dir.join(file_name);
        let out = std::fs::File::create(&archive).unwrap();
        let level = CompressionLevel::Lowest;
        if file_name.ends_with(".conda") {
            let name = file_name.trim_end_matches(".conda");
            write_conda_package(out, &root, &[member], level, None, name, None, None).unwrap();
        } else {
            write_tar_bz2_package(out, &root, &[member], level, None, None).unwrap();
        }
        archive
    }

    /// rattler unpacks a package to whatever size it decodes to, so one that decodes
    /// to more than `extract_max_ratio` allows is refused before rattler is given it.
    #[tokio::test]
    async fn extract_package_refuses_a_package_over_the_extract_limit() {
        const MIB: u64 = 1024 * 1024;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        for file_name in ["zeroes-1.0-0.tar.bz2", "zeroes-1.0-0.conda"] {
            let archive = write_package_of_zeroes(dir, file_name, 4 * MIB);
            assert!(archive.metadata().unwrap().len() < MIB / 4, "{file_name}");

            let dest = dir.join(format!("{file_name}.over"));
            let mut limit = ExtractLimit::of(MIB);
            let err = CondaBackend::extract_package(&archive, &dest, &mut limit)
                .await
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(
                err.contains(
                    "unpacked size exceeds 1048576 bytes, the limit set by the extract_max_ratio setting"
                ),
                "{file_name}: {err}"
            );
            assert!(!dest.exists(), "{file_name}");

            // Within the limit, rattler extracts it as before.
            let dest = dir.join(format!("{file_name}.within"));
            let mut limit = ExtractLimit::of(8 * MIB);
            CondaBackend::extract_package(&archive, &dest, &mut limit)
                .await
                .unwrap();
            let unpacked = dest.join("share/zeroes").metadata().unwrap().len();
            assert_eq!(unpacked, 4 * MIB, "{file_name}");
        }
    }

    /// The solve chooses how many packages are installed, so the limit is that of
    /// the install: packages that each fit can be over it together.
    #[tokio::test]
    async fn extract_package_counts_the_packages_of_an_install_together() {
        const MIB: u64 = 1024 * 1024;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let first = write_package_of_zeroes(dir, "first-1.0-0.conda", MIB);
        let second = write_package_of_zeroes(dir, "second-1.0-0.tar.bz2", MIB);

        let mut limit = ExtractLimit::of(MIB + MIB / 2);
        CondaBackend::extract_package(&first, &dir.join("first"), &mut limit)
            .await
            .unwrap();
        let err = CondaBackend::extract_package(&second, &dir.join("second"), &mut limit)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("unpacked size exceeds 1572864 bytes"),
            "{err:#}"
        );
        assert!(!dir.join("second").exists());

        // The limit `install_fresh` and `install_locked` make allows both.
        let mut limit = ExtractLimit::for_inputs([&first, &second]).unwrap();
        for (archive, dest) in [(&first, "first-default"), (&second, "second-default")] {
            CondaBackend::extract_package(archive, &dir.join(dest), &mut limit)
                .await
                .unwrap();
        }
    }

    /// A conda package whose `pkg` tar stream is `entries` and whose paths.json is
    /// `paths`. An entry is a path with either `len` bytes or the path it is a hard
    /// link to. With `entry_points` it is a noarch python package that has them.
    #[cfg(unix)]
    fn write_conda_package_of(
        dir: &Path,
        name: &str,
        entries: &[(&str, Result<u64, &str>)],
        paths: serde_json::Value,
        entry_points: &[String],
    ) -> PathBuf {
        use std::io::{Read, Write};

        let mut index =
            serde_json::json!({"name": name, "version": "1.0", "build": "0", "build_number": 0});
        let paths = serde_json::json!({"paths": paths, "paths_version": 1});
        let mut info = vec![("info/paths.json", paths)];
        if !entry_points.is_empty() {
            index["noarch"] = "python".into();
            let noarch = serde_json::json!({"type": "python", "entry_points": entry_points});
            let link = serde_json::json!({"noarch": noarch, "package_metadata_version": 1});
            info.push(("info/link.json", link));
        }
        info.push(("info/index.json", index));
        let mut tar = jdx_tar::Builder::new(zstd::Encoder::new(Vec::new(), 0).unwrap());
        for (path, json) in info {
            let json = json.to_string();
            let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::File);
            header.set_mode(0o644);
            header.set_size(json.len() as u64);
            tar.append_data(&mut header, path, json.as_bytes()).unwrap();
        }
        for (path, content) in entries {
            match content {
                Ok(len) => {
                    let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::File);
                    header.set_mode(0o644);
                    header.set_size(*len);
                    tar.append_data(&mut header, path, std::io::repeat(b'a').take(*len))
                        .unwrap();
                }
                Err(target) => {
                    let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::Hardlink);
                    header.set_mode(0o644);
                    header.set_size(0);
                    tar.append_link(&mut header, path, target).unwrap();
                }
            }
        }
        let tar = tar.into_inner().unwrap().finish().unwrap();

        let archive = dir.join(format!("{name}-1.0-0.conda"));
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file(format!("pkg-{name}-1.0-0.tar.zst"), options)
            .unwrap();
        zip.write_all(&tar).unwrap();
        zip.finish().unwrap();
        archive
    }

    /// Linking can write more than a package's tar stream holds, so what it can write
    /// counts against the limit before any of the package is linked.
    #[cfg(unix)]
    #[tokio::test]
    async fn install_package_counts_what_linking_writes() {
        const MIB: u64 = 1024 * 1024;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let prefix = dir.join("prefix");
        let hardlink = |path: &str| serde_json::json!({"_path": path, "path_type": "hardlink"});
        let over = |limit: u64| {
            format!(
                "unpacked size exceeds {limit} bytes, the limit set by the extract_max_ratio setting"
            )
        };
        // A package with one file of `len` bytes that has five names in `share/<name>`.
        let five_names = |name: &str, len: u64| {
            let names = ["a", "b", "c", "d", "e"].map(|file| format!("share/{name}/{file}"));
            let entries: Vec<_> = names
                .iter()
                .map(|path| (path.as_str(), Ok(len)))
                .take(1)
                .chain(
                    names[1..]
                        .iter()
                        .map(|path| (path.as_str(), Err(names[0].as_str()))),
                )
                .collect();
            let paths: Vec<_> = names.iter().map(|path| hardlink(path)).collect();
            write_conda_package_of(dir, name, &entries, paths.into(), &[])
        };

        // Each name of a hard-linked file is written in full when it is copied.
        let links = five_names("links", MIB / 4);
        let result = link_packages_within(dir, &[links.as_path()], ExtractLimit::of(MIB)).await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains(&over(MIB)), "{err}");
        assert!(!prefix.join("share").exists());
        link_packages_within(dir, &[links.as_path()], ExtractLimit::of(2 * MIB))
            .await
            .unwrap();
        let linked = prefix.join("share/links/e").metadata().unwrap();
        assert_eq!(linked.len(), MIB / 4);

        // A placeholder is replaced by the path of the environment wherever it occurs,
        // which is far longer than this one.
        let text = serde_json::json!({
            "_path": "share/text",
            "path_type": "hardlink",
            "file_mode": "text",
            "prefix_placeholder": "a",
        });
        let entries = [("share/text", Ok(MIB / 4))];
        let grows = write_conda_package_of(dir, "grows", &entries, vec![text].into(), &[]);
        let result = link_packages_within(dir, &[grows.as_path()], ExtractLimit::of(MIB)).await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains(&over(MIB)), "{err}");
        assert!(!prefix.join("share").exists());

        // The same file without a placeholder is linked as it is.
        let paths = vec![hardlink("share/text")];
        let plain = write_conda_package_of(dir, "plain", &entries, paths.into(), &[]);
        link_packages_within(dir, &[plain.as_path()], ExtractLimit::of(MIB))
            .await
            .unwrap();
        assert_eq!(prefix.join("share/text").metadata().unwrap().len(), MIB / 4);

        // What the packages of an install link counts together. These two decode to a
        // quarter of the limit between them, and each links five eighths of it.
        let first = five_names("first", MIB / 8);
        let second = five_names("second", MIB / 8);
        for package in [&first, &second] {
            link_packages_within(dir, &[package.as_path()], ExtractLimit::of(MIB))
                .await
                .unwrap();
        }
        let both = [first.as_path(), second.as_path()];
        let result = link_packages_within(dir, &both, ExtractLimit::of(MIB)).await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains(&over(MIB)), "{err}");
        assert!(prefix.join("share/first").exists());
        assert!(!prefix.join("share/second").exists());
    }

    /// A rewritten python shebang can take more lines than replacing the placeholder does,
    /// and a shebang line that is not UTF-8 is longer once rattler has decoded it.
    #[test]
    fn a_placeholder_file_is_charged_for_its_rewritten_shebang() {
        let temp = tempfile::tempdir().unwrap();
        let prefix_len = "/opt/new env".len() as u64;
        let charged = |content: &[u8]| {
            let path = temp.path().join("script");
            std::fs::write(&path, content).unwrap();
            let shebang_len = CondaBackend::shebang_line_len(&path).unwrap();
            let len = content.len() as u64;
            CondaBackend::linked_size(len, Some("/opt/old"), prefix_len, shebang_len)
        };

        // what rattler writes for this when the path of the environment has a space
        let linked = "#!/bin/sh\n'''exec' \"/opt/new env/bin/python\" \"$0\" \"$@\" #'''\n";
        assert!(charged(b"#!/opt/old/bin/python\n") >= linked.len() as u64);

        let mut invalid = b"#!".to_vec();
        invalid.extend([0xff; 100]);
        invalid.push(b'\n');
        let decoded = String::from_utf8_lossy(&invalid).len() as u64;
        assert!(charged(&invalid) >= decoded);

        // no shebang: only the placeholder grows the file
        assert_eq!(charged(b"prefix=/opt/old\n"), 2 * 16);
        assert_eq!(CondaBackend::linked_size(100, None, prefix_len, 0), 100);
    }

    /// A file too large to link is refused from its size, before it is read for a shebang.
    #[test]
    fn a_placeholder_file_over_the_limit_is_not_read() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing");
        let mut limit = ExtractLimit::of(1024);
        let err =
            CondaBackend::count_linked_file(&missing, 2048, Some("a"), 10, &mut limit).unwrap_err();
        assert!(err.to_string().contains("unpacked size exceeds"), "{err}");
    }

    /// rattler writes a script for each entry point of a noarch python package, which
    /// is many times the size of the line in `info/link.json` that asks for it.
    #[cfg(unix)]
    #[tokio::test]
    async fn install_package_counts_the_entry_points_it_generates() {
        const KIB: u64 = 1024;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let prefix = dir.join("prefix");
        let entry_points: Vec<_> = (0..400).map(|i| format!("cmd{i} = pkg:main")).collect();
        let package =
            write_conda_package_of(dir, "scripts", &[], serde_json::json!([]), &entry_points);

        // The package, with no file to link, unpacks to less than the limit.
        let mut limit = ExtractLimit::of(32 * KIB);
        CondaBackend::extract_package(&package, &dir.join("unpacked"), &mut limit)
            .await
            .unwrap();

        let result =
            link_packages_within(dir, &[package.as_path()], ExtractLimit::of(32 * KIB)).await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains(
                "unpacked size exceeds 32768 bytes, the limit set by the extract_max_ratio setting"
            ),
            "{err}"
        );
        assert!(!prefix.join("bin").exists());

        link_packages_within(dir, &[package.as_path()], ExtractLimit::of(1024 * KIB))
            .await
            .unwrap();
        let scripts: u64 = (0..400)
            .map(|i| prefix.join(format!("bin/cmd{i}")).metadata().unwrap().len())
            .sum();
        assert!(scripts > 32 * KIB, "{scripts}");
    }

    /// Tools from different channels share the lockfile's `conda-packages` section, so a
    /// file name that two channels have must not be one key: the entry written last
    /// would be what both tools install.
    #[test]
    fn record_basename_tells_channels_apart() {
        let key = |dir: &str| {
            let url = format!("{dir}/zlib-1.3.1-hb9d3cd8_2.conda");
            CondaBackend::record_basename(&make_record("zlib", "1.3.1", "hb9d3cd8_2", &url))
        };
        let team = key("https://conda.example.com/team/linux-64");
        assert_eq!(team, key("https://conda.example.com/team/linux-64"));
        assert_ne!(team, key("https://conda.example.com/other/linux-64"));
        assert_ne!(team, key("https://conda.example.com/team/noarch"));
        assert_ne!(team, key("https://conda.anaconda.org/conda-forge/linux-64"));
        let (basename, tag) = team.split_once('@').unwrap();
        assert_eq!(basename, "zlib-1.3.1-hb9d3cd8_2");
        assert_eq!(tag.len(), 32);
    }

    /// A fresh install keys a package by the URL it downloaded it from, which holds the
    /// channel's login, and mise.lock records that URL without it: the key a locked
    /// install checks against the recorded URL must be the same.
    #[test]
    fn record_basename_leaves_the_login_out() {
        let key = |dir: &str| {
            let url = format!("{dir}/zlib-1.3.1-h_2.conda");
            CondaBackend::record_basename(&make_record("zlib", "1.3.1", "h_2", &url))
        };
        let plain = "https://conda.example.com/team/linux-64";
        let login = "https://user:token@conda.example.com/team/linux-64";
        assert_eq!(key(login), key(plain));
        let recorded = super::CondaPackageInfo {
            url: format!("{plain}/zlib-1.3.1-h_2.conda"),
            checksum: None,
            computed: false,
        };
        let main = format!("{login}/tool-1.0-h_0.conda");
        CondaBackend::check_locked_dependency(&key(login), &recorded, &main).unwrap();
    }

    /// A locked install reads the python version out of the `conda_deps` key.
    #[test]
    fn python_info_is_read_from_a_key_that_names_its_channel() {
        let url = "https://conda.example.com/team/linux-64/python-3.12.3-hab00c5b_0_cpython.conda";
        let record = make_record("python", "3.12.3", "hab00c5b_0_cpython", url);
        let key = CondaBackend::record_basename(&record);
        assert!(key.contains('@'));
        let platform = rattler_conda_types::Subdir::Linux64;
        let info = CondaBackend::python_info_from_basenames(&[key], platform).unwrap();
        assert_eq!(info.short_version, (3, 12));
    }

    /// A dependency an install records is pinned by the checksum its channel declares,
    /// or else by the sha256 of the copy the install downloaded.
    #[test]
    fn an_installed_dependency_without_a_checksum_is_pinned_by_its_copy() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("zstd-1.5.6-h_0.conda");
        crate::file::write(&archive, "package").unwrap();
        assert_eq!(
            CondaBackend::pinned_checksum(None, &archive).unwrap(),
            format!("sha256:{}", crate::hash::hash_sha256_to_str("package"))
        );
        let md5 = "md5:00000000000000000000000000000000".to_string();
        assert_eq!(
            CondaBackend::pinned_checksum(Some(md5.clone()), &archive).unwrap(),
            md5
        );
    }

    /// A package whose channel publishes no checksum is pinned by the sha256 of a fresh
    /// download, not by what the archive store holds.
    #[tokio::test]
    async fn download_checksum_hashes_a_fresh_download() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/conda-forge/noarch/zlib-1.3.1-h_2.conda")
            .with_body("package")
            .create_async()
            .await;
        let url = format!("{}/conda-forge/noarch/zlib-1.3.1-h_2.conda", server.url());
        let checksum = CondaBackend::download_checksum(&url).await.unwrap();
        mock.assert_async().await;
        assert_eq!(
            checksum,
            format!("sha256:{}", crate::hash::hash_sha256_to_str("package"))
        );
    }

    /// A locked dependency comes from the tool's own channel, whatever its key, and a
    /// key that names a channel names the one its url points into.
    #[test]
    fn locked_dependencies_come_from_the_tool_channel() {
        let main = "https://conda.anaconda.org/conda-forge/linux-64/tool-1.0-h_0.conda";
        let package = |url: &str| super::CondaPackageInfo {
            url: url.to_string(),
            checksum: None,
            computed: false,
        };
        let check = |key: &str, url: &str| {
            CondaBackend::check_locked_dependency(key, &package(url), main)
                .map_err(|e| e.to_string())
        };
        let forge = "https://conda.anaconda.org/conda-forge/linux-64/zlib-1.3.1-h_2.conda";
        let forge_noarch = "https://conda.anaconda.org/conda-forge/noarch/tzdata-2024a-h_0.conda";
        let evil = "https://conda.example.com/evil/linux-64/zlib-1.3.1-h_2.conda";
        let key =
            |url: &str| CondaBackend::record_basename(&make_record("zlib", "1.3.1", "h_2", url));

        check(&key(forge), forge).unwrap();
        check(&key(forge_noarch), forge_noarch).unwrap();
        check("zlib-1.3.1-h_2", forge).unwrap();
        let err = check("zlib-1.3.1-h_2", evil).unwrap_err();
        assert!(err.contains("not in the channel"), "{err}");
        let err = check(&key(evil), evil).unwrap_err();
        assert!(err.contains("not in the channel"), "{err}");
        let err = check(&key(forge_noarch), forge).unwrap_err();
        assert!(err.contains("names another channel"), "{err}");

        // the messages leave out credentials in either url, a token in the path too
        let path_token =
            "https://conda.example.com/t/secret-token/team/noarch/zlib-1.3.1-h_2.conda";
        for (dep, tool) in [(path_token, main), (forge, path_token)] {
            let err = CondaBackend::check_locked_dependency(&key(forge), &package(dep), tool)
                .unwrap_err()
                .to_string();
            assert!(!err.contains("secret-token"), "{err}");
        }
        let private = "https://user:token@conda.example.com/team/linux-64/tool-1.0-h_0.conda";
        let private_dep = "https://user:token@conda.example.com/team/noarch/zlib-1.3.1-h_2.conda";
        let err =
            CondaBackend::check_locked_dependency("zlib-1.3.1-h_2", &package(private_dep), main)
                .unwrap_err()
                .to_string();
        assert!(
            err.contains("not in the channel") && !err.contains("token"),
            "{err}"
        );
        let err = CondaBackend::check_locked_dependency("zlib-1.3.1-h_2", &package(forge), private)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not in the channel") && !err.contains("token"),
            "{err}"
        );
        let err =
            CondaBackend::check_locked_dependency(&key(forge), &package(private_dep), private)
                .unwrap_err()
                .to_string();
        assert!(
            err.contains("names another channel") && !err.contains("token"),
            "{err}"
        );
    }

    #[test]
    fn format_checksum_falls_back_to_md5() {
        let url = "https://conda.anaconda.org/conda-forge/linux-64/zlib-1.3.1-h_2.conda";
        let mut record = make_record("zlib", "1.3.1", "h_2", url);
        assert_eq!(CondaBackend::format_checksum(&record), None);

        record.package_record.md5 = Some(Default::default());
        assert_eq!(
            CondaBackend::format_checksum(&record).as_deref(),
            Some("md5:00000000000000000000000000000000")
        );

        record.package_record.sha256 = Some(Default::default());
        let checksum = CondaBackend::format_checksum(&record).unwrap();
        assert_eq!(checksum, format!("sha256:{}", "0".repeat(64)));
    }

    #[test]
    fn verify_checksum_compares_every_algorithm_and_rejects_unknown_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pkg.conda");
        std::fs::write(&path, b"abc").unwrap();
        let sha256 = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let md5 = "md5:900150983cd24fb0d6963f7d28e17f72";
        let verify = |checksum: &str| CondaBackend::verify_checksum(&path, Some(checksum));
        assert!(verify(sha256).unwrap());
        assert!(verify(md5).unwrap());
        assert!(CondaBackend::verify_checksum(&path, None).unwrap());

        std::fs::write(&path, b"replaced").unwrap();
        assert!(!verify(sha256).unwrap());
        assert!(!verify(md5).unwrap());
        assert!(verify("crc32:352441c2").is_err());
        assert!(verify("900150983cd24fb0d6963f7d28e17f72").is_err());
    }

    #[test]
    fn locked_mode_refuses_a_main_checksum_that_is_not_a_full_digest() {
        let problem = |checksum: Option<&str>| {
            CondaBackend::locked_main_checksum_problem("conda:tool", "linux-x64", checksum)
                .map(|e| e.to_string())
        };
        let sha256 = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(problem(None), None);
        assert_eq!(problem(Some(sha256)), None);
        assert_eq!(problem(Some("md5:900150983cd24fb0d6963f7d28e17f72")), None);
        for malformed in ["md5:", "sha256:", "sha256:00", "md5:zz", "crc32:00"] {
            let err = problem(Some(malformed)).unwrap();
            assert!(
                err.contains("Invalid lockfile checksum") && err.contains("conda:tool"),
                "{malformed}: {err}"
            );
        }
    }

    #[test]
    fn locked_mode_refuses_dependencies_it_cannot_verify() {
        let platform = "linux-x64";
        let main = "https://conda.anaconda.org/conda-forge/linux-64/tool-1.0-h_0.conda";
        let dep_url = "https://conda.anaconda.org/conda-forge/linux-64/zlib-1.3.1-h_2.conda";
        let key = CondaBackend::record_basename(&make_record("zlib", "1.3.1", "h_2", dep_url));
        let lockfile_with = |checksum: Option<&str>| {
            let mut lockfile = super::Lockfile::default();
            lockfile.set_conda_package(
                platform,
                &key,
                super::CondaPackageInfo {
                    url: dep_url.to_string(),
                    checksum: checksum.map(str::to_string),
                    computed: false,
                },
            );
            lockfile
        };
        let problem = |lockfile: &super::Lockfile, deps: &[String], require: bool| {
            CondaBackend::locked_dependencies_problem(
                lockfile,
                "conda:tool",
                platform,
                main,
                deps,
                require,
            )
            .map(|e| e.to_string())
        };
        let deps = vec![key.clone()];
        let sha256 = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

        assert_eq!(problem(&lockfile_with(Some(sha256)), &deps, true), None);
        assert_eq!(problem(&lockfile_with(None), &deps, false), None);
        let err = problem(&lockfile_with(None), &deps, true).unwrap();
        assert!(err.contains("No lockfile checksum found"), "{err}");
        for malformed in [
            "crc32:00",
            "sha256:",
            "sha256:00",
            "md5:zz",
            sha256.trim_end_matches('d'),
        ] {
            let err = problem(&lockfile_with(Some(malformed)), &deps, false).unwrap();
            assert!(
                err.contains("Invalid lockfile checksum"),
                "{malformed}: {err}"
            );
        }
        let err = problem(&super::Lockfile::default(), &deps, false).unwrap();
        assert!(
            err.contains("is not in the [conda-packages] section"),
            "{err}"
        );
    }

    /// rattler writes what a package names by name, through the links that are in the
    /// prefix by then, so no link may lead out of the prefix when a file is written.
    #[cfg(unix)]
    #[tokio::test]
    async fn install_package_keeps_packages_inside_the_prefix() {
        const README: &[&str] = &["share/README"];
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let prefix = dir.join("prefix");
        let error = |result: jdx_err::Result<()>| format!("{:#}", result.unwrap_err());

        // links that stay inside are linked, and so is a file that two packages have
        let links = [("lib/libfoo.so", "libfoo.so.1"), ("doc", "share")];
        let inside = write_conda_package(dir, "inside", README, &links);
        let other = write_conda_package(dir, "other", &["share/README", "bin/tool"], &[]);
        let (inside, other) = (inside.as_path(), other.as_path());
        link_packages(dir, &[inside, other]).await.unwrap();
        assert_eq!(
            file::read_to_string(prefix.join("doc/README")).unwrap(),
            "share/README of inside"
        );
        assert!(prefix.join("lib/libfoo.so").is_symlink());
        assert!(prefix.join("bin/tool").exists());
        assert!(prefix.join("__clobbers__/other/share/README").exists());

        for target in ["../..", "/"] {
            let outside = write_conda_package(dir, "outside", README, &[("lib/out", target)]);
            let err = error(link_packages(dir, &[outside.as_path()]).await);
            assert!(err.contains("points outside of"), "{err}");
            assert!(prefix.join("lib").symlink_metadata().is_err());
        }

        // Each of these stays inside on its own: `d/y` is not in the first package, and
        // in the second it is the prefix itself. The package that completes the way out
        // is refused before any of its files are written.
        let first = write_conda_package(dir, "first", &["bin/first"], &[("d/x", "y/../..")]);
        let second = write_conda_package(dir, "second", &["bin/second"], &[("d/y", "..")]);
        let (first, second) = (first.as_path(), second.as_path());
        link_packages(dir, &[first]).await.unwrap();
        link_packages(dir, &[second]).await.unwrap();
        for (order, unwritten) in [([first, second], "second"), ([second, first], "first")] {
            let err = error(link_packages(dir, &order).await);
            assert!(err.contains("points outside of"), "{err}");
            assert!(!prefix.join("bin").join(unwritten).exists());
        }

        // A file below a link of an earlier package is linked to
        // `__clobbers__/<name>/<path>` instead of through the link, so no package may
        // bring that directory, lead out of it with its name, or share the name.
        // A case-insensitive file system opens the directory under any case.
        for dir_name in ["__clobbers__", "__CLOBBERS__"] {
            let link = format!("{dir_name}/other/share");
            let links = [(link.as_str(), "../../lib")];
            let clobber = write_conda_package(dir, "clobber", README, &links);
            let err = error(link_packages(dir, &[clobber.as_path()]).await);
            assert!(err.contains("unsafe path"), "{dir_name}: {err}");
            assert!(prefix.join(dir_name).symlink_metadata().is_err());
        }

        // named `..`, the second package would have `d/s/link` and `t/victim` linked
        // through the links `d/s` and `t` of the first, onto the file next to the prefix
        file::write(dir.join("victim"), "untouched").unwrap();
        let links = [("d/s", ".."), ("t", "link")];
        let earlier = write_conda_package(dir, "earlier", README, &links);
        let parent = write_conda_package(dir, "..", &["t/victim"], &[("d/s/link", "..")]);
        let err = error(link_packages(dir, &[earlier.as_path(), parent.as_path()]).await);
        assert!(err.contains("\"..\""), "{err}");
        assert_eq!(
            file::read_to_string(dir.join("victim")).unwrap(),
            "untouched"
        );
        let err = error(link_packages(dir, &[inside, inside, inside]).await);
        assert!(err.contains("\"inside\""), "{err}");

        // the names in paths.json are joined onto the prefix as they are
        for path in ["doc/../../out", "../out", "/out", "./share/README"] {
            let named = write_conda_package(dir, "named", &[path], &[("doc", "share")]);
            let err = error(link_packages(dir, &[named.as_path()]).await);
            assert!(err.contains("unsafe path"), "{err}");
            assert!(prefix.join("doc").symlink_metadata().is_err());
        }
    }

    /// A cached archive is reused only when a sha256 pins it, through a copy
    /// that is checked itself.
    #[test]
    fn cached_archive_is_reused_only_when_a_sha256_pins_it() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("pkg-1.0-0.conda");
        std::fs::write(&dest, b"archive").unwrap();
        let sha = sha256_of(&dest);
        let other = format!("sha256:{}", "0".repeat(64));
        let private = dir.path().join("private").join("1").join("pkg-1.0-0.conda");
        let take = |checksum: Option<&str>| {
            CondaBackend::take_verified_copy(&dest, &private, checksum, true)
        };
        assert!(!take(None));
        assert!(!take(Some("md5:abc")));
        assert!(!take(Some(&other)));
        assert!(!private.exists());
        assert!(take(Some(&sha)));
        assert_eq!(std::fs::read(&private).unwrap(), b"archive");
    }

    /// Another install replacing a cached archive after this one checked it
    /// does not change the bytes this one extracts.
    #[test]
    fn a_replaced_cache_entry_leaves_the_checked_copy_alone() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("0123456789abcdef").join("pkg-1.0-0.conda");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"archive").unwrap();
        let sha = sha256_of(&dest);
        let private = dir.path().join("mine").join("pkg-1.0-0.conda");
        assert!(CondaBackend::take_verified_copy(
            &dest,
            &private,
            Some(&sha),
            true
        ));

        let theirs = dir.path().join("theirs").join("pkg-1.0-0.conda");
        std::fs::create_dir_all(theirs.parent().unwrap()).unwrap();
        std::fs::write(&theirs, b"other bytes").unwrap();
        CondaBackend::cache_archive(&theirs, &dest);

        assert_eq!(std::fs::read(&dest).unwrap(), b"other bytes");
        assert_eq!(std::fs::read(&private).unwrap(), b"archive");
        assert_eq!(sha256_of(&private), sha);
    }

    /// A conda data dir the install cannot write still serves the archives
    /// cached in it: they are copied to a directory in the system temp dir.
    #[test]
    fn an_unwritable_data_dir_keeps_install_copies_in_the_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        let cached = dir.path().join("cache").join("pkg-1.0-0.conda");
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, b"archive").unwrap();
        let sha = sha256_of(&cached);
        // A file where the directory should be: no directory can be made in it.
        let unwritable = dir.path().join("conda-packages");
        std::fs::write(&unwritable, b"").unwrap();

        let private_dir = CondaBackend::private_archive_dir_in(&unwritable).unwrap();
        assert!(!private_dir.path().starts_with(&unwritable));
        let private = CondaBackend::private_archive_path(&cached, private_dir.path());
        assert!(CondaBackend::take_verified_copy(
            &cached,
            &private,
            Some(&sha),
            true
        ));
        assert_eq!(std::fs::read(&private).unwrap(), b"archive");
    }

    /// The directory an install left behind is removed by a later install
    /// once it is stale, and nothing else in the conda data dir is.
    #[test]
    fn stale_install_dirs_are_removed() {
        use std::time::{Duration, SystemTime};
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path();
        let left = data_dir.join(".install-left").join("7");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join("pkg-1.0-0.conda"), b"archive").unwrap();
        let cached = data_dir.join("0123456789abcdef").join("pkg-1.0-0.conda");
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, b"archive").unwrap();
        let flat = data_dir.join("pkg-1.0-0.conda");
        std::fs::write(&flat, b"archive").unwrap();

        let hour = Duration::from_secs(60 * 60);
        CondaBackend::remove_stale_private_dirs(data_dir, SystemTime::now() - hour);
        assert!(left.exists());
        CondaBackend::remove_stale_private_dirs(data_dir, SystemTime::now() + hour);
        assert!(!data_dir.join(".install-left").exists());
        assert!(cached.exists());
        assert!(flat.exists());

        let private_dir = CondaBackend::private_archive_dir_in(data_dir).unwrap();
        assert_eq!(private_dir.path().parent(), Some(data_dir));
    }

    /// Same-named archives from two channels are cached apart, so one does not
    /// evict the other. A login or a default port does not change where a
    /// package is cached.
    #[test]
    fn archives_are_cached_per_source_url() {
        let path = CondaBackend::archive_cache_path;
        let main = path("https://conda.example/main/linux-64/pkg-1.0-0.conda");
        let other = path("https://conda.example/other/linux-64/pkg-1.0-0.conda");
        assert_ne!(main, other);
        assert_eq!(main.file_name(), other.file_name());
        assert_eq!(
            main.file_name().and_then(|n| n.to_str()),
            Some("pkg-1.0-0.conda")
        );
        assert!(main.starts_with(CondaBackend::conda_data_dir()));
        assert_eq!(
            main,
            path("https://ci:token@conda.example/main/linux-64/pkg-1.0-0.conda")
        );
        assert_eq!(
            main,
            path("https://conda.example:443/main/linux-64/pkg-1.0-0.conda")
        );
        assert_eq!(
            path("https://conda.example/main/noarch/pkg-1.0-0.tar.bz2")
                .file_name()
                .and_then(|n| n.to_str()),
            Some("pkg-1.0-0.tar.bz2")
        );
    }

    #[tokio::test]
    async fn native_archive_limit_applies_to_download_and_cached_copies() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/oversize.conda")
            .with_body("large")
            .create_async()
            .await;
        let dir = tempfile::tempdir().unwrap();
        let flat = dir.path().join("oversize.conda");
        let dest = dir.path().join("cache/oversize.conda");
        std::fs::create_dir(dest.parent().unwrap()).unwrap();
        std::fs::write(&flat, "large").unwrap();
        std::fs::copy(&flat, &dest).unwrap();
        let url = format!("{}/oversize.conda", server.url());
        let checksum = sha256_of(&flat);
        let result = CondaBackend::download_to_with_limit(
            &url,
            &dest,
            Some(&checksum),
            &dir.path().join("private"),
            Some(4),
        )
        .await;
        assert!(result.is_err());
        mock.assert_async().await;
    }

    /// An archive an older mise cached by file name is used only when the
    /// lockfile's sha256 matches it. It is then cached at its per-URL path, and
    /// this install extracts its own copy. Without a match, or with no
    /// checksum, the archive is downloaded.
    #[tokio::test]
    async fn flat_cached_archive_is_adopted_only_when_its_sha256_matches() {
        // Each case downloads from its own channel, since one process shares
        // the download of a URL.
        let mut server = mockito::Server::new_async().await;
        let mut mocks = Vec::new();
        for (channel, requests) in [("matched", 0), ("mismatched", 1), ("unpinned", 1)] {
            mocks.push(
                server
                    .mock("GET", format!("/{channel}/pkg-1.0-0.conda").as_str())
                    .with_body("fresh")
                    .expect(requests)
                    .create_async()
                    .await,
            );
        }
        let server_url = server.url();
        let dir = tempfile::tempdir().unwrap();
        let private_dir = dir.path().join(".install-test");
        let flat = dir.path().join("pkg-1.0-0.conda");
        std::fs::write(&flat, b"archive").unwrap();
        let sha = sha256_of(&flat);
        let dest = |key: &str| dir.path().join(key).join("pkg-1.0-0.conda");
        let download = |channel: &str, dest: PathBuf, checksum: Option<String>| {
            let url = format!("{server_url}/{channel}/pkg-1.0-0.conda");
            let private_dir = private_dir.clone();
            async move {
                CondaBackend::download_to(&url, &dest, checksum.as_deref(), &private_dir).await
            }
        };

        // The pinned archive, with no request.
        let matched = dest("0000000000000001");
        let archive = download("matched", matched.clone(), Some(sha.clone()))
            .await
            .unwrap();
        assert!(archive.starts_with(&private_dir));
        assert_eq!(std::fs::read(&archive).unwrap(), b"archive");
        assert_eq!(std::fs::read(&matched).unwrap(), b"archive");
        let left: Vec<_> = std::fs::read_dir(matched.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("pkg-1.0-0.conda")]);

        // Another archive under the same name is downloaded, and this one does
        // not match the pin either.
        let mismatched = dest("0000000000000002");
        let other = format!("sha256:{}", "0".repeat(64));
        assert!(
            download("mismatched", mismatched.clone(), Some(other))
                .await
                .is_err()
        );
        assert!(!mismatched.exists());

        // No checksum: the old file is never used.
        let unpinned = download("unpinned", dest("0000000000000003"), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&unpinned).unwrap(), b"fresh");
        for mock in &mocks {
            mock.assert_async().await;
        }
    }

    fn sha256_of(path: &Path) -> String {
        format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(path, None).unwrap()
        )
    }
}
