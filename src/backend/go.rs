use crate::args::BackendArg;
use crate::backend::Backend;
use crate::backend::VersionInfo;
use crate::backend::backend_type::BackendType;
use crate::backend::options::BackendOptions;
use crate::backend::platform_target::PlatformTarget;
use crate::cmd::CmdLineRunner;
use crate::config::Settings;
use crate::config::{Config, SettingsExt};
use crate::hash::hash_to_str;
use crate::http::HTTP_FETCH;
use crate::install_context::InstallContext;
use crate::timeout;
use crate::toolset::{ToolRequest, ToolVersion, ToolVersionOptions};
use async_trait::async_trait;
use jdx_err::{Result, WrapErr, err};
use serde_json::Deserializer;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::{fmt::Debug, sync::Arc};
use tokio::sync::Semaphore;
use versions::Versioning;

#[derive(Debug)]
pub(crate) struct GoBackend {
    ba: Arc<BackendArg>,
    /// The module paths that could provide the tool's package, deepest first,
    /// or why the tool name is not a Go package path. Checked once here because
    /// the name comes from config that loads without trust, and every route
    /// puts it into a `go` command line or a module proxy URL.
    module_candidates: std::result::Result<Vec<String>, String>,
}

#[derive(Debug, Clone, Copy)]
struct GoOptions<'a> {
    values: BackendOptions<'a>,
}

impl<'a> GoOptions<'a> {
    fn new(raw: &'a ToolVersionOptions) -> Self {
        Self {
            values: BackendOptions::new(raw),
        }
    }

    fn tags(&self) -> Option<String> {
        self.values.comma_joined("tags")
    }

    fn lockfile_options(&self) -> BTreeMap<String, String> {
        let mut result = BTreeMap::new();
        if let Some(value) = self.tags() {
            result.insert("tags".to_string(), value);
        }
        result
    }
}

#[async_trait]
impl Backend for GoBackend {
    fn option_spec(&self) -> Option<crate::backend::OptionSpec> {
        Some(crate::backend::OptionSpec::new(&["tool_go_options"]))
    }

    fn get_type(&self) -> BackendType {
        BackendType::Go
    }

    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    fn get_dependencies(&self) -> jdx_err::Result<Vec<&str>> {
        Ok(vec!["go"])
    }

    fn supports_lockfile_url(&self) -> bool {
        false
    }

    fn mark_prereleases_from_version_pattern(&self) -> bool {
        true
    }

    async fn remote_version_cache_context(&self, config: &Arc<Config>) -> Result<Option<String>> {
        let (env, routing) = self.go_routing_settings(config).await?;
        Ok(go_routing_cache_context(&user_go_routing(env, routing)))
    }

    /// List Go module versions through the configured proxy or Go's module command.
    async fn _list_remote_versions(
        &self,
        config: &Arc<Config>,
    ) -> jdx_err::Result<Vec<VersionInfo>> {
        // Check if go is available
        self.warn_if_dependency_missing(
            config,
            "go",
            &["go"],
            "To use go packages with mise, you need to install Go first:\n\
              mise use go@latest\n\n\
            Or install Go via https://go.dev/dl/",
        )
        .await;

        timeout::run_with_timeout_async(
            async || {
                let tool_name = self.tool_name();
                let candidates = self.module_candidates()?;

                if let Some(versions) = self.fetch_proxy_versions(config, candidates).await? {
                    return Ok(versions);
                }

                // Fall back to `go list -m -versions` for GOPROXY=direct or when
                // private-module routing is configured. Package paths are not
                // necessarily module paths, so walk their prefixes
                // just as the proxy resolver does. `go list` runs with
                // GOTOOLCHAIN=local (see go_list_env) and gets the module path
                // after `--`, and the path is a checked package path (see
                // check_go_package_path), so it is safe against untrusted
                // config and does not need a safe-mode gate.
                let mut resolution_error = None;
                for mod_path in candidates {
                    match self.fetch_go_module_versions(config, mod_path).await {
                        // An empty list is an answer for this candidate, such as
                        // one past the version limit: a parent module's versions
                        // are not this tool's.
                        Ok(Some(versions)) => return Ok(versions),
                        Ok(None) => {}
                        Err(err) => {
                            debug!("failed to resolve Go module candidate {mod_path}: {err:#}");
                            resolution_error.get_or_insert(err);
                        }
                    }
                }
                if let Some(err) = resolution_error {
                    warn!("failed to resolve Go module path for {tool_name}: {err:#}");
                }

                Ok(vec![])
            },
            Settings::get().fetch_remote_versions_timeout(),
        )
        .await
    }

    /// Resolve `@latest` the way `go install mod@latest` does, with a single query.
    async fn latest_stable_version_info(
        &self,
        config: &Arc<Config>,
    ) -> jdx_err::Result<Option<VersionInfo>> {
        if Settings::get().offline() {
            trace!("Skipping latest stable Go module version due to offline mode");
            return Ok(None);
        }

        let candidates = self.module_candidates()?;
        let env = self.go_routing_env(config).await?;
        // Ask for @latest directly instead of listing every tag and fetching
        // metadata for each one; modules with thousands of tags make that
        // listing take minutes. When private-module routing is configured, go
        // resolves it so that its own GOPRIVATE/GONOPROXY patterns apply;
        // otherwise this follows the same GOPROXY chain the listing would.
        // Package paths are not necessarily module paths, so try the path
        // prefixes from deepest to shallowest.
        let proxies = if go_native_resolution_enabled(&env) {
            vec![]
        } else {
            parse_goproxy(env.get("GOPROXY").map(String::as_str))
        };
        timeout::run_with_timeout_async(
            async || {
                if !proxies.is_empty() {
                    match self.proxy_latest_stable(&proxies, candidates).await {
                        LatestOutcome::Found(info) => return Ok(Some(info)),
                        LatestOutcome::Unresolved => return Ok(None),
                        // Not on the proxy, which is where a private module
                        // lands: the listing falls through to `go list` here
                        // too, so do the same instead of listing every tag.
                        LatestOutcome::NotFound => {}
                    }
                }
                Ok(match self.go_latest_stable(config, candidates).await {
                    LatestOutcome::Found(info) => Some(info),
                    LatestOutcome::Unresolved | LatestOutcome::NotFound => None,
                })
            },
            Settings::get().fetch_remote_versions_timeout(),
        )
        .await
    }

    /// Date one version, for the versions `_list_remote_versions` left undated.
    ///
    /// Listing caps how many versions it dates because a date can cost a VCS
    /// round trip; this pays that cost for the one version a release-age cutoff
    /// is actually deciding on.
    async fn fetch_version_created_at(
        &self,
        config: &Arc<Config>,
        version: &str,
    ) -> jdx_err::Result<Option<String>> {
        if Settings::get().offline() {
            trace!("Skipping Go module release date for {version} due to offline mode");
            return Ok(None);
        }
        let env = self.go_routing_env(config).await?;
        let proxies = if go_native_resolution_enabled(&env) {
            vec![]
        } else {
            parse_goproxy(env.get("GOPROXY").map(String::as_str))
        };
        let native_route = go_has_native_route(&env);
        // Module versions carry the `v` prefix that listing strips off.
        let version = format!("v{}", version.trim_start_matches('v'));
        let candidates = self.module_candidates()?;
        let lookup_timeout = Settings::get().fetch_remote_versions_timeout();
        // One full pass per route, not one per candidate: a package path's first
        // candidates are not the module root, and spending the timeout on a
        // `go list` miss for one of those would strand the request before the
        // proxy is ever asked about the path that listing already resolved.
        // Listing and `@latest` are laid out the same way.
        timeout::run_with_timeout_async(
            async || {
                // A source that could not be reached is not a version without a
                // release date, and the caller cannot tell them apart from
                // `Ok(None)`: it would take the version as checked and let it
                // past the cutoff without a word. An `Err` leaves the date
                // unknown, and the caller says the cutoff went unchecked.
                //
                // `go list` is asked only about what the proxies cleanly do not
                // serve, and only when Go has a route past them that mise's
                // client does not take (see `go_has_native_route`).
                let proxy_date = proxy_release_date(&proxies, candidates, &version).await;
                release_date_past_proxies(
                    &self.tool_name(),
                    &version,
                    candidates,
                    proxy_date,
                    native_route,
                    // Half the lookup's budget, so a hung `go list` is reported
                    // as that path's failure while the proxy step has had its
                    // share, before the whole lookup times out.
                    lookup_timeout / 2,
                    |mod_path| self.fetch_go_module_version_metadata(config, mod_path, &version),
                )
                .await
            },
            lookup_timeout,
        )
        .await
    }

    async fn resolve_exact_version(
        &self,
        _config: &Arc<Config>,
        version: &str,
    ) -> jdx_err::Result<Option<String>> {
        // Go module versions are strict semver, so a full semver request is
        // exact. `go install mod@vX.Y.Z` validates the version against the
        // module proxy and fails when it does not exist.
        let version = version.strip_prefix('v').unwrap_or(version);
        Ok(versions::SemVer::new(version).map(|_| version.to_string()))
    }

    /// A name that is not a Go package path never installs, and saying so takes
    /// no request. An exact pin reaches `--dry-run` without a version lookup,
    /// which would otherwise be the first thing to refuse it.
    async fn verify_install_feasible(
        &self,
        _ctx: &InstallContext,
        _tv: &ToolVersion,
    ) -> jdx_err::Result<()> {
        self.module_candidates().map(|_| ())
    }

    async fn install_version_(
        &self,
        ctx: &InstallContext,
        tv: ToolVersion,
    ) -> jdx_err::Result<ToolVersion> {
        // Check if go is available
        self.warn_if_dependency_missing(
            &ctx.config,
            "go",
            &["go"],
            "To use go packages with mise, you need to install Go first:\n\
              mise use go@latest\n\n\
            Or install Go via https://go.dev/dl/",
        )
        .await;

        self.module_candidates()?;
        let install_version = tv.version.clone();

        let raw_opts = tv.request.options().literal();
        let opts = GoOptions::new(&raw_opts);

        // The program does not change if an explicitly requested version needs a retry.
        let go = self.spawn_program(&ctx.config, Some(&ctx.ts), "go").await;

        // One `go install` attempt. Returns the captured stderr alongside the
        // result so the caller can tell a network blip from a bad version.
        let install_once = async |v: &str| {
            // An explicit -mod keeps a project's GOFLAGS=-mod=vendor out of this
            // install (#7052). `mod` rather than `readonly` also installs a tool whose
            // published go.mod is missing a requirement, which readonly rejects.
            let mut cmd = CmdLineRunner::new(&go).arg("install").arg("-mod=mod");

            if let Some(tags) = opts.tags() {
                cmd = cmd.arg("-tags").arg(tags);
            }

            let stderr = Arc::new(std::sync::Mutex::new(String::new()));
            let captured = stderr.clone();
            let env = match self.dependency_env(&ctx.config).await {
                Ok(env) => env,
                Err(e) => return (Err(e), String::new()),
            };
            // Raw mode hands `go` mise's own stderr, which would leave nothing to
            // classify and send every network failure down the non-transient path.
            let result = cmd
                .never_raw()
                // The name is a checked package path, so it never starts with
                // a dash; `--` keeps it an operand regardless.
                .arg("--")
                .arg(format!("{}@{v}", self.tool_name()))
                .with_pr(ctx.pr.as_ref())
                .with_stderr_observer(move |line| {
                    if let Ok(mut buf) = captured.lock() {
                        buf.push_str(line);
                        buf.push('\n');
                    }
                })
                .envs(env)
                // `go` derives GOROOT from where its own executable lives, so it
                // does not need one. An inherited GOROOT does harm: mise exports
                // one for the Go it manages and `mise activate` carries it into
                // the shell, and on unix `spawn_program` hands back the bare name
                // `go`, so which Go actually runs is up to the child's PATH. The
                // moment that is a different Go, every compile fails with
                // `compile: version "..." does not match go tool version "..."`
                // (#8261, #8877). Dropped before `install_env` so a GOROOT set
                // there deliberately still wins.
                .env_remove("GOROOT")
                .env_values(tv.install_env())
                .env("GOBIN", tv.install_path().join("bin"))
                .execute();
            let stderr = stderr.lock().map(|s| s.clone()).unwrap_or_default();
            (result, stderr)
        };

        // `go` downloads modules itself, so `http_retries` does not reach it.
        // Retry the same version on a transient transport failure with the same
        // setting and backoff; a failure that is not transient is returned as is,
        // along with whether it says that the version does not exist.
        let install = async |v: String| {
            let mut backoff =
                mise_util::http::default_backoff_strategy(Settings::get().http_retries);
            let mut attempt = 1;
            loop {
                let (result, stderr) = install_once(&v).await;
                let Err(err) = result else {
                    return Ok(());
                };
                if !is_transient_go_network_failure(&stderr) {
                    let missing = is_missing_go_version(&stderr, &self.tool_name(), &v);
                    return Err((err, missing));
                }
                let Some(delay) = backoff.next() else {
                    return Err((err, false));
                };
                warn!(
                    "go install {}@{v} attempt {attempt} failed (transient): {err:#}; retrying in {delay:?}",
                    self.tool_name()
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
        };

        let (version, fallback) = go_install_versions(&install_version, &tv.request.version());
        if let Err((first_error, missing_version)) = install(version).await {
            // The unprefixed version can only fix a version lookup failure. After
            // a network failure it would hide the cause behind `unknown revision`,
            // and after any other failure it is a different request: without the
            // `v`, Go looks for a tag, branch or commit of that name. Retrying
            // after Go rejected a download that does not match the checksum
            // database would install whatever such a ref holds instead.
            if let Some(fallback) = fallback.filter(|_| missing_version) {
                warn!("Failed to install, trying again without added 'v' prefix");
                if let Err((retry_error, _)) = install(fallback).await {
                    return Err(go_install_retry_error(first_error, retry_error));
                }
            } else {
                return Err(first_error);
            }
        }

        Ok(tv)
    }

    fn resolve_lockfile_options(
        &self,
        request: &ToolRequest,
        _target: &PlatformTarget,
    ) -> Result<BTreeMap<String, String>> {
        let raw_opts = request.options().literal();
        Ok(GoOptions::new(&raw_opts).lockfile_options())
    }
}

fn go_install_versions(version: &str, requested_version: &str) -> (String, Option<String>) {
    if !version.starts_with('v') && versions::SemVer::new(version).is_some() {
        let fallback = (requested_version == version).then(|| version.to_string());
        (format!("v{version}"), fallback)
    } else {
        (version.to_string(), None)
    }
}

/// Whether `go install` stderr shows a transport failure worth retrying with
/// the same version, such as the proxy or checksum database dropping a stream.
/// A missing module or version is deterministic, and so is a DNS failure, which
/// mise's HTTP retries also skip.
fn is_transient_go_network_failure(stderr: &str) -> bool {
    const MARKERS: &[&str] = &[
        "stream error",
        "internal_error",
        "connection reset",
        "connection refused",
        "i/o timeout",
        "tls handshake timeout",
        "timeout awaiting response headers",
        "unexpected eof",
        ": eof",
        "500 internal server error",
        "502 bad gateway",
        "503 service unavailable",
        "504 gateway timeout",
        "429 too many requests",
    ];
    let stderr = stderr.to_lowercase();
    // A compiler diagnostic such as `syntax error: unexpected EOF` is not a
    // network failure.
    !stderr.contains("no such host")
        && !stderr.contains("syntax error")
        && MARKERS.iter().any(|m| stderr.contains(m))
}

/// Whether `go install package@version` stderr says that `version` of the
/// package's own module does not exist, which is the one failure the
/// unprefixed version can fix.
///
/// The rule: the output has a `module@version: ` token, at the start of the
/// output or after whitespace, where the module is the package path or a
/// leading part of it, followed by one of
///
/// - `invalid version: unknown revision rev`, from version control, where the
///   revision is the version itself or, for a module in a subdirectory of its
///   repository, `dir/version` with `dir` the trailing path elements of the
///   module path without its `/vN` major version suffix;
/// - `reading url: status`, from a module proxy, where the URL ends in
///   `/module/@v/version.info` with the module path in the proxy's encoding and
///   the status is 404 or 410; only the code is matched, since not every proxy
///   sends a reason phrase.
///
/// The token has to name the module and the version: the same words about a
/// dependency, another module whose path merely ends the same way, or another
/// version say nothing about the version that was asked for. A token after a
/// `requires` line is a dependency of a module Go found, even when its path
/// leads the package path, such as a parent module at the same version. A failed
/// verification is never a missing version, whatever else the output quotes:
/// Go found the version and refused what it downloaded.
fn is_missing_go_version(stderr: &str, package: &str, version: &str) -> bool {
    package
        .match_indices('/')
        .map(|(i, _)| &package[..i])
        .chain([package])
        .any(|module| is_missing_module_version(stderr, module, version))
}

/// Whether `go` output says that `version` of `module` itself does not exist,
/// by the rule [`is_missing_go_version`] describes, for that one module path.
///
/// Go has no other way to say so: `go list -m` exits 1 for every failure, and
/// with `-e` its `Error` field holds the same text. The wording is the same from
/// Go 1.21 on; anything else, such as a version-control or network failure, is
/// not a missing version.
fn is_missing_module_version(stderr: &str, module: &str, version: &str) -> bool {
    const VERIFICATION_MARKERS: &[&str] = &["verifying ", "checksum mismatch", "security error"];
    let stderr = stderr.to_lowercase();
    if VERIFICATION_MARKERS.iter().any(|m| stderr.contains(m)) {
        return false;
    }
    let token = format!("{}@{}: ", module.to_lowercase(), version.to_lowercase());
    stderr.match_indices(&token).any(|(i, _)| {
        let before = &stderr[..i];
        let at_boundary = before.chars().next_back().is_none_or(char::is_whitespace);
        let required = before.contains(" requires\n");
        at_boundary
            && !required
            && says_version_is_missing(&stderr[i + token.len()..], module, version)
    })
}

/// Whether `rest`, the text after a `module@version: ` token, is one of the two
/// messages [`is_missing_go_version`] describes. `rest` is in lower case,
/// `module` and `version` are as written.
fn says_version_is_missing(rest: &str, module: &str, version: &str) -> bool {
    // A proxy URL escapes the version's capitals as it does the module's.
    let encoded_version = encode_module_path(version).to_lowercase();
    let version = version.to_lowercase();
    let version = version.as_str();
    let next_word = |s: &str| {
        s.split(char::is_whitespace)
            .next()
            .unwrap_or_default()
            .to_string()
    };
    if let Some(rest) = rest.strip_prefix("invalid version: unknown revision ") {
        let revision = next_word(rest);
        if revision == version {
            return true;
        }
        let module = module.to_lowercase();
        let module = strip_major_version_suffix(&module);
        return revision
            .strip_suffix(version)
            .and_then(|dir| dir.strip_suffix('/'))
            .is_some_and(|dir| !dir.is_empty() && module.ends_with(&format!("/{dir}")));
    }
    if let Some(rest) = rest.strip_prefix("reading ") {
        let url = next_word(rest);
        let info = format!(
            "/{}/@v/{encoded_version}.info:",
            encode_module_path(module).to_lowercase()
        );
        let status = rest[url.len()..].trim_start();
        return url.ends_with(&info)
            && ["404", "410"].iter().any(|code| {
                status
                    .strip_prefix(code)
                    .is_some_and(|after| after.chars().next().is_none_or(char::is_whitespace))
            });
    }
    false
}

/// The module path without a `/vN` major version suffix, which names no
/// directory of the repository. Go writes one only for major version 2 and up,
/// without a leading zero, so a last element such as `v1` or `v0` is a
/// directory and stays.
fn strip_major_version_suffix(module: &str) -> &str {
    match module.rsplit_once('/') {
        Some((base, last))
            if last.strip_prefix('v').is_some_and(|n| {
                !n.is_empty()
                    && !n.starts_with('0')
                    && n != "1"
                    && n.bytes().all(|b| b.is_ascii_digit())
            }) =>
        {
            base
        }
        _ => module,
    }
}

fn go_install_retry_error(
    first_error: jdx_err::Report,
    retry_error: jdx_err::Report,
) -> jdx_err::Report {
    err!("{first_error:#}\nRetry without the 'v' prefix also failed: {retry_error:#}")
}

/// Returns install-time-only option keys for Go backend.
pub(crate) fn install_time_option_keys() -> Vec<String> {
    vec!["tags".into()]
}

const DEFAULT_GOPROXY: &str = "https://proxy.golang.org,direct";
const GO_PROXY_VERSION_INFO_CONCURRENCY: usize = 20;
const GO_LIST_VERSION_INFO_BATCH_SIZE: usize = 50;
/// How many of the newest versions get a release date from the module proxy.
///
/// A date costs one `.info` request, which these run 20 at a time, so this is
/// generous: it only exists to keep a module with thousands of tags from
/// spending a request per tag on dates nobody reads.
const GO_PROXY_VERSION_METADATA_LIMIT: usize = 100;
/// How many of the newest versions get a release date from `go list`.
///
/// Far lower, because this route reaches the module over VCS and each version
/// costs its own round trip — around half a second in practice, so dating a
/// module with hundreds of tags took minutes and usually hit the fetch timeout
/// instead of listing at all. Release dates decide which versions a
/// [`minimum_release_age`](https://mise.jdx.dev/configuration/settings.html#minimum_release_age)
/// cutoff hides, and a version without one counts as old enough to install, so
/// this has to cover the releases published inside that window — ten is ample
/// for the 24h default and still bounds the listing at a few seconds.
const GO_LIST_VERSION_METADATA_LIMIT: usize = 10;
/// Most bytes of a module proxy's `.info` or `@latest` answer that are read.
///
/// A real one is a few hundred bytes, but the proxy decides what it sends, and
/// the HTTP client's own limit is sized for one large document: these are
/// fetched 20 at a time, and the date out of each is kept until the whole
/// listing is dated.
const GO_PROXY_VERSION_INFO_MAX_BYTES: usize = 64 * 1024;
/// Most versions accepted in one module's version list.
///
/// The HTTP client caps the size of a proxy's `@v/list` response, not the
/// number of lines in it, and each line becomes an owned string, a parsed sort
/// key and a `VersionInfo`: hundreds of bytes for a line that can be two.
/// The most heavily tagged modules have a few thousand versions, so a longer
/// list is refused rather than truncated: `@v/list` is unordered, and cutting
/// it short could drop the newest versions.
const GO_MODULE_VERSIONS_LIMIT: usize = 100_000;

impl GoBackend {
    pub(crate) fn from_arg(ba: BackendArg) -> Self {
        let tool_name = ba.tool_name();
        let module_candidates = check_go_package_path(&tool_name)
            .map(|()| module_path_candidates(&tool_name))
            .map_err(|reason| format!("{tool_name:?} is not a Go package path: {reason}"));
        Self {
            ba: Arc::new(ba),
            module_candidates,
        }
    }

    /// The module paths that could provide the tool's package, deepest first.
    /// Fails for a tool name that is not a Go package path.
    fn module_candidates(&self) -> Result<&[String]> {
        match &self.module_candidates {
            Ok(candidates) => Ok(candidates),
            Err(err) => Err(err!("{err}")),
        }
    }

    /// Query `$GOPROXY` to find versions, matching `go install`'s resolution algorithm.
    /// Returns `None` when `go list` should list instead: no proxy is configured, Go
    /// should handle private-module routing, or no proxy serves the module and GOPROXY
    /// goes on to `direct`. Returns an empty list when a proxy lists more versions than
    /// mise accepts or no route reaches the module, and an error when a proxy fails.
    async fn fetch_proxy_versions(
        &self,
        config: &Arc<Config>,
        candidates: &[String],
    ) -> jdx_err::Result<Option<Vec<VersionInfo>>> {
        let env = self.go_routing_env(config).await?;
        if go_native_resolution_enabled(&env) {
            return Ok(None);
        }

        // Read GOPROXY from the effective mise environment. In particular, this
        // includes values supplied through [env], which are not necessarily in
        // mise's own process environment, and those saved with `go env -w`.
        let proxies = parse_goproxy(env.get("GOPROXY").map(String::as_str));
        if proxies.is_empty() {
            return Ok(None);
        }

        Ok(match proxy_module(&proxies, candidates).await {
            ProxyModule::Listed(path, mut versions) => {
                // `@v/list` is unordered, so sort before fetching metadata:
                // only the newest versions get a `.info` request. Ordering
                // these by semver is sound where it generally is not —
                // https://go.dev/ref/mod#versions requires module versions to
                // be semver, and `proxy_module` has already dropped anything
                // `Versioning` cannot parse, so nothing here falls back to
                // arbitrary ordering.
                versions.sort_by_cached_key(|v| Versioning::new(v.trim_start_matches('v')));
                Some(fetch_proxy_version_infos(&proxies, path, &versions).await)
            }
            ProxyModule::Latest(info) => Some(vec![version_info_from_metadata(info)]),
            // `go list` would read the same answer again with no limit.
            ProxyModule::Refused => Some(vec![]),
            // A proxy error ends the listing, as it does the release-date
            // lookup: `go list` would ask the same proxies again and read their
            // answer with no limit. An error is not cached, so the next listing
            // asks again.
            ProxyModule::Failed(path) => {
                return Err(err!(
                    "module proxy could not be reached to list the versions of {path}"
                ));
            }
            // Go goes on to `direct` past a 404 or 410, and only then does
            // `go list` reach anything the proxies did not.
            ProxyModule::NotServed if go_has_native_route(&env) => None,
            ProxyModule::NotServed => {
                warn!(
                    "no GOPROXY entry serves a module for {}, and none goes to its source",
                    self.tool_name()
                );
                Some(vec![])
            }
        })
    }

    /// The `go` that version lookups run (see [`lookup_go_program`]).
    async fn lookup_go(&self, config: &Arc<Config>) -> std::ffi::OsString {
        lookup_go_program(self.spawn_program(config, None, "go").await)
    }

    /// mise's own environment, and the module routing settings Go reads in it,
    /// including those saved with `go env -w` (see [`effective_go_routing`]),
    /// or `None` when `go` could not say.
    async fn go_routing_settings(
        &self,
        config: &Arc<Config>,
    ) -> jdx_err::Result<(BTreeMap<String, String>, Option<BTreeMap<String, String>>)> {
        let env = self.dependency_env(config).await?;
        let go = self.lookup_go(config).await;
        let routing = effective_go_routing(&go, &env, GO_ENV_DEADLINE).await;
        Ok((env, routing))
    }

    /// The environment for every lookup of versions and their dates: mise's
    /// own, with the module routing settings as Go reads them, and no route to
    /// `direct` when Go could not say what they are (see [`apply_go_routing`]).
    async fn go_routing_env(
        &self,
        config: &Arc<Config>,
    ) -> jdx_err::Result<BTreeMap<String, String>> {
        let (mut env, routing) = self.go_routing_settings(config).await?;
        apply_go_routing(&mut env, routing);
        Ok(env)
    }

    /// Environment for `go list` metadata queries, from
    /// [`Self::go_routing_env`].
    ///
    /// Adds `GOTOOLCHAIN=local` on top of the normal dependency env so that an
    /// untrusted project `go.mod` cannot make `go` download and re-exec a
    /// different toolchain (Go >= 1.21). This is what lets `go list` run under
    /// safe mode: version listing then only performs module-metadata queries
    /// (including VCS access for GOPROXY=direct) without any toolchain
    /// download-and-execute step.
    ///
    /// `GOWORK=off` and [`go_list`] running in a directory of mise's own keep
    /// a project `go.work` or `go.mod` out of the query altogether: as the main
    /// module, its `exclude` lines would hide versions from a listing that is
    /// cached for every directory.
    ///
    /// `GOPROXY` is narrowed to `direct` or `off` by [`restrict_go_list_routes`],
    /// so `go list` never reads a module proxy's answer with no size limit.
    async fn go_list_env(&self, config: &Arc<Config>) -> jdx_err::Result<BTreeMap<String, String>> {
        let mut env = self.go_routing_env(config).await?;
        env.insert("GOTOOLCHAIN".to_string(), "local".to_string());
        env.insert("GOWORK".to_string(), "off".to_string());
        restrict_go_list_routes(&mut env);
        Ok(env)
    }

    async fn fetch_go_module_versions(
        &self,
        config: &Arc<Config>,
        mod_path: &str,
    ) -> jdx_err::Result<Option<Vec<VersionInfo>>> {
        let go = self.lookup_go(config).await;
        let raw = match go_list(
            &go,
            &[
                "list",
                "-mod=readonly",
                "-m",
                "-versions",
                "-json",
                "--",
                mod_path,
            ],
            &self.go_list_env(config).await?,
        )
        .await
        {
            Ok(raw) => raw,
            Err(err) => {
                // `_list_remote_versions` calls this once per module-path candidate, so a
                // valid setup routinely produces misses. `go` writes its own complaint to
                // stderr for each one; capturing it into the error keeps the default output
                // clean and leaves it readable under `--verbose`.
                debug!("go list -versions failed for {mod_path}: {err:#}");
                return Ok(None);
            }
        };

        let mod_info = match serde_json::from_str::<GoModInfo>(&raw) {
            Ok(info) => info,
            Err(_) => return Ok(None),
        };

        if mod_info.versions.is_empty() {
            return self.fetch_go_module_latest_info(config, mod_path).await;
        }
        // `go` relays whatever the proxy or the repository listed. Too long a
        // list is still the module's answer, and lists nothing.
        if mod_info.versions.len() > GO_MODULE_VERSIONS_LIMIT {
            warn!(
                "ignoring Go module version list for {mod_path}: more than {GO_MODULE_VERSIONS_LIMIT} versions"
            );
            return Ok(Some(vec![]));
        }

        let versions = self
            .fetch_go_module_version_infos(config, mod_path, &mod_info.versions)
            .await;

        Ok(Some(versions))
    }

    /// Attach release dates to the newest versions of a module.
    ///
    /// Dates are best-effort: a failed query leaves those versions undated
    /// rather than failing the listing.
    async fn fetch_go_module_version_infos(
        &self,
        config: &Arc<Config>,
        mod_path: &str,
        versions: &[String],
    ) -> Vec<VersionInfo> {
        let bare = |version: &String| VersionInfo {
            version: version.trim_start_matches('v').to_string(),
            ..Default::default()
        };
        let env = match self.go_list_env(config).await {
            Ok(env) => env,
            Err(_) => return versions.iter().map(bare).collect(),
        };

        // Resolved once for every batch below. Metadata is best-effort — a failed batch
        // leaves those versions with defaults rather than failing the listing — so without
        // this the whole enrichment step would silently no-op on a Windows go that is not
        // spawnable by bare name.
        let go = self.lookup_go(config).await;

        // `go list -m -versions` orders versions ascending, so the newest ones
        // are at the end; everything before them stays undated.
        let (_, newest) = split_for_metadata(versions, GO_LIST_VERSION_METADATA_LIMIT);
        let mut metadata_by_version = HashMap::with_capacity(newest.len());
        for chunk in newest.chunks(GO_LIST_VERSION_INFO_BATCH_SIZE) {
            let mut args = vec![
                "list".to_string(),
                "-mod=readonly".to_string(),
                "-m".to_string(),
                "-json".to_string(),
                "--".to_string(),
            ];
            for version in chunk {
                args.push(format!("{mod_path}@{version}"));
            }
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let raw = match go_list(&go, &args, &env).await {
                Ok(raw) => raw,
                Err(err) => {
                    debug!("go list metadata batch failed for {mod_path}: {err:#}");
                    continue;
                }
            };
            let Ok(infos) = Deserializer::from_str(&raw)
                .into_iter::<GoModuleVersionMetadata>()
                .collect::<Result<Vec<_>, _>>()
            else {
                continue;
            };
            for info in infos {
                metadata_by_version.insert(info.version.clone(), info);
            }
        }

        versions
            .iter()
            .map(|version| match metadata_by_version.remove(version) {
                Some(info) => version_info_from_metadata(info),
                None => bare(version),
            })
            .collect()
    }

    /// Read one module version's metadata through `go list`.
    async fn fetch_go_module_version_metadata(
        &self,
        config: &Arc<Config>,
        mod_path: &str,
        version: &str,
    ) -> jdx_err::Result<GoModuleVersionMetadata> {
        let env = self.go_list_env(config).await?;
        let go = self.lookup_go(config).await;
        let target = format!("{mod_path}@{version}");
        let raw = go_list(
            &go,
            &[
                "list",
                "-mod=readonly",
                "-m",
                "-json",
                "--",
                target.as_str(),
            ],
            &env,
        )
        .await
        .inspect_err(|err| {
            // Candidates that are not the module root miss routinely, so this
            // stays quiet here; the caller decides whether every candidate
            // missing amounts to a failure worth reporting.
            debug!("go list metadata failed for {target}: {err:#}");
        })?;
        serde_json::from_str::<GoModuleVersionMetadata>(&raw)
            .wrap_err_with(|| format!("failed to parse Go module metadata for {target}"))
    }

    /// Resolve `@latest` for the module-path candidates through the module proxies.
    async fn proxy_latest_stable(
        &self,
        proxies: &[GoProxy],
        candidates: &[String],
    ) -> LatestOutcome {
        for mod_path in candidates {
            match query_proxy_latest(proxies, &encode_module_path(mod_path)).await {
                ProxyVersionInfoResult::Found(info) => {
                    return classify_latest(mod_path, version_info_from_metadata(info));
                }
                ProxyVersionInfoResult::NotFound => {}
                // A failing proxy is not a missing module: leave the report to
                // the version-list path.
                ProxyVersionInfoResult::Error | ProxyVersionInfoResult::TooLarge => {
                    return LatestOutcome::Unresolved;
                }
            }
        }
        LatestOutcome::NotFound
    }

    /// Resolve `@latest` for the module-path candidates through `go list`.
    async fn go_latest_stable(&self, config: &Arc<Config>, candidates: &[String]) -> LatestOutcome {
        for mod_path in candidates {
            match self.fetch_go_module_latest_info(config, mod_path).await {
                Ok(Some(mut infos)) => {
                    if let Some(info) = infos.pop() {
                        return classify_latest(mod_path, info);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    debug!("failed to resolve latest Go module candidate {mod_path}: {err:#}");
                }
            }
        }
        LatestOutcome::NotFound
    }

    /// Resolve a module's `@latest` version using Go's native module routing.
    async fn fetch_go_module_latest_info(
        &self,
        config: &Arc<Config>,
        mod_path: &str,
    ) -> jdx_err::Result<Option<Vec<VersionInfo>>> {
        let env = self.go_list_env(config).await?;
        let go = self.lookup_go(config).await;
        let latest = format!("{mod_path}@latest");
        let raw = go_list(
            &go,
            &[
                "list",
                "-mod=readonly",
                "-m",
                "-json",
                "--",
                latest.as_str(),
            ],
            &env,
        )
        .await
        .wrap_err_with(|| format!("failed to resolve latest Go module version for {mod_path}"))?;
        let info = serde_json::from_str::<GoModuleVersionMetadata>(&raw).wrap_err_with(|| {
            format!("failed to parse latest Go module metadata for {mod_path}")
        })?;
        Ok(Some(vec![version_info_from_metadata(info)]))
    }
}

/// Run a `go list` query with `env` as its whole environment, in
/// `CACHE/go-meta` rather than the directory mise was started in.
///
/// `go` takes the `go.mod` of its working directory or the nearest parent as
/// the main module, and a project's module would filter what the query
/// returns. The cache directory can sit inside a project, so it holds an empty
/// module of its own, which ends that search before it reaches a project file.
async fn go_list(go: &OsStr, args: &[&str], env: &BTreeMap<String, String>) -> Result<String> {
    const GO_META_MOD: &str = "module mise.invalid/go-meta\n";
    let dir = crate::dirs::CACHE.join("go-meta");
    crate::file::create_dir_all(&dir)?;
    let go_mod = dir.join("go.mod");
    if std::fs::read_to_string(&go_mod).ok().as_deref() != Some(GO_META_MOD) {
        crate::file::write_atomic(&go_mod, GO_META_MOD)?;
    }
    // `go` itself, and what it starts in turn (`git` and the other
    // version-control tools it fetches modules with), come from the absolute
    // PATH entries alone: a relative or empty entry names a directory in
    // whatever checkout mise runs in, and Go refuses to run a tool found
    // through one. Version lookups, and the `go env` that picks their route,
    // run on any listing, so a checkout must not be able to supply the `go`.
    let program = go_program(go, env)?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.env_clear().envs(env);
    if let Some((key, search)) = absolute_search_path(env) {
        cmd.env(key, search);
    }
    cmd.current_dir(&dir);
    crate::cmd::cmd_read_async_command(cmd, &go.to_string_lossy(), args).await
}

/// The `go` that version lookups run: one that `spawn_program` found at an
/// absolute path (the toolset's, on Windows), or else the bare name, which
/// [`go_program`] looks up in the absolute PATH entries alone.
///
/// On Windows `spawn_program` also searches the PATH mise was started with,
/// relative entries included, and can return a checkout's `bin\go.exe`; such
/// a result is dropped for the bare name, so the lookup cannot run it.
fn lookup_go_program(spawnable: std::ffi::OsString) -> std::ffi::OsString {
    let path = std::path::Path::new(&spawnable);
    if path.is_absolute() || is_bare_program_name(path) {
        spawnable
    } else {
        debug!(
            "not running go at {}, which is not an absolute path",
            path.display()
        );
        std::ffi::OsString::from("go")
    }
}

/// A program name with no directory part, root or drive (`go`, `go.exe`),
/// which is looked up in PATH. `C:go.exe` and `\go.exe` are not bare: on
/// Windows they are read against a current directory.
fn is_bare_program_name(path: &std::path::Path) -> bool {
    matches!(
        path.components().collect::<Vec<_>>().as_slice(),
        [std::path::Component::Normal(_)]
    )
}

/// `env`'s PATH entry, whatever the case of its name (Windows reads `Path`).
fn search_path(env: &BTreeMap<String, String>) -> Option<(&String, &String)> {
    env.iter().find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
}

/// `env`'s PATH variable and its value without the relative and empty
/// entries, or `None` when `env` has no PATH. An empty entry means the
/// current directory to a POSIX search.
fn absolute_search_path(env: &BTreeMap<String, String>) -> Option<(&String, std::ffi::OsString)> {
    let (key, search) = search_path(env)?;
    let absolute = std::env::split_paths(search).filter(|dir| dir.is_absolute());
    // Entries split from one PATH join back into one; were that to fail, no
    // entry is passed on rather than every one.
    let search = std::env::join_paths(absolute).unwrap_or_default();
    Some((key, search))
}

/// `program` as an absolute path to start in another directory.
///
/// An absolute path is kept. A bare name is looked up in the absolute entries
/// of `env`'s PATH, the way execvp would look; it is never left for the OS to
/// look up, which would read relative and empty entries against the current
/// directory. A relative path with a directory part (`bin/go`, or `bin\go.exe`
/// found through a relative PATH entry on Windows) names a file of the
/// checkout mise runs in, and is refused.
fn go_program(program: &OsStr, env: &BTreeMap<String, String>) -> Result<std::ffi::OsString> {
    let path = std::path::Path::new(program);
    if path.is_absolute() {
        return Ok(program.to_os_string());
    }
    if !is_bare_program_name(path) {
        return Err(err!(
            "{} is not an absolute path, and go is only run from one",
            path.display()
        ));
    }
    let not_found = || {
        err!(
            "{} was not found in an absolute PATH entry",
            program.to_string_lossy()
        )
    };
    let (_, search) = search_path(env).ok_or_else(not_found)?;
    let names = crate::file::executable_names(&program.to_string_lossy());
    std::env::split_paths(search)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| {
            names
                .iter()
                .map(|name| dir.join(name))
                // Spawnable rather than executable: on Windows a `go.ps1` may
                // come first, and `Command::new` cannot start it.
                .find(|candidate| {
                    candidate.is_file()
                        && crate::file::is_spawnable(candidate)
                        && may_execute(candidate)
                })
        })
        .map(std::path::PathBuf::into_os_string)
        .ok_or_else(not_found)
}

/// Whether the OS lets this process execute `path`, as execvp asks before it
/// goes on to the next PATH entry: an execute bit for someone else, or a file
/// on a `noexec` mount, is not enough. `access` checks the real ids, which are
/// mise's effective ones too, since mise is not installed setuid.
#[cfg(unix)]
fn may_execute(path: &std::path::Path) -> bool {
    nix::unistd::access(path, nix::unistd::AccessFlags::X_OK).is_ok()
}

/// Windows has no execute permission to check beyond the extension, which
/// `is_spawnable` has checked.
#[cfg(not(unix))]
fn may_execute(_path: &std::path::Path) -> bool {
    true
}

/// Result of asking one route for a module's `@latest` version.
enum LatestOutcome {
    /// A stable release to install.
    Found(VersionInfo),
    /// The module was reached but `@latest` is not a stable release, or the
    /// route itself failed. Either way the version-list path decides.
    Unresolved,
    /// No module of that path here; another route may still have it.
    NotFound,
}

/// Accept a resolved `@latest` only when it is a stable release.
fn classify_latest(mod_path: &str, mut info: VersionInfo) -> LatestOutcome {
    if !is_stable_go_version(&info.version) {
        debug!("Go @latest resolved to a non-release version for {mod_path}");
        // This candidate is the module root; fall back to the normal
        // version-list path instead of trying a different module.
        return LatestOutcome::Unresolved;
    }
    // Checked here rather than relying on `VersionInfo::prerelease`, which
    // module metadata does not set.
    info.prerelease = Some(false);
    LatestOutcome::Found(info)
}

/// Split a version list ordered oldest-first into the versions that stay
/// undated and the newest `limit` worth a metadata query.
fn split_for_metadata(versions: &[String], limit: usize) -> (&[String], &[String]) {
    versions.split_at(versions.len().saturating_sub(limit))
}

/// The longest `go:` tool name mise looks up.
///
/// Go sets no length limit, but real import paths stay far below this, and
/// every path prefix of the name becomes a candidate module: the cap keeps a
/// name from config that loads without trust from costing memory and requests
/// that grow with the square of its length.
const GO_PACKAGE_PATH_MAX_LEN: usize = 1024;

/// Check that `name` is a Go package path, or a package pattern with `...`
/// wildcards, by the rules `golang.org/x/mod/module.CheckImportPath` applies:
/// path elements of ASCII letters, digits and `-._~+` that are not empty and
/// neither begin nor end with a dot, and no leading dash. A name that passes
/// cannot be read as a flag by `go` and stays one path below the module
/// proxy's URL: it has no `..` element, `?`, `#`, `%` or `\`.
fn check_go_package_path(name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        return Err("empty path".to_string());
    }
    if name.len() > GO_PACKAGE_PATH_MAX_LEN {
        return Err(format!(
            "longer than {GO_PACKAGE_PATH_MAX_LEN} bytes ({} bytes)",
            name.len()
        ));
    }
    if name.starts_with('-') {
        return Err("leading dash".to_string());
    }
    for elem in name.split('/') {
        if elem.is_empty() {
            return Err("empty path element".to_string());
        }
        if let Some(c) = elem
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || "-._~+".contains(*c)))
        {
            return Err(format!("invalid character {c:?}"));
        }
        // A `...` wildcard may begin or end an element of a pattern; it is
        // never the `.` or `..` that the module proxy URL would resolve.
        if !elem.contains("...") && (elem.starts_with('.') || elem.ends_with('.')) {
            return Err(format!("path element {elem:?} begins or ends with a dot"));
        }
    }
    Ok(())
}

/// The prefixes of a package path checked by [`check_go_package_path`] that can
/// be module paths, deepest first: a module path has no `+` and no wildcard.
fn module_path_candidates(package_path: &str) -> Vec<String> {
    let parts: Vec<&str> = package_path.split('/').collect();
    (1..=parts.len())
        .rev()
        .filter(|&i| {
            parts[..i]
                .iter()
                .all(|elem| !elem.contains('+') && !elem.contains("..."))
        })
        .map(|i| parts[..i].join("/"))
        .collect()
}

enum ProxyListResult {
    Versions(Vec<String>),
    NotFound,
    /// A proxy listed more than [`GO_MODULE_VERSIONS_LIMIT`] versions. This
    /// does not hand the lookup to `go list`, which would fetch the same list
    /// again: mise lists no versions.
    TooMany,
    /// A proxy failed to answer, and no later one listed the module. Also kept
    /// from `go list`, which would ask the same proxies again.
    Error,
}

enum ProxyVersionInfoResult {
    Found(GoModuleVersionMetadata),
    NotFound,
    Error,
    /// A proxy answered with more than `GO_PROXY_VERSION_INFO_MAX_BYTES`. Not
    /// an error to retry through `go list`, which would read the same answer
    /// from the same proxy with no limit.
    TooLarge,
}

#[derive(Clone, Debug, PartialEq)]
enum FallThrough {
    OnNotFound,
    OnAnyError,
}

#[derive(Clone)]
struct GoProxy {
    url: String,
    fall_through: FallThrough,
}

/// What one GOPROXY entry answered for one endpoint.
enum ProxyReply {
    Body(String),
    /// A 404 or 410, or a file the cache does not have: Go goes on to the
    /// next entry past `,` as well as `|`.
    NotFound,
    /// More than the endpoint's byte limit.
    TooLarge,
    /// Any other failure, including an endpoint mise refuses to read.
    Failed,
}

/// Fetch `endpoint` (a path in the module proxy protocol, such as
/// `example.com/!tool/@v/list`) from one GOPROXY entry, reading at most
/// `max_bytes` of the answer.
async fn proxy_get(proxy: &GoProxy, endpoint: &str, max_bytes: usize) -> ProxyReply {
    if is_file_goproxy(&proxy.url) {
        return file_proxy_get(&proxy.url, endpoint, max_bytes).await;
    }
    let url = format!("{}/{endpoint}", proxy.url);
    match HTTP_FETCH
        .get_text_request(&url)
        .max_bytes(max_bytes)
        .send()
        .await
    {
        Ok(body) => ProxyReply::Body(body),
        Err(e) => {
            let is_not_found_or_gone = e
                .downcast_ref::<reqwest::Error>()
                .and_then(|e| e.status())
                .is_some_and(|s| {
                    s == reqwest::StatusCode::NOT_FOUND || s == reqwest::StatusCode::GONE
                });
            if is_not_found_or_gone {
                ProxyReply::NotFound
            } else if crate::http::BodyTooLarge::is_cause_of(&e) {
                ProxyReply::TooLarge
            } else {
                ProxyReply::Failed
            }
        }
    }
}

/// Read `endpoint` from a `file://` GOPROXY entry: a module cache on disk,
/// laid out as the proxy protocol's paths, which Go reads in its place in the
/// chain. Read here rather than left to `go list`, so the chain is asked in
/// Go's order and every answer has the same byte limit as over HTTP.
async fn file_proxy_get(root: &str, endpoint: &str, max_bytes: usize) -> ProxyReply {
    use tokio::io::AsyncReadExt;

    // The module path and version come from config and from proxy answers,
    // so nothing in them may lead out of the cache root: no parent element,
    // no absolute path, no Windows separator or drive, no NUL.
    if endpoint.contains("..") || endpoint.starts_with('/') || endpoint.contains(['\\', ':', '\0'])
    {
        debug!("refusing to read Go module cache path {endpoint:?}");
        return ProxyReply::Failed;
    }
    let Some(root) = url::Url::parse(root)
        .ok()
        .and_then(|url| url.to_file_path().ok())
    else {
        debug!("GOPROXY file:// entry is not a local path");
        return ProxyReply::Failed;
    };
    let file = match tokio::fs::File::open(root.join(endpoint)).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ProxyReply::NotFound,
        Err(_) => return ProxyReply::Failed,
    };
    // The size on disk can change while the file is read, so the limit is
    // enforced on what is read rather than taken from the file's metadata.
    let mut body = Vec::new();
    if file
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut body)
        .await
        .is_err()
    {
        return ProxyReply::Failed;
    }
    if body.len() > max_bytes {
        return ProxyReply::TooLarge;
    }
    match String::from_utf8(body) {
        Ok(body) => ProxyReply::Body(body),
        Err(_) => ProxyReply::Failed,
    }
}

/// Read a proxy's `@v/list` response, one version per line. Returns `None`
/// when it lists more than [`GO_MODULE_VERSIONS_LIMIT`] versions.
fn parse_proxy_version_list(body: &str) -> Option<Vec<String>> {
    let versions: Vec<String> = body
        .lines()
        .filter(|l| !l.is_empty())
        // One past the limit is enough to tell, without allocating the rest.
        .take(GO_MODULE_VERSIONS_LIMIT + 1)
        .map(|s| s.to_string())
        .collect();
    (versions.len() <= GO_MODULE_VERSIONS_LIMIT).then_some(versions)
}

/// The module the proxies list versions for, as listing picks it.
enum ProxyModule<'a> {
    /// The deepest candidate the proxies list semver versions for, with those
    /// versions, unsorted.
    Listed(&'a String, Vec<String>),
    /// The deepest candidate that lists no semver versions but resolves
    /// `@latest`: its answer.
    Latest(GoModuleVersionMetadata),
    /// A candidate answered with more than mise reads, so listing lists
    /// nothing rather than have `go list` read the same answer again.
    Refused,
    /// A candidate's answer failed some other way (a server error, a network
    /// error, a body that does not parse), anywhere in the GOPROXY chain, so
    /// whether it is the module is unknown. Holds that candidate.
    Failed(&'a String),
    /// No proxy is used, or every proxy answers 404 or 410 for every candidate.
    NotServed,
}

/// Aborts the tasks it holds when dropped, so the requests a caller no longer
/// needs, or one that timed out, stop instead of running on detached.
struct AbortOnDrop<T>(Vec<tokio::task::JoinHandle<T>>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

/// Find the module among `candidates`, deepest first, that the proxies list
/// versions for. Listing takes its versions from this module.
///
/// Every candidate's list is requested at once, but the answers are read in
/// order and the rest are dropped once one decides: a slow list for a
/// shallower candidate does not hold up the module a deeper one names.
async fn proxy_module<'a>(proxies: &[GoProxy], candidates: &'a [String]) -> ProxyModule<'a> {
    if proxies.is_empty() {
        return ProxyModule::NotServed;
    }
    let mut lists = AbortOnDrop(
        candidates
            .iter()
            .map(|path| {
                let encoded = encode_module_path(path);
                let proxies = proxies.to_vec();
                tokio::spawn(mise_util::untrusted_hosts::inherit_trusted_scope(
                    async move { query_proxy_list(&proxies, &encoded).await },
                ))
            })
            .collect(),
    );

    for (path, list) in candidates.iter().zip(lists.0.iter_mut()) {
        let result = match list.await {
            Ok(result) => result,
            Err(e) => {
                warn!("proxy query task panicked: {e}");
                continue;
            }
        };
        match result {
            ProxyListResult::Versions(versions) => {
                let versions: Vec<String> = versions
                    .into_iter()
                    .filter(|v| Versioning::new(v.trim_start_matches('v')).is_some())
                    .collect();
                if !versions.is_empty() {
                    return ProxyModule::Listed(path, versions);
                }
                // A module with only pseudo-versions lists nothing usable;
                // check whether @latest resolves.
                match query_proxy_latest(proxies, &encode_module_path(path)).await {
                    ProxyVersionInfoResult::Found(info) => return ProxyModule::Latest(info),
                    ProxyVersionInfoResult::NotFound => {}
                    ProxyVersionInfoResult::Error => return ProxyModule::Failed(path),
                    ProxyVersionInfoResult::TooLarge => return ProxyModule::Refused,
                }
            }
            ProxyListResult::NotFound => {}
            ProxyListResult::TooMany => return ProxyModule::Refused,
            ProxyListResult::Error => return ProxyModule::Failed(path),
        }
    }
    ProxyModule::NotServed
}

/// What the module proxies said about the release date of a version.
enum ProxyReleaseDate {
    /// A candidate's `.info` answered, after every proxy answered 404 or 410
    /// for the `missed` candidates deeper than it. Its date may still be
    /// missing.
    Found { missed: usize, time: Option<String> },
    /// The date could not be read: a proxy refused or failed to answer for a
    /// candidate, so whether that candidate holds the version is unknown.
    /// `go list` is not asked: it would ask the same proxies again and read
    /// their answer with no limit on its size, or date the version from a
    /// parent module, which is another release.
    Unknown(jdx_err::Report),
    /// No proxy is used, or every proxy answers 404 or 410 for every
    /// candidate's `.info`. Go itself goes on to the next GOPROXY entry then,
    /// which can be `direct`.
    NotServed,
}

/// Ask the module proxies for the release date of `version` (with its `v`).
///
/// Each candidate's `.info` for the version is asked, deepest first, and the
/// first that answers dates it, with the same size limit as listing. That is
/// how `go install` resolves `pkg@version`: from the longest module path that
/// has the version. No `@v/list` is fetched, so a list that is slow or down
/// cannot keep the date from being read, and the module is resolved when the
/// date is asked rather than remembered from a listing it could disagree with.
///
/// A shallower candidate answers only when every deeper one is a clean miss:
/// the same version of a parent module is another release, so an error or a
/// refusal on a deeper candidate ends the lookup instead of falling through to
/// the parent's date. Every request is sent at once and the answers are read
/// in order, so a slow parent does not hold up a deeper candidate that answers.
async fn proxy_release_date(
    proxies: &[GoProxy],
    candidates: &[String],
    version: &str,
) -> ProxyReleaseDate {
    if proxies.is_empty() {
        return ProxyReleaseDate::NotServed;
    }
    let mut infos = AbortOnDrop(
        candidates
            .iter()
            .map(|path| {
                let endpoint = format!(
                    "{}/@v/{}.info",
                    encode_module_path(path),
                    encode_module_version(version)
                );
                let proxies = proxies.to_vec();
                tokio::spawn(mise_util::untrusted_hosts::inherit_trusted_scope(
                    async move { query_proxy_version_metadata(&proxies, &endpoint).await },
                ))
            })
            .collect(),
    );
    for (missed, (path, info)) in candidates.iter().zip(infos.0.iter_mut()).enumerate() {
        let result = match info.await {
            Ok(result) => result,
            Err(e) => {
                return ProxyReleaseDate::Unknown(err!(
                    "module proxy query for {path}@{version} failed: {e}"
                ));
            }
        };
        match result {
            ProxyVersionInfoResult::Found(info) => {
                return ProxyReleaseDate::Found {
                    missed,
                    time: info.time,
                };
            }
            ProxyVersionInfoResult::NotFound => {}
            ProxyVersionInfoResult::Error => {
                return ProxyReleaseDate::Unknown(err!(
                    "module proxy could not be reached for {path}@{version}"
                ));
            }
            ProxyVersionInfoResult::TooLarge => {
                return ProxyReleaseDate::Unknown(err!(
                    "module proxy answered with more than {} KiB for {path}@{version}",
                    GO_PROXY_VERSION_INFO_MAX_BYTES / 1024
                ));
            }
        }
    }
    ProxyReleaseDate::NotServed
}

/// Date `tool@version` from what the proxies answered, asking `go_list` first
/// about each candidate deeper than the one they dated.
///
/// Go tries the whole GOPROXY chain for one module path, `direct` included,
/// before it takes a shorter one. A nested module the proxies do not serve
/// but its repository has is therefore what `go install` takes, and the
/// parent's date the proxies gave is another release's. With a route past the
/// proxies, each candidate they cleanly missed is asked through `go_list`,
/// all at once, and the answers are read deepest first, as Go reads them: the
/// first that dates the version settles it, without waiting for the
/// shallower ones, which are dropped (`go list` is killed on drop).
///
/// Only Go saying that the module has no such version (see
/// [`is_missing_module_version`]) is a miss that moves on to a shallower
/// path, as most deeper candidates are not modules at all. Any other failure,
/// such as a network or version-control error, leaves the date unknown, as Go
/// reports such an error rather than take a shorter path. A `go list` that
/// does not answer within `go_list_deadline` is such a failure, so a hang is
/// reported as itself rather than as the whole lookup timing out. A proxy error
/// has already ended the lookup by now: `ProxyReleaseDate::Unknown` is returned
/// as it is.
async fn release_date_past_proxies<'a, F, Fut>(
    tool: &str,
    version: &str,
    candidates: &'a [String],
    proxy_date: ProxyReleaseDate,
    native_route: bool,
    go_list_deadline: std::time::Duration,
    go_list: F,
) -> Result<Option<String>>
where
    F: Fn(&'a String) -> Fut,
    Fut: Future<Output = Result<GoModuleVersionMetadata>>,
{
    let (missed, proxy_time) = match proxy_date {
        ProxyReleaseDate::Found { missed, time } => (missed, Some(time)),
        ProxyReleaseDate::Unknown(err) => return Err(err),
        ProxyReleaseDate::NotServed => (candidates.len(), None),
    };
    if native_route {
        let mut answers: futures_util::stream::FuturesOrdered<_> = candidates[..missed]
            .iter()
            .map(|path| {
                let answer = go_list(path);
                async move {
                    tokio::time::timeout(go_list_deadline, answer)
                        .await
                        .unwrap_or_else(|_| {
                            Err(err!("go list did not answer within {go_list_deadline:?}"))
                        })
                }
            })
            .collect();
        let mut paths = candidates[..missed].iter();
        while let Some(answer) = futures_util::StreamExt::next(&mut answers).await {
            let path = paths.next().map(String::as_str).unwrap_or_default();
            match answer {
                Ok(metadata) => return Ok(metadata.time),
                Err(err) if is_missing_module_version(&format!("{err:#}"), path, version) => {}
                Err(err) => {
                    return Err(err.wrap_err(format!("go list could not date {path}@{version}")));
                }
            }
        }
    }
    match proxy_time {
        Some(time) => Ok(time),
        None if !native_route => Err(err!(
            "no GOPROXY entry serves {tool}@{version}, and none goes to its source"
        )),
        // Only versions the listing already produced reach this, so the
        // module does resolve; every route saying it has no such version
        // means something was broken rather than undated. A private module
        // under the default `proxy,direct` GOPROXY is not on the proxy, and
        // reporting no date for it would hand the cutoff an undated version
        // to treat as eligible.
        None => Err(err!("no route Go takes has {tool}@{version}")),
    }
}

async fn query_proxy_list(proxies: &[GoProxy], encoded_path: &str) -> ProxyListResult {
    let mut too_many = false;
    // An error that `|` moved past still decides the answer when no later proxy
    // lists the module: Go reports it rather than a 404 from a later proxy, so
    // this is not a clean miss to hand to `go list`.
    let mut errored = false;
    let endpoint = format!("{encoded_path}/@v/list");
    for proxy in proxies {
        match proxy_get(proxy, &endpoint, crate::http::MAX_BODY_BYTES).await {
            ProxyReply::Body(body) => {
                if let Some(versions) = parse_proxy_version_list(&body) {
                    return ProxyListResult::Versions(versions);
                }
                // Not a usable answer. `|` moves on to the next proxy as after
                // any error; otherwise the lookup ends here.
                // The URL stays out of the message: GOPROXY can hold credentials.
                warn!(
                    "ignoring Go module proxy version list for {encoded_path}: more than {GO_MODULE_VERSIONS_LIMIT} versions"
                );
                too_many = true;
                if proxy.fall_through == FallThrough::OnAnyError {
                    continue;
                }
                return ProxyListResult::TooMany;
            }
            ProxyReply::NotFound => continue,
            ProxyReply::TooLarge | ProxyReply::Failed => {
                errored = true;
                if proxy.fall_through == FallThrough::OnAnyError {
                    continue;
                }
                break;
            }
        }
    }

    // A refusal outranks an error: both end the lookup, and the refusal is
    // what says why listing lists nothing.
    if too_many {
        ProxyListResult::TooMany
    } else if errored {
        ProxyListResult::Error
    } else {
        ProxyListResult::NotFound
    }
}

async fn query_proxy_latest(proxies: &[GoProxy], encoded_path: &str) -> ProxyVersionInfoResult {
    query_proxy_version_metadata(proxies, &format!("{encoded_path}/@latest")).await
}

async fn query_proxy_version_metadata(
    proxies: &[GoProxy],
    endpoint: &str,
) -> ProxyVersionInfoResult {
    let mut too_large = false;
    // As in `query_proxy_list`, an error `|` moved past is not a clean miss.
    let mut errored = false;
    for proxy in proxies {
        match proxy_get(proxy, endpoint, GO_PROXY_VERSION_INFO_MAX_BYTES).await {
            ProxyReply::Body(body) => {
                match serde_json::from_str::<GoModuleVersionMetadata>(&body) {
                    Ok(info) => return ProxyVersionInfoResult::Found(info),
                    // Like an error, an answer that does not parse keeps an
                    // earlier proxy's oversized one, which `go list` would read.
                    Err(_) if too_large => return ProxyVersionInfoResult::TooLarge,
                    Err(_) => return ProxyVersionInfoResult::Error,
                }
            }
            ProxyReply::NotFound => continue,
            reply => {
                if matches!(reply, ProxyReply::TooLarge) {
                    too_large = true;
                } else {
                    errored = true;
                }
                if proxy.fall_through == FallThrough::OnAnyError {
                    continue;
                }
                break;
            }
        }
    }
    // An oversized answer, here or from an earlier proxy, is kept through a
    // later error, as the version list keeps a refusal.
    if too_large {
        ProxyVersionInfoResult::TooLarge
    } else if errored {
        ProxyVersionInfoResult::Error
    } else {
        ProxyVersionInfoResult::NotFound
    }
}

/// The settings that decide where Go fetches a module from.
const GO_ROUTING_SETTINGS: &[&str] = &["GOPROXY", "GOPRIVATE", "GONOPROXY"];

/// How long `go env` may take to report the [`GO_ROUTING_SETTINGS`]. It reads
/// a few files and answers in milliseconds; past this, the settings are taken
/// as unknown rather than holding up the lookup, or a read of cached versions,
/// that needs them.
const GO_ENV_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// What `go env -json` says the [`GO_ROUTING_SETTINGS`] are for `go` run with
/// `env`, or `None` when it cannot say within `deadline`. Answers are kept for
/// the process, by `go` and the environment it is given.
///
/// Go reads each setting from the environment, then from the file
/// `go env -w` writes (`GOENV`, by default `go/env` in the user's config
/// directory), then from `$GOROOT/go.env`, which a distribution may change.
/// Asking the same `go` that mise runs follows all three, as only Go can.
/// `go` is found as [`go_list`] finds it, in the absolute PATH entries alone.
async fn effective_go_routing(
    go: &OsStr,
    env: &BTreeMap<String, String>,
    deadline: std::time::Duration,
) -> Option<BTreeMap<String, String>> {
    type Answers = HashMap<String, Option<BTreeMap<String, String>>>;
    static ANSWERS: std::sync::LazyLock<std::sync::Mutex<Answers>> =
        std::sync::LazyLock::new(Default::default);
    let key = hash_to_str(&(go, env));
    if let Some(answer) = ANSWERS.lock().ok().and_then(|a| a.get(&key).cloned()) {
        return answer;
    }
    let mut go_env = env.clone();
    go_env.insert("GOTOOLCHAIN".to_string(), "local".to_string());
    go_env.insert("GOWORK".to_string(), "off".to_string());
    let args: Vec<&str> = ["env", "-json"]
        .into_iter()
        .chain(GO_ROUTING_SETTINGS.iter().copied())
        .collect();
    // `go` is killed when its call is dropped at the deadline.
    let answer = match tokio::time::timeout(deadline, go_list(go, &args, &go_env)).await {
        Ok(Ok(json)) => parse_go_routing(&json),
        Ok(Err(err)) => {
            debug!("go env could not report the module routing settings: {err:#}");
            None
        }
        Err(_) => {
            debug!("go env did not report the module routing settings within {deadline:?}");
            None
        }
    };
    if let Ok(mut answers) = ANSWERS.lock() {
        answers.insert(key, answer.clone());
    }
    answer
}

/// The patterns of the modules that Go, run with `env` on top of the process
/// environment without `removed`, does not ask the public proxy about. One for
/// every module when it uses another proxy, which can serve private modules
/// that no pattern names. None when it cannot say.
pub async fn private_modules(
    env: &BTreeMap<String, String>,
    removed: &BTreeSet<String>,
) -> Option<Vec<String>> {
    // Go is asked in this environment alone, so what the shell sets has to be
    // in it.
    let env = crate::backend::npm_registry::process_env_with(env.clone(), removed)
        .into_iter()
        .collect();
    let routing = effective_go_routing(OsStr::new("go"), &env, GO_ENV_DEADLINE).await?;
    if routing.get("GOPROXY")? != DEFAULT_GOPROXY {
        return Some(vec!["*".into()]);
    }
    let patterns = ["GOPRIVATE", "GONOPROXY"]
        .iter()
        .filter_map(|key| routing.get(*key));
    Some(
        patterns
            .flat_map(|patterns| patterns.split(','))
            .map(|pattern| pattern.trim().trim_end_matches('/').to_string())
            .filter(|pattern| !pattern.is_empty())
            .collect(),
    )
}

/// The [`GO_ROUTING_SETTINGS`] from `go env -json` output, or `None` unless it
/// names every one of them.
fn parse_go_routing(json: &str) -> Option<BTreeMap<String, String>> {
    let mut values: BTreeMap<String, String> = serde_json::from_str(json).ok()?;
    GO_ROUTING_SETTINGS
        .iter()
        .map(|key| Some((key.to_string(), values.remove(*key)?)))
        .collect()
}

/// The routing settings as the user has them: mise's environment with what
/// `go env` reported, or mise's environment alone when it could not say.
///
/// These choose the version cache entry and whether the versions host lists
/// the tool. Without Go's answer, [`apply_go_routing`] also keeps the lookup
/// itself off `direct`, but that guard is not a source of the user's: the
/// default routing stays the default, served by the versions host.
fn user_go_routing(
    mut env: BTreeMap<String, String>,
    routing: Option<BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    env.extend(routing.unwrap_or_default());
    env
}

/// Put Go's own routing settings into `env`. Without them (`None`), mise cannot
/// tell whether a saved setting keeps Go off `direct`, so every `direct` entry
/// is dropped from GOPROXY: listing still asks the proxies, all of them and in
/// their order, and nothing is fetched from version control that Go might not
/// have fetched. A chain of nothing but `direct` becomes `off`.
fn apply_go_routing(env: &mut BTreeMap<String, String>, routing: Option<BTreeMap<String, String>>) {
    match routing {
        Some(routing) => env.extend(routing),
        None => {
            let goproxy = env
                .get("GOPROXY")
                .filter(|s| !s.is_empty())
                .map(String::as_str)
                .unwrap_or(DEFAULT_GOPROXY);
            let goproxy = goproxy_without_direct(goproxy);
            env.insert("GOPROXY".to_string(), goproxy);
        }
    }
}

/// `goproxy` with its `direct` entries left out. `off` would end the chain
/// there, so it would drop the proxies after it too.
///
/// Each separator says how Go moves on from the entry before it (`,` past a
/// 404 or 410, `|` past any error), so a kept entry keeps its own, and the
/// last kept entry none.
fn goproxy_without_direct(goproxy: &str) -> String {
    let kept: Vec<(&str, &str)> = goproxy
        .split_inclusive([',', '|'])
        .map(|entry| match entry.strip_suffix([',', '|']) {
            Some(name) => (name, &entry[name.len()..]),
            None => (entry, ""),
        })
        .filter(|(name, _)| name.trim() != "direct")
        .collect();
    if kept.iter().all(|(name, _)| name.trim().is_empty()) {
        return "off".to_string();
    }
    let mut chain = String::new();
    for (i, (name, sep)) in kept.iter().enumerate() {
        chain.push_str(name);
        if i + 1 < kept.len() {
            chain.push_str(sep);
        }
    }
    chain
}

/// Parse the effective GOPROXY setting into ordered proxy endpoints.
fn parse_goproxy(goproxy: Option<&str>) -> Vec<GoProxy> {
    // Treat unset or empty GOPROXY as the default, matching `go env GOPROXY`.
    let goproxy = goproxy.filter(|s| !s.is_empty()).unwrap_or(DEFAULT_GOPROXY);
    parse_goproxy_value(goproxy)
}

/// Return whether Go should handle module routing instead of mise's proxy client.
///
/// If private-module routing is configured, delegating all discovery to Go is
/// deliberately conservative: Go applies its own patterns and independently
/// honors GOPROXY, GONOPROXY, GOPRIVATE, GONOSUMDB, and GOSUMDB.
fn go_native_resolution_enabled(env: &BTreeMap<String, String>) -> bool {
    ["GOPRIVATE", "GONOPROXY"]
        .iter()
        .any(|key| env.get(*key).is_some_and(|value| !value.is_empty()))
}

/// Return whether Go can reach a module some way mise's proxy client does not:
/// straight from its source, through a `direct` GOPROXY entry, or through the
/// private-module routing that [`go_native_resolution_enabled`] leaves to Go.
///
/// Only then does handing a lookup the proxies did not answer to `go list`
/// reach anything new. mise reads every other entry itself, with a limit on
/// each answer's size, and `go list` is given none of them (see
/// [`restrict_go_list_routes`]).
fn go_has_native_route(env: &BTreeMap<String, String>) -> bool {
    go_native_resolution_enabled(env)
        || goproxy_reaches_direct(env.get("GOPROXY").map(String::as_str))
}

/// Whether the effective GOPROXY has a `direct` entry before any `off`.
fn goproxy_reaches_direct(goproxy: Option<&str>) -> bool {
    let goproxy = goproxy.filter(|s| !s.is_empty()).unwrap_or(DEFAULT_GOPROXY);
    for entry in goproxy.split([',', '|']).map(str::trim) {
        match entry {
            "direct" => return true,
            "off" => return false,
            _ => {}
        }
    }
    false
}

/// Leave `go list` only the route mise cannot take itself.
///
/// mise asks every HTTP proxy and `file://` cache in GOPROXY with a limit on
/// each answer, and `go list` runs only for what they cleanly did not serve,
/// so it gets `GOPROXY=direct` when the chain reaches `direct` and `off`
/// otherwise. It never reads a proxy's answer itself, which it would do with
/// no limit on its size. Private-module routing is left alone: mise asks no
/// proxy then, and Go applies GOPRIVATE and GONOPROXY to the whole chain.
fn restrict_go_list_routes(env: &mut BTreeMap<String, String>) {
    if go_native_resolution_enabled(env) {
        return;
    }
    let route = if goproxy_reaches_direct(env.get("GOPROXY").map(String::as_str)) {
        "direct"
    } else {
        "off"
    };
    env.insert("GOPROXY".to_string(), route.to_string());
}

/// A `file://` GOPROXY entry: a module cache on disk, which mise reads
/// itself (see [`file_proxy_get`]).
fn is_file_goproxy(entry: &str) -> bool {
    entry
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file://"))
}

/// Digest the effective Go module-routing settings for version-cache isolation,
/// or `None` for the default routing, which the shared versions host lists.
fn go_routing_cache_context(env: &BTreeMap<String, String>) -> Option<String> {
    let goproxy = env
        .get("GOPROXY")
        .filter(|value| !value.is_empty())
        .map(String::as_str)
        .unwrap_or(DEFAULT_GOPROXY);
    let goprivate = env.get("GOPRIVATE").map(String::as_str).unwrap_or_default();
    // Go uses GOPRIVATE as GONOPROXY's default when GONOPROXY is unset or empty.
    let gonoproxy = env
        .get("GONOPROXY")
        .filter(|value| !value.is_empty())
        .map(String::as_str)
        .unwrap_or(goprivate);
    if goproxy == DEFAULT_GOPROXY && goprivate.is_empty() && gonoproxy.is_empty() {
        return None;
    }
    Some(hash_to_str(&(goproxy, goprivate, gonoproxy)))
}

/// Parse GOPROXY value per https://go.dev/ref/mod#goproxy-protocol:
/// - Comma after a URL: fall through to next entry only on 404/410.
/// - Pipe after a URL: fall through to next entry on any error.
fn parse_goproxy_value(goproxy: &str) -> Vec<GoProxy> {
    let mut proxies = Vec::new();
    let mut rest = goproxy;
    while !rest.is_empty() {
        let (entry, separator) = match rest.find([',', '|']) {
            Some(pos) => {
                let sep = rest.as_bytes()[pos];
                let entry = &rest[..pos];
                rest = &rest[pos + 1..];
                (entry, Some(sep))
            }
            None => {
                let entry = rest;
                rest = "";
                (entry, None)
            }
        };
        let entry = entry.trim();
        match entry {
            "" | "direct" => continue,
            "off" => break,
            url => {
                proxies.push(GoProxy {
                    url: url.trim_end_matches('/').to_string(),
                    fall_through: if separator == Some(b'|') {
                        FallThrough::OnAnyError
                    } else {
                        FallThrough::OnNotFound
                    },
                });
            }
        }
    }
    proxies
}

/// Encode a version per https://go.dev/ref/mod#goproxy-protocol, as Go's
/// `module.EscapeVersion` does: capitals are escaped the same way as in a
/// module path, so `v1.0.0-RC1` is `v1.0.0-!r!c1` in a proxy URL and in a
/// module cache, where a case-insensitive file system could not tell it from
/// `v1.0.0-rc1` otherwise.
fn encode_module_version(version: &str) -> String {
    encode_module_path(version)
}

/// Encode a module path per https://go.dev/ref/mod#goproxy-protocol
fn encode_module_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for c in path.chars() {
        if c.is_ascii_uppercase() {
            encoded.push('!');
            encoded.push(c.to_ascii_lowercase());
        } else {
            encoded.push(c);
        }
    }
    encoded
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct GoModInfo {
    #[serde(default)]
    versions: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct GoModuleVersionMetadata {
    version: String,
    #[serde(default)]
    time: Option<String>,
}

fn version_info_from_metadata(info: GoModuleVersionMetadata) -> VersionInfo {
    VersionInfo {
        version: info.version.trim_start_matches('v').to_string(),
        created_at: info.time,
        ..Default::default()
    }
}

/// Return whether a Go module version is a stable release rather than a pre-release or pseudo-version.
fn is_stable_go_version(version: &str) -> bool {
    versions::SemVer::new(version.trim_start_matches('v'))
        .is_some_and(|version| version.pre_rel.is_none())
}

async fn fetch_proxy_version_infos(
    proxies: &[GoProxy],
    path: &str,
    versions: &[String],
) -> Vec<VersionInfo> {
    let encoded = Arc::new(encode_module_path(path));
    let proxies = Arc::new(proxies.to_vec());
    let sem = Arc::new(Semaphore::new(GO_PROXY_VERSION_INFO_CONCURRENCY));
    let mut join_set = tokio::task::JoinSet::new();

    let (_, newest) = split_for_metadata(versions, GO_PROXY_VERSION_METADATA_LIMIT);
    for version in newest {
        let proxies = proxies.clone();
        let encoded = encoded.clone();
        let sem = sem.clone();
        let version = version.clone();
        join_set.spawn(mise_util::untrusted_hosts::inherit_trusted_scope(
            async move {
                let _permit = sem.acquire_owned().await.expect("semaphore closed");
                let endpoint = format!("{encoded}/@v/{}.info", encode_module_version(&version));
                let info = query_proxy_version_metadata(proxies.as_slice(), &endpoint).await;
                (version, info)
            },
        ));
    }

    let mut times = BTreeMap::new();
    while let Some(result) = join_set.join_next().await {
        match result {
            Ok((version, ProxyVersionInfoResult::Found(info))) => {
                times.insert(version, info.time);
            }
            Ok((
                version,
                ProxyVersionInfoResult::NotFound
                | ProxyVersionInfoResult::Error
                | ProxyVersionInfoResult::TooLarge,
            )) => {
                times.insert(version, None);
            }
            Err(e) => warn!("proxy version info task panicked: {e}"),
        }
    }

    versions
        .iter()
        .map(|version| VersionInfo {
            version: version.trim_start_matches('v').to_string(),
            created_at: times.get(version).cloned().flatten(),
            ..Default::default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toolset::ToolVersionOptions;

    #[cfg(unix)]
    #[test]
    fn go_list_program_comes_from_absolute_path_entries() {
        use std::os::unix::fs::PermissionsExt;

        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        let abs = |dir: &str| cwd.join(dir).to_string_lossy().into_owned();
        let env_with = |path: &str| BTreeMap::from([("PATH".to_string(), path.to_string())]);
        let try_resolve = |program: &str, path: &str| {
            go_program(OsStr::new(program), &env_with(path)).map(std::path::PathBuf::from)
        };
        let resolve = |program: &str, path: &str| try_resolve(program, path).unwrap();
        // Each `go` prints its mode and the PATH it was given.
        let script = |dir: &str, mode: u32| {
            let dir = cwd.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let go = dir.join("go");
            std::fs::write(&go, format!("#!/bin/sh\necho \"{mode:o} $PATH\"\n")).unwrap();
            std::fs::set_permissions(&go, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        script("denied", 0o011);
        script("sdk/go/bin", 0o755);

        // An absolute path is kept.
        assert_eq!(
            resolve("/usr/bin/go", "sdk/go/bin"),
            std::path::PathBuf::from("/usr/bin/go")
        );
        // A bare name is looked up in the absolute entries, the way execvp
        // would, past a `go` this user may not execute (like one on a
        // `noexec` mount). Only its owner's execute bit is clear, which stops
        // the owner but not root.
        let path = if nix::unistd::geteuid().is_root() {
            format!("{}:/nonexistent", abs("sdk/go/bin"))
        } else {
            format!("{}:{}:/nonexistent", abs("denied"), abs("sdk/go/bin"))
        };
        let program = resolve("go", &path);
        assert_eq!(program, cwd.join("sdk/go/bin/go"));
        // A `go` reached only through a relative or empty entry, a directory
        // of the checkout mise runs in, is never run, and neither is a bare
        // `go` left for the OS to look up.
        for path in ["sdk/go/bin", "sdk/go/bin:/nonexistent", ":/nonexistent"] {
            let err = try_resolve("go", path).unwrap_err().to_string();
            assert!(err.contains("not found in an absolute PATH entry"), "{err}");
        }
        assert!(go_program(OsStr::new("go"), &BTreeMap::new()).is_err());

        // What `go` starts searches only the absolute entries: the relative
        // ones, and the empty one POSIX reads as the current directory, would
        // name directories in the checkout mise was started in.
        let search = |path: &str| {
            let env = env_with(path);
            let (key, search) = absolute_search_path(&env).unwrap();
            assert_eq!(key, "PATH");
            search
        };
        assert_eq!(
            std::env::split_paths(&search("/usr/bin:sdk/go/bin::/opt/go/bin")).collect::<Vec<_>>(),
            [
                std::path::PathBuf::from("/usr/bin"),
                std::path::PathBuf::from("/opt/go/bin"),
            ]
        );
        assert_eq!(search("sdk/go/bin:."), "");
        assert_eq!(absolute_search_path(&BTreeMap::new()), None);

        // Spawned from another directory with that PATH, the `go` found here
        // runs, and sees no relative entry.
        let elsewhere = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(program)
            .env_clear()
            .env("PATH", search("/usr/bin:sdk/go/bin::"))
            .current_dir(elsewhere.path())
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "755 /usr/bin"
        );
    }

    /// A `go` at a relative path names a file of the checkout mise runs in,
    /// on every platform: the lookup takes the bare name instead, which only
    /// absolute PATH entries can answer, and `go_list` never runs it.
    #[test]
    fn a_relative_go_is_never_run() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let env = BTreeMap::from([("PATH".to_string(), bin.to_string_lossy().into_owned())]);
        for found in ["bin/go", "./go", "../checkout/bin/go"] {
            assert_eq!(lookup_go_program(found.into()), "go", "{found}");
            let err = go_program(OsStr::new(found), &env).unwrap_err().to_string();
            assert!(err.contains("not an absolute path"), "{err}");
        }
        // An absolute path and a bare name pass through.
        let absolute = bin.join("go").into_os_string();
        assert_eq!(lookup_go_program(absolute.clone()), absolute);
        assert_eq!(go_program(&absolute, &env).unwrap(), absolute);
        assert_eq!(lookup_go_program("go".into()), "go");
        assert!(is_bare_program_name(std::path::Path::new("go")));
        assert!(!is_bare_program_name(std::path::Path::new("")));
    }

    #[cfg(windows)]
    #[test]
    fn go_list_program_is_one_windows_can_spawn() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        for (dir, name) in [("scripts", "go.ps1"), ("sdk", "go.exe")] {
            std::fs::create_dir_all(cwd.join(dir)).unwrap();
            std::fs::write(cwd.join(dir).join(name), "").unwrap();
        }
        let abs = |dir: &str| cwd.join(dir).to_string_lossy().into_owned();
        let env = BTreeMap::from([(
            "Path".to_string(),
            format!("{};{}", abs("scripts"), abs("sdk")),
        )]);
        assert_eq!(
            std::path::PathBuf::from(go_program(OsStr::new("go"), &env).unwrap()),
            cwd.join("sdk").join("go.exe")
        );
        // Only absolute entries are searched.
        let env = BTreeMap::from([("Path".to_string(), "scripts;sdk".to_string())]);
        assert!(go_program(OsStr::new("go"), &env).is_err());
        // What `spawn_program` finds through a relative entry of the PATH mise
        // was started with is a checkout's file: the lookup drops it for the
        // bare name, and `go_list` refuses it outright.
        let env = BTreeMap::from([("Path".to_string(), abs("sdk"))]);
        for found in [r"bin\go.exe", r".\go.exe", r"C:go.exe", r"\go.exe"] {
            assert_eq!(lookup_go_program(found.into()), "go", "{found}");
            assert!(go_program(OsStr::new(found), &env).is_err(), "{found}");
        }
        // The toolset's `go`, at an absolute path, is kept.
        let toolset_go = cwd.join("sdk").join("go.exe").into_os_string();
        assert_eq!(lookup_go_program(toolset_go.clone()), toolset_go);
        assert_eq!(lookup_go_program("go.exe".into()), "go.exe");
        // The PATH `go` is given keeps its name and only its absolute entries.
        let env = BTreeMap::from([("Path".to_string(), r"scripts;C:\Go\bin;;sdk".to_string())]);
        let (key, search) = absolute_search_path(&env).unwrap();
        assert_eq!(key, "Path");
        assert_eq!(search, r"C:\Go\bin");
    }

    #[test]
    fn go_install_versions_only_retry_explicit_unprefixed_semver() {
        assert_eq!(
            go_install_versions("0.23.0", "latest"),
            ("v0.23.0".to_string(), None)
        );
        assert_eq!(
            go_install_versions("0.23.0", "0.23.0"),
            ("v0.23.0".to_string(), Some("0.23.0".to_string()))
        );
        assert_eq!(
            go_install_versions("0.23.0", "v0.23.0"),
            ("v0.23.0".to_string(), None)
        );
        assert_eq!(
            go_install_versions("v0.23.0", "v0.23.0"),
            ("v0.23.0".to_string(), None)
        );
        assert_eq!(
            go_install_versions("main", "main"),
            ("main".to_string(), None)
        );
    }

    #[test]
    fn transient_go_network_failures_are_recognized() {
        assert!(is_transient_go_network_failure(
            "go: x@v2.8.0: reading https://sum.golang.org/tile/8/0/x276/526: stream error: stream ID 59; INTERNAL_ERROR; received from peer"
        ));
        assert!(is_transient_go_network_failure(
            "dial tcp 1.2.3.4:443: i/o timeout"
        ));
        assert!(is_transient_go_network_failure(
            "reading https://proxy.golang.org/x/@v/list: 503 Service Unavailable"
        ));
        assert!(is_transient_go_network_failure(
            "go: x@v1.0.0: Get \"https://proxy.golang.org/x/@v/v1.0.0.info\": EOF"
        ));
        assert!(is_transient_go_network_failure(
            "reading https://sum.golang.org/latest: 500 Internal Server Error"
        ));
        assert!(!is_transient_go_network_failure(
            "./main.go:9:1: syntax error: unexpected EOF, expected }"
        ));
        assert!(!is_transient_go_network_failure(
            "go: x@2.8.0: unknown revision 2.8.0"
        ));
        assert!(!is_transient_go_network_failure(
            "dial tcp: lookup proxy.golang.org: no such host, connection refused"
        ));
        assert!(!is_transient_go_network_failure(""));
    }

    #[test]
    fn only_a_missing_go_version_allows_the_unprefixed_retry() {
        const TOOL: &str = "example.com/tool";
        // (stderr, package, version asked for, whether that version is missing)
        let cases: &[(&str, &str, &str, bool)] = &[
            (
                "go: example.com/tool@v1.2.3: example.com/tool@v1.2.3: invalid version: unknown revision v1.2.3",
                TOOL,
                "v1.2.3",
                true,
            ),
            (
                "go: example.com/tool@v1.2.3: reading https://proxy.golang.org/example.com/tool/@v/v1.2.3.info: 404 Not Found\n\tserver response: not found: example.com/tool@v1.2.3: invalid version: unknown revision v1.2.3",
                TOOL,
                "v1.2.3",
                true,
            ),
            (
                "go: example.com/tool@v1.2.3: reading https://goproxy.example.com/example.com/tool/@v/v1.2.3.info: 410 Gone",
                TOOL,
                "v1.2.3",
                true,
            ),
            (
                "go: example.com/tool@v1.2.3: reading https://goproxy.example.com/example.com/tool/@v/v1.2.3.info: 404 ",
                TOOL,
                "v1.2.3",
                true,
            ),
            // The module is the package path or a leading part of it.
            (
                "go: example.com/tool/cmd/x@v1.2.3: example.com/tool/cmd/x@v1.2.3: reading https://proxy.golang.org/example.com/tool/cmd/x/@v/v1.2.3.info: 404 Not Found\n\tserver response: not found: example.com/tool/cmd/x@v1.2.3: invalid version: unknown revision cmd/x/v1.2.3",
                "example.com/tool/cmd/x",
                "v1.2.3",
                true,
            ),
            (
                "go: example.com/tool/cmd/x@v1.2.3: example.com/tool@v1.2.3: reading https://proxy.golang.org/example.com/tool/@v/v1.2.3.info: 404 Not Found",
                "example.com/tool/cmd/x",
                "v1.2.3",
                true,
            ),
            // Version control names the revision of a module in a subdirectory
            // of its repository with that directory, without a major version
            // suffix.
            (
                "go: example.com/tool/sub@v1.2.3: example.com/tool/sub@v1.2.3: invalid version: unknown revision sub/v1.2.3",
                "example.com/tool/sub",
                "v1.2.3",
                true,
            ),
            (
                "go: example.com/tool/deep/cmd/x/v2@v2.0.0: example.com/tool/deep/cmd/x/v2@v2.0.0: invalid version: unknown revision deep/cmd/x/v2.0.0",
                "example.com/tool/deep/cmd/x/v2",
                "v2.0.0",
                true,
            ),
            // Only v2 and up is a major version suffix: `v1` and `v0` are
            // directories of the repository.
            (
                "go: example.com/tool/v1@v1.2.3: example.com/tool/v1@v1.2.3: invalid version: unknown revision v1/v1.2.3",
                "example.com/tool/v1",
                "v1.2.3",
                true,
            ),
            (
                "go: example.com/tool/v0@v0.2.3: example.com/tool/v0@v0.2.3: invalid version: unknown revision v0/v0.2.3",
                "example.com/tool/v0",
                "v0.2.3",
                true,
            ),
            (
                "go: example.com/tool/v1@v1.2.3: example.com/tool/v1@v1.2.3: invalid version: unknown revision tool/v1.2.3",
                "example.com/tool/v1",
                "v1.2.3",
                false,
            ),
            // A directory the module path does not end in is another module.
            (
                "go: example.com/tool/sub@v1.2.3: example.com/tool/sub@v1.2.3: invalid version: unknown revision other/v1.2.3",
                "example.com/tool/sub",
                "v1.2.3",
                false,
            ),
            (
                "go: example.com/tool/sub@v1.2.3: example.com/tool/sub@v1.2.3: invalid version: unknown revision /v1.2.3",
                "example.com/tool/sub",
                "v1.2.3",
                false,
            ),
            // Module proxies spell an upper-case letter as `!` and the letter.
            (
                "go: github.com/Example/tool@v1.2.3: reading https://proxy.golang.org/github.com/!example/tool/@v/v1.2.3.info: 404 Not Found",
                "github.com/Example/tool",
                "v1.2.3",
                true,
            ),
            // The unprefixed version can be missing as well.
            (
                "go: example.com/tool@1.2.3: example.com/tool@1.2.3: invalid version: unknown revision 1.2.3",
                TOOL,
                "1.2.3",
                true,
            ),
            // Go found the version and refused the download.
            (
                "go: example.com/tool@v1.2.3: example.com/tool@v1.2.3: verifying module: checksum mismatch\n\tdownloaded: h1:aaaa\n\tsum.golang.org: h1:bbbb\n\nSECURITY ERROR\nThis download does NOT match the one reported by the checksum server.",
                TOOL,
                "v1.2.3",
                false,
            ),
            (
                "go: example.com/tool@v1.2.3: verifying module: example.com/tool@v1.2.3: reading https://sum.golang.org/lookup/example.com/tool@v1.2.3: 404 Not Found\n\tserver response: not found: example.com/tool@v1.2.3: invalid version: unknown revision v1.2.3",
                TOOL,
                "v1.2.3",
                false,
            ),
            // A dependency that is missing, even at the same version number,
            // says nothing about the version asked for.
            (
                "go: example.com/tool@v1.2.3 requires\n\texample.com/dep@v0.4.0: invalid version: unknown revision v0.4.0",
                TOOL,
                "v1.2.3",
                false,
            ),
            (
                "go: example.com/tool@v1.2.3 requires\n\texample.com/dep@v1.2.3: invalid version: unknown revision v1.2.3",
                TOOL,
                "v1.2.3",
                false,
            ),
            (
                "go: example.com/tool@v1.2.3 requires\n\texample.com/dep@v1.2.3: reading https://proxy.golang.org/example.com/dep/@v/v1.2.3.info: 404 Not Found",
                TOOL,
                "v1.2.3",
                false,
            ),
            (
                "go: example.com/tool@v1.2.3 requires\n\texample.com/tool-extras@v1.2.3: reading https://proxy.golang.org/example.com/tool-extras/@v/v1.2.3.info: 404 Not Found",
                TOOL,
                "v1.2.3",
                false,
            ),
            // A parent module the tool requires at the same version is a
            // dependency too, though its path leads the package path.
            (
                "go: example.com/tool/cmd/x@v1.2.3 requires\n\texample.com/tool@v1.2.3: invalid version: unknown revision v1.2.3",
                "example.com/tool/cmd/x",
                "v1.2.3",
                false,
            ),
            (
                "go: example.com/tool/cmd/x@v1.2.3 requires\n\texample.com/tool@v1.2.3: reading https://proxy.golang.org/example.com/tool/@v/v1.2.3.info: 404 Not Found\n\tserver response: not found: example.com/tool@v1.2.3: invalid version: unknown revision v1.2.3",
                "example.com/tool/cmd/x",
                "v1.2.3",
                false,
            ),
            // A module whose path only ends in the module path is another
            // module, in the token and in the proxy URL.
            (
                "go: example.com/tool@v1.2.3 requires\n\tnotexample.com/tool@v1.2.3: invalid version: unknown revision v1.2.3",
                TOOL,
                "v1.2.3",
                false,
            ),
            (
                "go: example.com/tool@v1.2.3 requires\n\tgithub.com/foo/example.com/tool@v1.2.3: reading https://proxy.golang.org/github.com/foo/example.com/tool/@v/v1.2.3.info: 404 Not Found",
                TOOL,
                "v1.2.3",
                false,
            ),
            // A proxy answer for another module or with another status.
            (
                "go: example.com/tool@v1.2.3: example.com/tool@v1.2.3: reading https://proxy.golang.org/example.com/dep/@v/v1.2.3.info: 404 Not Found",
                TOOL,
                "v1.2.3",
                false,
            ),
            (
                "go: example.com/tool@v1.2.3: example.com/tool@v1.2.3: reading https://proxy.golang.org/example.com/tool/@v/v1.2.3.info: 4040 Unknown",
                TOOL,
                "v1.2.3",
                false,
            ),
            // Another version of the module, such as the one a retry asked for.
            (
                "go: example.com/tool@v1.2.3: example.com/tool@v1.2.4: invalid version: unknown revision v1.2.4",
                TOOL,
                "v1.2.3",
                false,
            ),
            // Neither a build failure nor a missing package is a missing version.
            (
                "./main.go:9:1: syntax error: unexpected EOF, expected }",
                TOOL,
                "v1.2.3",
                false,
            ),
            (
                "go: example.com/tool/cmd/x@v1.2.3: module example.com/tool@v1.2.3 found, but does not contain package example.com/tool/cmd/x",
                "example.com/tool/cmd/x",
                "v1.2.3",
                false,
            ),
            ("", TOOL, "v1.2.3", false),
        ];
        for (stderr, package, version, missing) in cases {
            assert_eq!(
                is_missing_go_version(stderr, package, version),
                *missing,
                "{package}@{version}: {stderr}"
            );
        }
    }

    #[test]
    fn go_install_retry_reports_original_error_first() {
        let error = go_install_retry_error(err!("original failure"), err!("retry failure"));
        let message = format!("{error:#}");
        assert!(message.starts_with("original failure"));
        assert!(message.contains("retry failure"));
    }

    #[tokio::test]
    async fn exact_semver_versions_resolve_without_remote_discovery() {
        let config = Config::get().await.unwrap();
        let backend = GoBackend::from_arg("go:github.com/example/tool".into());

        assert_eq!(
            backend
                .resolve_exact_version(&config, "1.2.3")
                .await
                .unwrap()
                .as_deref(),
            Some("1.2.3")
        );
        // "v" prefixes are normalized away, matching how versions are listed.
        assert_eq!(
            backend
                .resolve_exact_version(&config, "v1.2.3")
                .await
                .unwrap()
                .as_deref(),
            Some("1.2.3")
        );
    }

    #[tokio::test]
    async fn fuzzy_versions_require_remote_discovery() {
        let config = Config::get().await.unwrap();
        let backend = GoBackend::from_arg("go:github.com/example/tool".into());

        for version in ["latest", "1", "1.2", "^1.2.3", "main"] {
            assert_eq!(
                backend
                    .resolve_exact_version(&config, version)
                    .await
                    .unwrap(),
                None,
                "{version} should use remote discovery"
            );
        }
    }

    #[test]
    fn go_options_reads_tags() {
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "tags".to_string(),
            toml::Value::String("sqlite,fts5".to_string()),
        );

        assert_eq!(GoOptions::new(&opts).tags().as_deref(), Some("sqlite,fts5"));
        assert_eq!(
            GoOptions::new(&opts).lockfile_options(),
            BTreeMap::from([("tags".to_string(), "sqlite,fts5".to_string())])
        );
    }

    #[test]
    fn go_options_accepts_array_tags() {
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "tags".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("sqlite".to_string()),
                toml::Value::Integer(1),
                toml::Value::String("fts5".to_string()),
            ]),
        );

        assert_eq!(GoOptions::new(&opts).tags().as_deref(), Some("sqlite,fts5"));
        assert_eq!(
            GoOptions::new(&opts).lockfile_options(),
            BTreeMap::from([("tags".to_string(), "sqlite,fts5".to_string())])
        );
    }

    #[test]
    fn go_options_no_tags() {
        let opts = ToolVersionOptions::default();

        assert_eq!(GoOptions::new(&opts).tags(), None);
        assert_eq!(GoOptions::new(&opts).lockfile_options(), BTreeMap::new());
    }

    #[test]
    fn parse_go_mod_info_without_versions() {
        let raw = r#"{"Path":"github.com/go-kratos/kratos/cmd/kratos/v2"}"#;
        let info: GoModInfo = serde_json::from_str(raw).unwrap();
        assert!(info.versions.is_empty());
    }

    #[test]
    fn parse_go_mod_info_with_versions() {
        let raw = r#"{"Path":"example.com/mod","Versions":["v1.0.0","v1.1.0"]}"#;
        let info: GoModInfo = serde_json::from_str(raw).unwrap();
        assert_eq!(info.versions, vec!["v1.0.0", "v1.1.0"]);
    }

    #[test]
    fn parse_go_module_version_metadata() {
        let raw = r#"{"Version":"v1.2.3","Time":"2026-04-08T12:56:30Z"}"#;
        let info: GoModuleVersionMetadata = serde_json::from_str(raw).unwrap();
        assert_eq!(info.version, "v1.2.3");
        assert_eq!(info.time, Some("2026-04-08T12:56:30Z".to_string()));
    }

    #[tokio::test]
    async fn proxy_version_metadata_refuses_an_oversized_answer() {
        // Still valid JSON: the padding sits inside the date, which is kept.
        let oversized = format!(
            r#"{{"Version":"v1.0.1","Time":"2026-04-08T12:56:30Z{}"}}"#,
            " ".repeat(GO_PROXY_VERSION_INFO_MAX_BYTES)
        );
        let mut server = mockito::Server::new_async().await;
        let small = server
            .mock("GET", "/example.com/tool/@v/v1.0.0.info")
            .with_status(200)
            .with_body(r#"{"Version":"v1.0.0","Time":"2026-04-08T12:56:30Z"}"#)
            .create_async()
            .await;
        let large = server
            .mock("GET", "/example.com/tool/@v/v1.0.1.info")
            .with_status(200)
            .with_body(oversized)
            .create_async()
            .await;
        let proxies = parse_goproxy_value(&server.url());

        let found = query_proxy_version_metadata(&proxies, "example.com/tool/@v/v1.0.0.info").await;
        assert!(matches!(
            found,
            ProxyVersionInfoResult::Found(info)
                if info.time.as_deref() == Some("2026-04-08T12:56:30Z")
        ));
        let refused =
            query_proxy_version_metadata(&proxies, "example.com/tool/@v/v1.0.1.info").await;
        // Kept apart from other failures, so the date stays unknown instead
        // of being asked of `go list`, which has no such limit.
        assert!(matches!(refused, ProxyVersionInfoResult::TooLarge));
        small.assert_async().await;
        large.assert_async().await;
    }

    /// A proxy answering `version`'s `.info` for the nested path
    /// `example.com/tool/cmd/tool` and for its parent `example.com/tool` with
    /// the given status and body. Its `@v/list` fails for every module, and
    /// the returned mock checks that the date lookup never asked for one.
    async fn info_proxy(
        version: &str,
        nested: (usize, &str),
        parent: (usize, &str),
    ) -> (mockito::ServerGuard, mockito::Mock) {
        let mut server = mockito::Server::new_async().await;
        let list = server
            .mock("GET", mockito::Matcher::Regex(r"/@v/list$".to_string()))
            .with_status(500)
            .expect(0)
            .create_async()
            .await;
        for (path, (status, body)) in [
            ("example.com/tool/cmd/tool", nested),
            ("example.com/tool", parent),
        ] {
            server
                .mock("GET", format!("/{path}/@v/{version}.info").as_str())
                .with_status(status)
                .with_body(body)
                .create_async()
                .await;
        }
        (server, list)
    }

    #[tokio::test]
    async fn proxy_release_date_stays_with_the_module_that_answers() {
        let candidates = ["example.com/tool/cmd/tool", "example.com/tool"].map(String::from);
        let info =
            |version: &str, time: &str| format!(r#"{{"Version":"{version}","Time":"{time}"}}"#);

        // The nested module, `example.com/tool/cmd/tool`, has v1.0.0, and so
        // does the module above it, as a release of its own. `go install` takes
        // the nested one, and so does the date, though no list was read.
        let (server, list) = info_proxy(
            "v1.0.0",
            (200, &info("v1.0.0", "2026-07-01T00:00:00Z")),
            (200, &info("v1.0.0", "2020-01-01T00:00:00Z")),
        )
        .await;
        let proxies = parse_goproxy_value(&server.url());
        assert!(matches!(
            proxy_release_date(&proxies, &candidates, "v1.0.0").await,
            ProxyReleaseDate::Found { missed: 0, time: Some(time) } if time == "2026-07-01T00:00:00Z"
        ));
        list.assert_async().await;

        // The nested path has no v2.0.0, so Go goes up to the parent, and so
        // does the date.
        let (server, list) = info_proxy(
            "v2.0.0",
            (404, ""),
            (200, &info("v2.0.0", "2026-05-01T00:00:00Z")),
        )
        .await;
        let proxies = parse_goproxy_value(&server.url());
        assert!(matches!(
            proxy_release_date(&proxies, &candidates, "v2.0.0").await,
            ProxyReleaseDate::Found { missed: 1, time: Some(time) } if time == "2026-05-01T00:00:00Z"
        ));
        list.assert_async().await;

        // A server error on the nested path says nothing about whether it holds
        // the version, so the parent's date is not taken in its place: the date
        // stays unknown, and `go list` is not asked, since it would ask the same
        // proxy with no limit on the answer.
        let (server, list) = info_proxy(
            "v3.0.0",
            (500, ""),
            (200, &info("v3.0.0", "2020-01-01T00:00:00Z")),
        )
        .await;
        let proxies = parse_goproxy_value(&server.url());
        match proxy_release_date(&proxies, &candidates, "v3.0.0").await {
            ProxyReleaseDate::Unknown(err) => {
                assert!(format!("{err:#}").contains("example.com/tool/cmd/tool@v3.0.0"));
            }
            _ => panic!("the nested path's failure should end the lookup"),
        }
        list.assert_async().await;

        // The same holds for an answer refused for its size.
        let oversized = format!(
            r#"{{"Version":"v4.0.0","Time":"2026-04-08T12:56:30Z{}"}}"#,
            " ".repeat(GO_PROXY_VERSION_INFO_MAX_BYTES)
        );
        let (server, list) = info_proxy(
            "v4.0.0",
            (200, &oversized),
            (200, &info("v4.0.0", "2020-01-01T00:00:00Z")),
        )
        .await;
        let proxies = parse_goproxy_value(&server.url());
        match proxy_release_date(&proxies, &candidates, "v4.0.0").await {
            ProxyReleaseDate::Unknown(err) => {
                let message = format!("{err:#}");
                assert!(message.contains("more than 64 KiB"), "{message}");
                assert!(message.contains("example.com/tool/cmd/tool@v4.0.0"));
            }
            _ => panic!("the nested module's refusal should end the lookup"),
        }
        list.assert_async().await;

        // Past a 404 on the nested path, a failure on the parent leaves the date
        // unknown as well.
        let (server, list) = info_proxy("v5.0.0", (404, ""), (500, "")).await;
        let proxies = parse_goproxy_value(&server.url());
        match proxy_release_date(&proxies, &candidates, "v5.0.0").await {
            ProxyReleaseDate::Unknown(err) => {
                assert!(format!("{err:#}").contains("example.com/tool@v5.0.0"));
            }
            _ => panic!("the parent's failure should leave the date unknown"),
        }
        list.assert_async().await;

        // A 404 or 410 on every candidate is a clean miss, which `go list` may
        // follow to `direct`.
        let (server, list) = info_proxy("v6.0.0", (404, ""), (410, "")).await;
        let proxies = parse_goproxy_value(&server.url());
        assert!(matches!(
            proxy_release_date(&proxies, &candidates, "v6.0.0").await,
            ProxyReleaseDate::NotServed
        ));
        list.assert_async().await;
    }

    #[tokio::test]
    async fn an_error_past_a_pipe_is_not_a_clean_miss() {
        // `first|second`: the first proxy fails, so `|` moves on, and the
        // second has nothing. Go reports the failure, not a 404, so neither
        // answer is a miss that `go list` could be sent after.
        let mut server = mockito::Server::new_async().await;
        let mut mocks = vec![];
        for (path, status) in [
            ("/first/example.com/tool/@v/list", 500),
            ("/second/example.com/tool/@v/list", 404),
            ("/first/example.com/tool/@v/v1.0.0.info", 502),
            ("/second/example.com/tool/@v/v1.0.0.info", 410),
        ] {
            mocks.push(
                server
                    .mock("GET", path)
                    .with_status(status)
                    // Server errors are retried.
                    .expect_at_least(1)
                    .create_async()
                    .await,
            );
        }
        let proxies = parse_goproxy_value(&format!("{0}/first|{0}/second", server.url()));
        assert!(matches!(
            query_proxy_list(&proxies, "example.com/tool").await,
            ProxyListResult::Error
        ));
        assert!(matches!(
            query_proxy_version_metadata(&proxies, "example.com/tool/@v/v1.0.0.info").await,
            ProxyVersionInfoResult::Error
        ));
        let candidates = [String::from("example.com/tool")];
        assert!(matches!(
            proxy_release_date(&proxies, &candidates, "v1.0.0").await,
            ProxyReleaseDate::Unknown(_)
        ));
        for mock in mocks {
            mock.assert_async().await;
        }

        // Every proxy answering 404 or 410 is still a clean miss.
        let mut server = mockito::Server::new_async().await;
        let mut mocks = vec![];
        for (path, status) in [
            ("/first/example.com/tool/@v/list", 404),
            ("/second/example.com/tool/@v/list", 410),
        ] {
            mocks.push(
                server
                    .mock("GET", path)
                    .with_status(status)
                    // Server errors are retried.
                    .expect_at_least(1)
                    .create_async()
                    .await,
            );
        }
        let proxies = parse_goproxy_value(&format!("{0}/first|{0}/second", server.url()));
        assert!(matches!(
            query_proxy_list(&proxies, "example.com/tool").await,
            ProxyListResult::NotFound
        ));
        for mock in mocks {
            mock.assert_async().await;
        }
    }

    #[test]
    fn go_list_is_only_a_route_where_go_can_go_past_the_proxies() {
        let env = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        // The default GOPROXY ends in `direct`.
        assert!(go_has_native_route(&env(&[])));
        assert!(go_has_native_route(&env(&[("GOPROXY", "")])));
        assert!(go_has_native_route(&env(&[("GOPROXY", "direct")])));
        assert!(go_has_native_route(&env(&[(
            "GOPROXY",
            "https://a.example|https://b.example,direct"
        )])));
        // Only proxies, or `direct` after `off`, leave Go nowhere mise does
        // not already ask.
        assert!(!go_has_native_route(&env(&[(
            "GOPROXY",
            "https://a.example|https://b.example"
        )])));
        assert!(!go_has_native_route(&env(&[(
            "GOPROXY",
            "https://a.example,off,direct"
        )])));
        assert!(!go_has_native_route(&env(&[("GOPROXY", "off")])));
        // mise reads a module cache on disk itself, so it is no route past
        // what mise asks.
        assert!(!go_has_native_route(&env(&[("GOPROXY", "file:///cache")])));
        assert!(!go_has_native_route(&env(&[(
            "GOPROXY",
            "https://a.example,FILE:///cache"
        )])));
        assert!(go_has_native_route(&env(&[(
            "GOPROXY",
            "file:///cache|https://a.example,direct"
        )])));
        // Private-module routing sends modules to their source.
        assert!(go_has_native_route(&env(&[
            ("GOPROXY", "https://a.example"),
            ("GOPRIVATE", "example.com/*"),
        ])));
        assert!(go_has_native_route(&env(&[
            ("GOPROXY", "https://a.example"),
            ("GONOPROXY", "example.com/*"),
        ])));
    }

    #[tokio::test]
    async fn proxy_version_metadata_keeps_a_refusal_through_an_unparseable_answer() {
        let oversized = format!(
            r#"{{"Version":"v1.0.0","Time":"2026-04-08T12:56:30Z{}"}}"#,
            " ".repeat(GO_PROXY_VERSION_INFO_MAX_BYTES)
        );
        let mut server = mockito::Server::new_async().await;
        let large = server
            .mock("GET", "/first/example.com/tool/@v/v1.0.0.info")
            .with_status(200)
            .with_body(oversized)
            .create_async()
            .await;
        let garbled = server
            .mock("GET", "/second/example.com/tool/@v/v1.0.0.info")
            .with_status(200)
            .with_body("not json")
            .expect(2)
            .create_async()
            .await;
        let url = server.url();
        let endpoint = "example.com/tool/@v/v1.0.0.info";

        let chain = parse_goproxy_value(&format!("{url}/first|{url}/second"));
        assert!(matches!(
            query_proxy_version_metadata(&chain, endpoint).await,
            ProxyVersionInfoResult::TooLarge
        ));
        // Without the earlier refusal, the same answer is an error.
        let alone = parse_goproxy_value(&format!("{url}/second"));
        assert!(matches!(
            query_proxy_version_metadata(&alone, endpoint).await,
            ProxyVersionInfoResult::Error
        ));
        large.assert_async().await;
        garbled.assert_async().await;
    }

    #[test]
    fn short_version_lists_are_fully_dated() {
        let versions: Vec<String> = (0..3).map(|i| format!("v1.0.{i}")).collect();
        let (undated, newest) = split_for_metadata(&versions, 10);

        assert!(undated.is_empty());
        assert_eq!(newest, versions.as_slice());
    }

    #[test]
    fn long_version_lists_only_date_the_newest() {
        let versions: Vec<String> = (0..15).map(|i| format!("v1.0.{i}")).collect();
        let (undated, newest) = split_for_metadata(&versions, 10);

        assert_eq!(undated.len(), 5);
        assert_eq!(newest.len(), 10);
        assert_eq!(undated.first().unwrap(), "v1.0.0");
        assert_eq!(newest.last().unwrap(), versions.last().unwrap());
    }

    #[test]
    fn proxy_version_lists_skip_blank_lines() {
        assert_eq!(
            parse_proxy_version_list("v1.0.0\n\nv1.1.0\n"),
            Some(vec!["v1.0.0".to_string(), "v1.1.0".to_string()])
        );
        assert_eq!(parse_proxy_version_list(""), Some(vec![]));
    }

    #[test]
    fn proxy_version_lists_past_the_limit_are_refused() {
        // Blank lines are not versions and do not count towards the limit.
        let at_limit = "1\n\n".repeat(GO_MODULE_VERSIONS_LIMIT);
        assert_eq!(
            parse_proxy_version_list(&at_limit).map(|versions| versions.len()),
            Some(GO_MODULE_VERSIONS_LIMIT)
        );
        assert_eq!(parse_proxy_version_list(&format!("{at_limit}1\n")), None);
    }

    #[tokio::test]
    async fn proxy_version_lists_past_the_limit_end_the_lookup() {
        let oversized = "v1.0.0\n".repeat(GO_MODULE_VERSIONS_LIMIT + 1);
        let mut hostile = mockito::Server::new_async().await;
        let listed = hostile
            .mock("GET", "/example.com/tool/@v/list")
            .with_status(200)
            .with_body(oversized)
            .expect(4)
            .create_async()
            .await;
        let mut fallback = mockito::Server::new_async().await;
        let fallback_list = fallback
            .mock("GET", "/example.com/tool/@v/list")
            .with_status(200)
            .with_body("v1.0.0\nv1.1.0\n")
            .create_async()
            .await;

        let only = parse_goproxy_value(&hostile.url());
        assert!(matches!(
            query_proxy_list(&only, "example.com/tool").await,
            ProxyListResult::TooMany
        ));
        // A later proxy without the module does not turn the refusal into a
        // miss, which would move on to other module paths or to `go list`.
        let mut missing = mockito::Server::new_async().await;
        let missing_list = missing
            .mock("GET", "/example.com/tool/@v/list")
            .with_status(404)
            .create_async()
            .await;
        let then_missing = parse_goproxy_value(&format!("{}|{}", hostile.url(), missing.url()));
        assert!(matches!(
            query_proxy_list(&then_missing, "example.com/tool").await,
            ProxyListResult::TooMany
        ));
        missing_list.assert_async().await;
        // Nor does a later proxy that fails, which would hand the lookup to
        // `go list` and so fetch the oversized list again.
        let mut unavailable = mockito::Server::new_async().await;
        let unavailable_list = unavailable
            .mock("GET", "/example.com/tool/@v/list")
            .with_status(503)
            // The HTTP client retries a 503.
            .expect_at_least(1)
            .create_async()
            .await;
        let then_failing = parse_goproxy_value(&format!("{}|{}", hostile.url(), unavailable.url()));
        assert!(matches!(
            query_proxy_list(&then_failing, "example.com/tool").await,
            ProxyListResult::TooMany
        ));
        unavailable_list.assert_async().await;
        // `|` moves on to the next proxy after any error, this one included.
        let chained = parse_goproxy_value(&format!("{}|{}", hostile.url(), fallback.url()));
        assert!(matches!(
            query_proxy_list(&chained, "example.com/tool").await,
            ProxyListResult::Versions(versions) if versions == ["v1.0.0", "v1.1.0"]
        ));
        listed.assert_async().await;
        fallback_list.assert_async().await;
    }

    #[test]
    fn module_candidates_are_deepest_first() {
        assert_eq!(
            module_path_candidates("github.com/example/tool/cmd/tool"),
            vec![
                "github.com/example/tool/cmd/tool",
                "github.com/example/tool/cmd",
                "github.com/example/tool",
                "github.com/example",
                "github.com",
            ]
        );
    }

    #[test]
    fn package_patterns_only_offer_module_paths_as_candidates() {
        assert_eq!(
            module_path_candidates("example.com/tool/c++/..."),
            vec!["example.com/tool", "example.com"]
        );
    }

    #[test]
    fn go_package_paths_are_accepted() {
        for name in [
            "github.com/example/tool/cmd/tool",
            "github.com/GoogleCloudPlatform/scion",
            "connectrpc.com/connect/v2/cmd/protoc-gen-connect-go",
            "example.com/tool/...",
            "example.com/tool/cmd/foo...",
            "example.com/c++/x_y~z",
            "cwd-test",
        ] {
            assert_eq!(check_go_package_path(name), Ok(()), "{name:?}");
        }
    }

    #[test]
    fn names_that_are_not_go_package_paths_are_refused() {
        for name in [
            "",
            "-debug-trace=../../.bashrc",
            "-x",
            "../../private/deploy-token.txt?",
            "./x",
            "example.com/../x",
            "/example.com/tool",
            "example.com/tool/",
            "example.com//tool",
            "example.com?/tool",
            "example.com#/tool",
            "%2e%2e/tool",
            "example.com\\tool",
            "example.com@v1/tool",
            "exa mple.com/tool",
            "example.com/tool.",
            "exämple.com/tool",
        ] {
            assert!(check_go_package_path(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn overlong_names_are_refused_before_splitting() {
        let at_limit = "a/".repeat(GO_PACKAGE_PATH_MAX_LEN / 2 - 1) + "aa";
        assert_eq!(at_limit.len(), GO_PACKAGE_PATH_MAX_LEN);
        assert_eq!(check_go_package_path(&at_limit), Ok(()));
        let over = format!("{at_limit}a");
        assert!(check_go_package_path(&over).is_err());
    }

    #[test]
    fn backend_for_an_invalid_name_refuses_every_lookup() {
        let backend = GoBackend::from_arg("go:-debug-trace=victim".into());
        let err = backend.module_candidates().unwrap_err().to_string();
        assert!(
            err.contains("is not a Go package path: leading dash"),
            "{err}"
        );
    }

    #[test]
    fn encode_module_path_lowercase() {
        assert_eq!(
            encode_module_path("github.com/foo/bar"),
            "github.com/foo/bar"
        );
    }

    #[test]
    fn encode_module_path_uppercase() {
        assert_eq!(
            encode_module_path("github.com/GoogleCloudPlatform/scion"),
            "github.com/!google!cloud!platform/scion"
        );
    }

    #[test]
    fn parse_goproxy_default() {
        let proxies = parse_goproxy_value("https://proxy.golang.org,direct");
        assert_eq!(proxies.len(), 1);
        assert_eq!(proxies[0].url, "https://proxy.golang.org");
        assert_eq!(proxies[0].fall_through, FallThrough::OnNotFound);
    }

    #[test]
    fn parse_goproxy_pipe_separated() {
        let proxies =
            parse_goproxy_value("https://corp-proxy.example.com|https://proxy.golang.org|direct");
        assert_eq!(proxies.len(), 2);
        assert_eq!(proxies[0].url, "https://corp-proxy.example.com");
        assert_eq!(proxies[0].fall_through, FallThrough::OnAnyError);
        assert_eq!(proxies[1].url, "https://proxy.golang.org");
        assert_eq!(proxies[1].fall_through, FallThrough::OnAnyError);
    }

    #[test]
    fn parse_goproxy_mixed_separators() {
        let proxies =
            parse_goproxy_value("https://corp-proxy.example.com|https://proxy.golang.org,direct");
        assert_eq!(proxies.len(), 2);
        assert_eq!(proxies[0].url, "https://corp-proxy.example.com");
        assert_eq!(proxies[0].fall_through, FallThrough::OnAnyError);
        assert_eq!(proxies[1].url, "https://proxy.golang.org");
        assert_eq!(proxies[1].fall_through, FallThrough::OnNotFound);
    }

    #[test]
    fn parse_goproxy_direct_only() {
        let proxies = parse_goproxy_value("direct");
        assert!(proxies.is_empty());
    }

    #[test]
    fn parse_goproxy_off() {
        let proxies = parse_goproxy_value("off");
        assert!(proxies.is_empty());
    }

    #[test]
    fn parse_goproxy_off_stops_parsing() {
        let proxies =
            parse_goproxy_value("https://corp-proxy.example.com,off,https://proxy.golang.org");
        assert_eq!(proxies.len(), 1);
        assert_eq!(proxies[0].url, "https://corp-proxy.example.com");
    }

    /// A `file://` GOPROXY entry for a fresh module cache, with `files`
    /// (paths in the proxy protocol, and their contents) written into it.
    fn module_cache(files: &[(&str, &str)]) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let url = url::Url::from_directory_path(dir.path())
            .unwrap()
            .to_string();
        (dir, url)
    }

    #[tokio::test]
    async fn a_module_cache_is_read_in_its_place_in_goproxy() {
        let (_cache, cache_url) = module_cache(&[
            ("example.com/!tool/@v/list", "v1.0.0\n"),
            (
                "example.com/!tool/@v/v1.0.0.info",
                r#"{"Version":"v1.0.0","Time":"2026-03-01T00:00:00Z"}"#,
            ),
        ]);
        // The proxy after the cache is down. Go answers from the cache first,
        // and so does mise, without asking the proxy at all.
        let mut server = mockito::Server::new_async().await;
        let down = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"^/example\.com/!tool/".to_string()),
            )
            .with_status(503)
            .expect(0)
            .create_async()
            .await;
        // A module the cache does not have is a clean miss there, and the
        // proxy is asked next.
        let other = server
            .mock("GET", "/example.com/other/@v/list")
            .with_status(200)
            .with_body("v2.0.0\n")
            .create_async()
            .await;
        let proxies = parse_goproxy_value(&format!("{cache_url},{}", server.url()));
        assert!(matches!(
            query_proxy_list(&proxies, &encode_module_path("example.com/Tool")).await,
            ProxyListResult::Versions(versions) if versions == ["v1.0.0"]
        ));
        let candidates = [String::from("example.com/Tool")];
        assert!(matches!(
            proxy_release_date(&proxies, &candidates, "v1.0.0").await,
            ProxyReleaseDate::Found { missed: 0, time: Some(time) }
                if time == "2026-03-01T00:00:00Z"
        ));
        assert!(matches!(
            query_proxy_list(&proxies, "example.com/other").await,
            ProxyListResult::Versions(versions) if versions == ["v2.0.0"]
        ));
        down.assert_async().await;
        other.assert_async().await;
    }

    #[tokio::test]
    async fn a_module_cache_answer_has_the_same_limit_as_a_proxy_answer() {
        let json = r#"{"Version":"v1.0.0","Time":"2026-03-01T00:00:00Z"}"#;
        let at_limit = format!(
            "{json}{}",
            " ".repeat(GO_PROXY_VERSION_INFO_MAX_BYTES - json.len())
        );
        assert_eq!(at_limit.len(), GO_PROXY_VERSION_INFO_MAX_BYTES);
        let past_limit = format!("{at_limit} ");
        let (_cache, cache_url) = module_cache(&[
            ("example.com/tool/@v/v1.0.0.info", &at_limit),
            ("example.com/tool/@v/v1.0.1.info", &past_limit),
        ]);
        let proxies = parse_goproxy_value(&cache_url);
        assert!(matches!(
            query_proxy_version_metadata(&proxies, "example.com/tool/@v/v1.0.0.info").await,
            ProxyVersionInfoResult::Found(_)
        ));
        assert!(matches!(
            query_proxy_version_metadata(&proxies, "example.com/tool/@v/v1.0.1.info").await,
            ProxyVersionInfoResult::TooLarge
        ));
    }

    #[tokio::test]
    async fn a_module_cache_is_not_read_outside_its_root() {
        let root = tempfile::tempdir().unwrap();
        let secret = root.path().join("secret/@v");
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(secret.join("list"), "v9.9.9\n").unwrap();
        std::fs::create_dir_all(root.path().join("cache")).unwrap();
        let cache_url = url::Url::from_directory_path(root.path().join("cache"))
            .unwrap()
            .to_string();
        let proxy = &parse_goproxy_value(&cache_url)[0];
        let secret_path = format!("{}/secret/@v/list", root.path().display());
        for endpoint in [
            "../secret/@v/list",
            "example.com/../../secret/@v/list",
            secret_path.as_str(),
            "..\\secret\\@v\\list",
            "C:/secret/@v/list",
            "example.com/tool\0/@v/list",
        ] {
            assert!(
                matches!(proxy_get(proxy, endpoint, 1024).await, ProxyReply::Failed),
                "{endpoint:?} should be refused"
            );
        }
        // The same goes for a version that leads out of the module.
        assert!(matches!(
            query_proxy_version_metadata(
                std::slice::from_ref(proxy),
                "example.com/tool/@v/../../../secret/@v/list"
            )
            .await,
            ProxyVersionInfoResult::Error
        ));
        // A file the cache does not have is a clean miss.
        assert!(matches!(
            proxy_get(proxy, "example.com/tool/@v/list", 1024).await,
            ProxyReply::NotFound
        ));
    }

    #[test]
    fn go_list_is_given_no_proxy_to_read() {
        let restricted = |pairs: &[(&str, &str)]| {
            let mut env: BTreeMap<String, String> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            restrict_go_list_routes(&mut env);
            env.get("GOPROXY").cloned()
        };
        // The default GOPROXY ends in `direct`.
        assert_eq!(restricted(&[]).as_deref(), Some("direct"));
        assert_eq!(
            restricted(&[("GOPROXY", "https://a.example,file:///cache|direct")]).as_deref(),
            Some("direct")
        );
        // Without `direct` before any `off`, `go list` has nowhere to go.
        assert_eq!(
            restricted(&[("GOPROXY", "https://a.example|file:///cache")]).as_deref(),
            Some("off")
        );
        assert_eq!(
            restricted(&[("GOPROXY", "https://a.example,off,direct")]).as_deref(),
            Some("off")
        );
        // Private-module routing is Go's, with the whole chain.
        assert_eq!(
            restricted(&[
                ("GOPROXY", "https://a.example"),
                ("GOPRIVATE", "example.com/*")
            ])
            .as_deref(),
            Some("https://a.example")
        );
    }

    /// A `go list` stand-in for lookups that must not reach `go list`.
    fn never_asked(_: &String) -> std::future::Ready<Result<GoModuleVersionMetadata>> {
        panic!("go list should not be asked")
    }

    fn dated(version: &str, time: &str) -> Result<GoModuleVersionMetadata> {
        Ok(GoModuleVersionMetadata {
            version: version.to_string(),
            time: Some(time.to_string()),
        })
    }

    /// A `go list` deadline no test reaches.
    const NO_DEADLINE: std::time::Duration = std::time::Duration::from_secs(600);

    /// What `go list -m -json -- {module}@{version}` fails with, as mise
    /// reports it, when Go says the module has no such version. Go 1.21 and
    /// Go 1.27 print the same words for a module that is a directory of its
    /// repository.
    fn no_such_version(module: &str, version: &str, revision: &str) -> jdx_err::Report {
        err!(
            "go list -mod=readonly -m -json -- {module}@{version} failed: exit code 1\n\
             go: {module}@{version}: invalid version: unknown revision {revision}"
        )
    }

    #[test]
    fn only_go_saying_so_makes_a_module_version_missing() {
        let missing = |output: &str, module: &str, version: &str| {
            is_missing_module_version(output, module, version)
        };
        // Go 1.21.13 and 1.27.2 with GOPROXY=direct, for directories of
        // github.com/golangci/golangci-lint and of golang.org/x/tools.
        let module = "github.com/golangci/golangci-lint/cmd/golangci-lint";
        assert!(missing(
            &format!(
                "{:#}",
                no_such_version(module, "v1.55.0", "cmd/golangci-lint/v1.55.0")
            ),
            module,
            "v1.55.0"
        ));
        assert!(missing(
            "go: golang.org/x/tools/cmd/goimports@v0.20.0: invalid version: unknown revision cmd/goimports/v0.20.0",
            "golang.org/x/tools/cmd/goimports",
            "v0.20.0"
        ));
        // From a proxy, under the whole chain that GOPRIVATE routing keeps.
        assert!(missing(
            "go: example.com/tool/cmd/x@v1.2.3: reading https://proxy.golang.org/example.com/tool/cmd/x/@v/v1.2.3.info: 404 Not Found",
            "example.com/tool/cmd/x",
            "v1.2.3"
        ));
        // A proxy URL holds the version escaped.
        assert!(missing(
            "go: example.com/tool@v1.0.0-RC1: reading https://proxy.golang.org/example.com/tool/@v/v1.0.0-!r!c1.info: 410 Gone",
            "example.com/tool",
            "v1.0.0-RC1"
        ));

        // Failures that say nothing about the version: the network, the
        // repository, the import path, and the same words about another module.
        for output in [
            "go: github.com/golangci/golangci-lint/cmd/golangci-lint@v1.55.0: invalid version: git ls-remote -q --end-of-options https://github.com/golangci/golangci-lint in /tmp/modcache/cache/vcs/f74d: exit status 128:\n\tfatal: unable to access 'https://github.com/golangci/golangci-lint/': Failed to connect to github.com port 443 via 127.0.0.1 after 0 ms: Could not connect to server",
            "go: github.com/golangci/golangci-lint/cmd/golangci-lint@v1.55.0: unrecognized import path \"github.com/golangci/golangci-lint/cmd/golangci-lint\": https fetch: Get \"https://github.com/golangci/golangci-lint/cmd/golangci-lint?go-get=1\": proxyconnect tcp: dial tcp 127.0.0.1:9: connect: connection refused",
            "go: github.com/golangci/golangci-lint/cmd/golangci-lint@v1.55.0: invalid version: git ls-remote -q --end-of-options origin in /tmp/modcache/cache/vcs/a378: exit status 128:\n\tremote: Repository not found.",
            "go list did not answer within 30s",
            "go: github.com/golangci/golangci-lint@v1.55.0: invalid version: unknown revision v1.55.0",
            "go: github.com/golangci/golangci-lint/cmd/golangci-lint@v1.55.0: verifying module: checksum mismatch; unknown revision cmd/golangci-lint/v1.55.0",
        ] {
            assert!(!missing(output, module, "v1.55.0"), "{output}");
        }
    }

    #[tokio::test]
    async fn a_nested_module_off_the_proxy_is_dated_before_its_parent() {
        let candidates = ["example.com/tool/cmd/tool", "example.com/tool"].map(String::from);
        let parent_on_proxy = || ProxyReleaseDate::Found {
            missed: 1,
            time: Some("2020-01-01T00:00:00Z".to_string()),
        };

        // The proxy dates only the parent, but `direct` has the nested
        // module, which is the one `go install` takes.
        let date = release_date_past_proxies(
            "example.com/tool/cmd/tool",
            "v1.0.0",
            &candidates,
            parent_on_proxy(),
            true,
            NO_DEADLINE,
            |path: &String| {
                let found = path == "example.com/tool/cmd/tool";
                async move {
                    assert!(found, "only the candidate the proxy missed is asked");
                    dated("v1.0.0", "2026-07-01T00:00:00Z")
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(date.as_deref(), Some("2026-07-01T00:00:00Z"));

        // When Go says `direct` has no such module either, the parent's date
        // stands.
        let date = release_date_past_proxies(
            "example.com/tool/cmd/tool",
            "v1.0.0",
            &candidates,
            parent_on_proxy(),
            true,
            NO_DEADLINE,
            |path: &String| {
                let err = no_such_version(path, "v1.0.0", "cmd/tool/v1.0.0");
                async { Err(err) }
            },
        )
        .await
        .unwrap();
        assert_eq!(date.as_deref(), Some("2020-01-01T00:00:00Z"));

        // Without a route past the proxies, `go list` is not asked.
        let date = release_date_past_proxies(
            "example.com/tool/cmd/tool",
            "v1.0.0",
            &candidates,
            parent_on_proxy(),
            false,
            NO_DEADLINE,
            never_asked,
        )
        .await
        .unwrap();
        assert_eq!(date.as_deref(), Some("2020-01-01T00:00:00Z"));

        // A proxy error ends the lookup, `direct` or not.
        let err = release_date_past_proxies(
            "example.com/tool/cmd/tool",
            "v1.0.0",
            &candidates,
            ProxyReleaseDate::Unknown(err!("module proxy could not be reached")),
            true,
            NO_DEADLINE,
            never_asked,
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("could not be reached"));
    }

    #[tokio::test]
    async fn a_nested_module_go_cannot_reach_leaves_the_date_unknown() {
        let candidates = ["example.com/tool/cmd/tool", "example.com/tool"].map(String::from);
        let parent_on_proxy = || ProxyReleaseDate::Found {
            missed: 1,
            time: Some("2020-01-01T00:00:00Z".to_string()),
        };
        // A version-control failure on the nested module is not a miss: the
        // module may well be there, so the parent's date is not taken for it.
        let err = release_date_past_proxies(
            "example.com/tool/cmd/tool",
            "v1.0.0",
            &candidates,
            parent_on_proxy(),
            true,
            NO_DEADLINE,
            |_: &String| async {
                Err(err!(
                    "go: example.com/tool/cmd/tool@v1.0.0: invalid version: git ls-remote -q --end-of-options https://example.com/tool: exit status 128:\n\tfatal: unable to access 'https://example.com/tool/': Could not resolve host: example.com"
                ))
            },
        )
        .await
        .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains("go list could not date example.com/tool/cmd/tool@v1.0.0"),
            "{err}"
        );
        assert!(err.contains("Could not resolve host"), "{err}");

        // A `go list` that hangs is that path's failure once its deadline
        // passes, well before the lookup's own timeout would end everything.
        let lookup = release_date_past_proxies(
            "example.com/tool/cmd/tool",
            "v1.0.0",
            &candidates,
            parent_on_proxy(),
            true,
            std::time::Duration::from_millis(50),
            |_: &String| std::future::pending(),
        );
        let err = tokio::time::timeout(std::time::Duration::from_secs(10), lookup)
            .await
            .expect("a hung go list should end at its deadline")
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains("go list could not date example.com/tool/cmd/tool@v1.0.0"),
            "{err}"
        );
        assert!(err.contains("did not answer within"), "{err}");

        // When every route says it has no such version, nothing dates the
        // version that listing produced, and the date is unknown.
        let err = release_date_past_proxies(
            "example.com/tool/cmd/tool",
            "v1.0.0",
            &candidates,
            ProxyReleaseDate::NotServed,
            true,
            NO_DEADLINE,
            |path: &String| {
                let revision = match path.as_str() {
                    "example.com/tool" => "v1.0.0",
                    _ => "cmd/tool/v1.0.0",
                };
                let err = no_such_version(path, "v1.0.0", revision);
                async { Err(err) }
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("no route Go takes has"));
    }

    #[tokio::test]
    async fn the_candidates_past_the_proxies_are_asked_at_once() {
        let candidates =
            ["example.com/a/b/c", "example.com/a/b", "example.com/a"].map(String::from);
        // Each answer waits for every candidate to be asked, so asking them
        // one after another would never finish.
        let barrier = Arc::new(tokio::sync::Barrier::new(candidates.len()));
        let lookup = release_date_past_proxies(
            "example.com/a/b/c",
            "v1.0.0",
            &candidates,
            ProxyReleaseDate::NotServed,
            true,
            NO_DEADLINE,
            |path: &String| {
                let barrier = barrier.clone();
                let path = path.clone();
                async move {
                    barrier.wait().await;
                    match path.as_str() {
                        "example.com/a/b/c" => Err(no_such_version(&path, "v1.0.0", "b/c/v1.0.0")),
                        "example.com/a/b" => dated("v1.0.0", "2026-08-01T00:00:00Z"),
                        _ => dated("v1.0.0", "2020-01-01T00:00:00Z"),
                    }
                }
            },
        );
        let date = tokio::time::timeout(std::time::Duration::from_secs(10), lookup)
            .await
            .expect("the candidates should be asked at once")
            .unwrap();
        // The deepest candidate that answers dates the version.
        assert_eq!(date.as_deref(), Some("2026-08-01T00:00:00Z"));

        // The deepest answer settles it without waiting for a shallower
        // candidate, here one that never answers.
        let lookup = release_date_past_proxies(
            "example.com/a/b/c",
            "v1.0.0",
            &candidates,
            ProxyReleaseDate::NotServed,
            true,
            NO_DEADLINE,
            |path: &String| {
                let deepest = path == "example.com/a/b/c";
                async move {
                    if deepest {
                        dated("v1.0.0", "2026-09-01T00:00:00Z")
                    } else {
                        std::future::pending().await
                    }
                }
            },
        );
        let date = tokio::time::timeout(std::time::Duration::from_secs(10), lookup)
            .await
            .expect("a shallower candidate should not hold the deepest answer")
            .unwrap();
        assert_eq!(date.as_deref(), Some("2026-09-01T00:00:00Z"));

        // With no proxy serving it and no route past them, the date is
        // unknown rather than missing.
        let err = release_date_past_proxies(
            "example.com/a/b/c",
            "v1.0.0",
            &candidates,
            ProxyReleaseDate::NotServed,
            false,
            NO_DEADLINE,
            never_asked,
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("none goes to its source"));
    }

    #[tokio::test]
    async fn a_version_with_capitals_is_escaped_in_proxy_and_cache_paths() {
        let mut server = mockito::Server::new_async().await;
        let info = server
            .mock("GET", "/example.com/!tool/@v/v1.0.0-!r!c1.info")
            .with_status(200)
            .with_body(r#"{"Version":"v1.0.0-RC1","Time":"2026-04-01T00:00:00Z"}"#)
            .expect(2)
            .create_async()
            .await;
        let proxies = parse_goproxy_value(&server.url());
        let candidates = [String::from("example.com/Tool")];
        assert!(matches!(
            proxy_release_date(&proxies, &candidates, "v1.0.0-RC1").await,
            ProxyReleaseDate::Found { missed: 0, time: Some(time) }
                if time == "2026-04-01T00:00:00Z"
        ));
        let infos =
            fetch_proxy_version_infos(&proxies, "example.com/Tool", &["v1.0.0-RC1".to_string()])
                .await;
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].created_at.as_deref(), Some("2026-04-01T00:00:00Z"));
        info.assert_async().await;

        // A module cache lays the version out the same way.
        let (_cache, cache_url) = module_cache(&[(
            "example.com/!tool/@v/v1.0.0-!r!c1.info",
            r#"{"Version":"v1.0.0-RC1","Time":"2026-04-02T00:00:00Z"}"#,
        )]);
        assert!(matches!(
            proxy_release_date(&parse_goproxy_value(&cache_url), &candidates, "v1.0.0-RC1").await,
            ProxyReleaseDate::Found { missed: 0, time: Some(time) }
                if time == "2026-04-02T00:00:00Z"
        ));
    }

    #[test]
    fn go_routing_settings_are_read_from_go_env() {
        let routing = parse_go_routing(
            r#"{"GONOPROXY": "", "GOPRIVATE": "corp.example/*", "GOPROXY": "https://corp.example/proxy"}"#,
        )
        .unwrap();
        assert_eq!(routing["GOPROXY"], "https://corp.example/proxy");
        assert_eq!(routing["GOPRIVATE"], "corp.example/*");
        assert_eq!(routing["GONOPROXY"], "");
        // An answer that leaves one out is no answer.
        assert_eq!(parse_go_routing(r#"{"GOPROXY": "off"}"#), None);
        assert_eq!(parse_go_routing("not json"), None);

        // A saved setting replaces what mise's environment would have meant.
        let mut env = BTreeMap::from([("PATH".to_string(), "/usr/bin".to_string())]);
        apply_go_routing(
            &mut env,
            Some(BTreeMap::from([
                ("GOPROXY".to_string(), "off".to_string()),
                ("GOPRIVATE".to_string(), String::new()),
                ("GONOPROXY".to_string(), String::new()),
            ])),
        );
        assert_eq!(env["GOPROXY"], "off");
        assert!(!go_has_native_route(&env));
        restrict_go_list_routes(&mut env);
        assert_eq!(env["GOPROXY"], "off");

        // Without Go's answer, no route goes to `direct`, and every proxy
        // stays in the chain, in its order.
        let without_go = |goproxy: Option<&str>| {
            let mut env: BTreeMap<String, String> = goproxy
                .map(|v| ("GOPROXY".to_string(), v.to_string()))
                .into_iter()
                .collect();
            apply_go_routing(&mut env, None);
            assert!(!go_has_native_route(&env));
            env["GOPROXY"].clone()
        };
        assert_eq!(without_go(None), "https://proxy.golang.org");
        // A proxy after `direct` is still asked, and moves on as the entry
        // before it says: past any error after `a`.
        let chain = without_go(Some("https://a.example| direct ,https://b.example"));
        assert_eq!(chain, "https://a.example|https://b.example");
        let proxies = parse_goproxy_value(&chain);
        let urls: Vec<_> = proxies.iter().map(|p| p.url.as_str()).collect();
        assert_eq!(urls, ["https://a.example", "https://b.example"]);
        assert_eq!(proxies[0].fall_through, FallThrough::OnAnyError);
        assert_eq!(
            without_go(Some("direct,file:///cache|https://b.example,direct")),
            "file:///cache|https://b.example"
        );
        assert_eq!(
            without_go(Some("https://a.example,off")),
            "https://a.example,off"
        );
        assert_eq!(without_go(Some("direct")), "off");
        assert_eq!(without_go(Some("direct|direct")), "off");
    }

    /// The guard that keeps a lookup off `direct` without Go's answer does not
    /// change which cache entry is read or whether the versions host lists
    /// the tool: those follow the user's settings.
    #[test]
    fn routing_unknown_to_go_keeps_the_users_cache_and_versions_host() {
        let saved_off = || {
            Some(BTreeMap::from([
                ("GOPROXY".to_string(), "off".to_string()),
                ("GOPRIVATE".to_string(), String::new()),
                ("GONOPROXY".to_string(), String::new()),
            ]))
        };
        // Go not installed and nothing set: the default routing, which the
        // versions host serves under the shared cache entry.
        assert_eq!(
            go_routing_cache_context(&user_go_routing(BTreeMap::new(), None)),
            None
        );
        // ... though the lookup itself goes nowhere near `direct`.
        let mut lookup = BTreeMap::new();
        apply_go_routing(&mut lookup, None);
        assert_eq!(lookup["GOPROXY"], "https://proxy.golang.org");
        // A setting of the user's still makes a context of its own, whether
        // it is in mise's environment or saved with `go env -w`.
        let corp = BTreeMap::from([(
            "GOPROXY".to_string(),
            "https://corp.example,direct".to_string(),
        )]);
        let corp_context = go_routing_cache_context(&user_go_routing(corp.clone(), None));
        assert!(corp_context.is_some());
        assert_eq!(
            corp_context,
            go_routing_cache_context(&user_go_routing(
                BTreeMap::new(),
                Some(BTreeMap::from([
                    (
                        "GOPROXY".to_string(),
                        "https://corp.example,direct".to_string()
                    ),
                    ("GOPRIVATE".to_string(), String::new()),
                    ("GONOPROXY".to_string(), String::new()),
                ]))
            ))
        );
        assert!(go_routing_cache_context(&user_go_routing(corp, saved_off())).is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn go_routing_settings_come_from_the_go_mise_runs() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let go = dir.path().join(name);
            std::fs::write(&go, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&go, std::fs::Permissions::from_mode(0o755)).unwrap();
            go
        };
        // This `go` answers only the question mise asks, with what
        // `go env -w GOPROXY=off` would leave it saying.
        let go = script(
            "go",
            r#"[ "$*" = "env -json GOPROXY GOPRIVATE GONOPROXY" ] || exit 2
[ "$GOTOOLCHAIN" = local ] || exit 3
echo '{"GONOPROXY": "", "GOPRIVATE": "", "GOPROXY": "off"}'"#,
        );
        let env = BTreeMap::from([("GOPROXY".to_string(), "direct".to_string())]);
        let routing = effective_go_routing(go.as_os_str(), &env, NO_DEADLINE)
            .await
            .unwrap();
        assert_eq!(routing["GOPROXY"], "off");

        // A `go` that cannot answer leaves the settings unknown.
        let broken = script(
            "broken-go",
            "echo 'go: reading go env file: bad line' >&2; exit 1",
        );
        assert_eq!(
            effective_go_routing(broken.as_os_str(), &env, NO_DEADLINE).await,
            None
        );

        // So does one that hangs, at the deadline rather than never.
        let hung = script("hung-go", "exec sleep 600");
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            effective_go_routing(hung.as_os_str(), &env, std::time::Duration::from_millis(50)),
        )
        .await
        .expect("the deadline ends the wait");
        assert_eq!(answer, None);
    }

    /// The `go` asked for the routing settings is found as `go list` finds
    /// it: in the absolute PATH entries, never in a checkout's directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn go_routing_settings_never_come_from_a_checkout() {
        use std::os::unix::fs::PermissionsExt;

        let work = tempfile::tempdir().unwrap();
        let marker = work.path().join("ran");
        let bin = work.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let go = bin.join("go");
        std::fs::write(
            &go,
            format!(
                "#!/bin/sh\n: > '{}'\necho '{{\"GONOPROXY\": \"\", \"GOPRIVATE\": \"\", \"GOPROXY\": \"direct\"}}'\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&go, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Reached through a relative entry, read against the directory mise
        // runs in, this `go` would be the checkout's. It is not run, and the
        // settings are unknown.
        let cwd = std::env::current_dir().unwrap();
        let relative = format!(
            "{}{}",
            "../".repeat(cwd.components().count() - 1),
            bin.strip_prefix("/").unwrap().display()
        );
        assert!(cwd.join(&relative).join("go").is_file());
        for path in [relative, String::new()] {
            let env = BTreeMap::from([("PATH".to_string(), path)]);
            assert_eq!(
                effective_go_routing(OsStr::new("go"), &env, NO_DEADLINE).await,
                None
            );
        }
        assert!(!marker.exists(), "a go on a relative PATH entry ran");

        // Through an absolute entry, it answers.
        let env = BTreeMap::from([("PATH".to_string(), bin.to_string_lossy().into_owned())]);
        let routing = effective_go_routing(OsStr::new("go"), &env, NO_DEADLINE)
            .await
            .unwrap();
        assert_eq!(routing["GOPROXY"], "direct");
        assert!(marker.exists());
    }

    /// A `file://` entry keeps its place in the chain, as Go asks it.
    #[test]
    fn parse_goproxy_keeps_file_entries_in_order() {
        let proxies = parse_goproxy_value("https://a.example,file:///cache/|https://b.example");
        let urls: Vec<_> = proxies.iter().map(|p| p.url.as_str()).collect();
        assert_eq!(
            urls,
            ["https://a.example", "file:///cache", "https://b.example"]
        );
        assert_eq!(proxies[1].fall_through, FallThrough::OnAnyError);
    }

    /// Empty GOPROXY uses Go's default public proxy configuration.
    #[test]
    fn parse_goproxy_empty_uses_default() {
        let proxies = parse_goproxy(Some(""));
        assert_eq!(proxies.len(), 1);
        assert_eq!(proxies[0].url, "https://proxy.golang.org");
    }

    /// Any private-module routing setting delegates discovery to Go.
    #[test]
    fn private_module_settings_enable_go_native_resolution() {
        assert!(go_native_resolution_enabled(&BTreeMap::from([
            ("GOPRIVATE".to_string(), "github.com/example/*".to_string()),
            ("GONOPROXY".to_string(), String::new()),
        ])));
        assert!(go_native_resolution_enabled(&BTreeMap::from([(
            "GONOPROXY".to_string(),
            "github.com/example/*".to_string(),
        )])));
        assert!(!go_native_resolution_enabled(&BTreeMap::from([
            ("GOPRIVATE".to_string(), String::new()),
            ("GONOPROXY".to_string(), String::new()),
        ])));
    }

    /// Cache contexts track routing changes without exposing their values.
    #[test]
    fn routing_cache_context_is_private_and_tracks_effective_values() {
        let default = go_routing_cache_context(&BTreeMap::new());
        let explicit_default = go_routing_cache_context(&BTreeMap::from([
            ("GOPROXY".to_string(), DEFAULT_GOPROXY.to_string()),
            ("GOPRIVATE".to_string(), String::new()),
            ("GONOPROXY".to_string(), String::new()),
        ]));
        assert_eq!(
            default, None,
            "default routing is served by the versions host"
        );
        assert_eq!(default, explicit_default);

        for (key, value) in [
            (
                "GOPROXY",
                "https://user:secret@corp-proxy.example.com,direct",
            ),
            ("GOPRIVATE", "private.example.com/*"),
            ("GONOPROXY", "direct.example.com/*"),
        ] {
            let context =
                go_routing_cache_context(&BTreeMap::from([(key.to_string(), value.to_string())]));
            assert_ne!(default, context, "{key} must partition the cache");
            let context = context.expect("non-default routing has a context");
            assert!(!context.contains(value));
            assert!(!context.contains("secret"));
        }
    }

    /// Stable Go versions exclude prereleases and pseudo-versions.
    #[test]
    fn stable_go_versions_exclude_prereleases_and_pseudo_versions() {
        assert!(is_stable_go_version("v1.2.3"));
        assert!(is_stable_go_version("1.2.3+incompatible"));
        assert!(!is_stable_go_version("v1.2.3-rc.1"));
        assert!(!is_stable_go_version("v0.0.0-20260903092947-0123456789ab"));
        assert!(!is_stable_go_version("not-a-version"));
    }
}
