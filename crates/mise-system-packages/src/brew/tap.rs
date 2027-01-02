//! Metadata extraction for ordinary third-party taps.
//!
//! Homebrew does not publish JSON API metadata for most taps. For those taps,
//! fetch the formula definition and evaluate only its metadata DSL with mise's
//! own Ruby shim. The shim also reads the formula's `bottle do` block and builds
//! the bottle URLs with Homebrew's rules; a formula without one is built from
//! source.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use jdx_err::{WrapErr, bail};
use serde::Deserialize;

use super::api::{self, Formula};
use super::cask::Cask;
use jdx_err::Result;
use mise_util::cmd::CmdLineRunner;
use mise_util::http::HTTP_FETCH;
use mise_util::sandbox::SandboxConfig;

const METADATA_SHIM_RB: &str = include_str!("tap_formula_metadata.rb");
const CASK_METADATA_SHIM_RB: &str = include_str!("tap_cask_metadata.rb");
const METADATA_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a `ruby` has to report its version before the next one is tried.
const RUBY_VERSION_TIMEOUT: Duration = Duration::from_secs(10);
const METADATA_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
struct GithubTree {
    tree: Vec<GithubTreeEntry>,
    #[serde(default)]
    truncated: bool,
}

#[derive(Deserialize)]
struct GithubTreeEntry {
    path: String,
    sha: String,
    #[serde(rename = "type")]
    kind: String,
}

struct TapSource {
    raw_base: String,
    api_base: String,
    commit: String,
    /// A checkout of the tap at `commit`, for a formula that reads its files.
    checkout: Option<PathBuf>,
}

pub(super) async fn formula_from_ruby(
    owner: &str,
    tap: &str,
    name: &str,
    tap_url: Option<&str>,
    provision_ruby: bool,
    options: &[String],
) -> Result<Formula> {
    validate_name(name)?;
    let mut tap_source = resolve_tap_source(owner, tap, tap_url).await?;
    let (source, source_path) = fetch_formula_source(&tap_source, name).await?;
    let source_url = ruby_source_url(&tap_source.raw_base, &source_path);
    if needs_tap_checkout(&source) {
        tap_source.checkout =
            Some(tap_checkout(&tap_source.raw_base, &tap_source.commit, None).await?);
    }
    let evaluated = evaluate_formula(
        &format!("{owner}/{tap}"),
        name,
        provision_ruby,
        options,
        tap_source,
        source,
        source_path,
    )
    .await;
    // A source that does not evaluate is dropped from the cache, so a broken
    // 200 from a mirror or proxy is fetched again next run instead of for good.
    if evaluated.is_err() {
        forget_immutable(&source_url);
    }
    evaluated
}

async fn evaluate_formula(
    tap_name: &str,
    name: &str,
    provision_ruby: bool,
    options: &[String],
    tap_source: TapSource,
    source: String,
    source_path: String,
) -> Result<Formula> {
    let checkout = tap_source.checkout.clone();
    let checksum = mise_util::hash::hash_sha256_to_str(&source);
    let ruby = ruby_for_metadata(name, provision_ruby).await?;
    let mut sandbox = metadata_sandbox()?;
    sandbox
        .allow_read
        .extend(ruby_read_paths(&ruby, &super::prefix::prefix()));
    if let Some(checkout) = &checkout {
        sandbox.allow_read.push(checkout.clone());
    }
    if !sandbox.allow_read.is_empty() {
        // Seatbelt matches real paths, so a cache reached through a symlink
        // has to be allowed by the path it resolves to.
        sandbox.resolve_paths(&[])?;
    }
    let mut runner = CmdLineRunner::new(&ruby)
        .arg("--disable-gems")
        .arg("-e")
        .arg(METADATA_SHIM_RB)
        .stdin_string(source)
        .envs([
            ("MISE_BREW_NAME", name.to_string()),
            ("MISE_BREW_TAP", tap_name.to_string()),
            ("MISE_BREW_SOURCE_PATH", source_path.clone()),
            ("MISE_BREW_SOURCE_CHECKSUM", checksum),
            ("MISE_BREW_TAP_COMMIT", tap_source.commit),
            ("MISE_BREW_MACOS_VERSION", macos_version()),
            ("MISE_BREW_OS", std::env::consts::OS.to_string()),
            ("MISE_BREW_ARCH", std::env::consts::ARCH.to_string()),
            // class-body `build.with?` guards follow the options the config selects
            ("MISE_BREW_OPTIONS", options.join(" ")),
        ])
        .with_timeout(METADATA_TIMEOUT)
        .with_sandbox(sandbox);
    if let Some(checkout) = &checkout {
        // Loaded by its path in the tap, so a `require_relative` resolves next
        // to the formula, not against the directory mise runs in.
        runner = runner
            .current_dir(checkout)
            .env("MISE_BREW_SOURCE_FILE", checkout.join(&source_path));
    }
    runner.apply_sandbox().await?;
    let output = runner
        .read_bounded(METADATA_MAX_OUTPUT_BYTES)
        .await
        .wrap_err_with(|| format!("failed to evaluate {source_path}"))?;

    // The shim reports requirements it skipped alongside the metadata, since
    // stderr from a successful run is discarded. They are kept on the formula
    // so the caller warns only once it knows the formula will be installed.
    let formula: Formula = serde_json::from_str(&output)
        .wrap_err_with(|| format!("invalid metadata extracted from {source_path}"))?;
    if formula.name != name {
        bail!(
            "tap formula name mismatch: requested '{name}', extracted '{}'",
            formula.name
        );
    }
    Ok(formula)
}

/// Casks already evaluated by this process. `upgrade` resolves each cask once
/// for the dependency closure and again for the plan, and both want the same
/// definition, so the second Ruby process would only repeat the first.
static EVALUATED_CASKS: LazyLock<Mutex<HashMap<String, Cask>>> = LazyLock::new(Default::default);

pub(super) async fn cask_from_ruby(
    owner: &str,
    tap: &str,
    token: &str,
    tap_url: Option<&str>,
    provision_ruby: bool,
) -> Result<Cask> {
    let key = format!("{owner}/{tap}/{token}\0{}", tap_url.unwrap_or_default());
    if let Some(cask) = EVALUATED_CASKS.lock().unwrap().get(&key) {
        return Ok(cask.clone());
    }
    let cask = evaluate_cask(owner, tap, token, tap_url, provision_ruby).await?;
    EVALUATED_CASKS.lock().unwrap().insert(key, cask.clone());
    Ok(cask)
}

async fn evaluate_cask(
    owner: &str,
    tap: &str,
    token: &str,
    tap_url: Option<&str>,
    provision_ruby: bool,
) -> Result<Cask> {
    validate_name(token)?;
    let tap_source = resolve_tap_source(owner, tap, tap_url).await?;
    let (source, source_path) = fetch_ruby_source(&tap_source.raw_base, "Casks", token).await?;
    let source_url = format!("{}/{source_path}", tap_source.raw_base);
    let evaluated =
        evaluate_cask_source(token, provision_ruby, tap_source, source, source_path).await;
    // A source that does not evaluate is dropped from the cache, so a broken
    // 200 from a mirror or proxy is fetched again next run instead of for good.
    if evaluated.is_err() {
        forget_immutable(&source_url);
    }
    evaluated
}

async fn evaluate_cask_source(
    token: &str,
    provision_ruby: bool,
    tap_source: TapSource,
    source: String,
    source_path: String,
) -> Result<Cask> {
    let checksum = mise_util::hash::hash_sha256_to_str(&source);
    let ruby = ruby_for_metadata(token, provision_ruby).await?;
    let mut sandbox = metadata_sandbox()?;
    sandbox
        .allow_read
        .extend(ruby_read_paths(&ruby, &super::prefix::prefix()));
    if !sandbox.allow_read.is_empty() {
        sandbox.resolve_paths(&[])?;
    }
    let mut runner = CmdLineRunner::new(&ruby)
        .arg("--disable-gems")
        .arg("-e")
        .arg(CASK_METADATA_SHIM_RB)
        .stdin_string(source)
        .envs([
            ("MISE_BREW_TOKEN", token.to_string()),
            ("MISE_BREW_SOURCE_PATH", source_path),
            ("MISE_BREW_SOURCE_CHECKSUM", checksum),
            ("MISE_BREW_TAP_COMMIT", tap_source.commit),
            ("MISE_BREW_MACOS_VERSION", macos_version()),
            ("MISE_BREW_OS", std::env::consts::OS.to_string()),
            ("MISE_BREW_ARCH", std::env::consts::ARCH.to_string()),
        ])
        .with_timeout(METADATA_TIMEOUT)
        .with_sandbox(sandbox);
    runner.apply_sandbox().await?;
    let output = runner
        .read_bounded(METADATA_MAX_OUTPUT_BYTES)
        .await
        .wrap_err_with(|| format!("failed to evaluate Casks/{token}.rb"))?;
    let cask: Cask = serde_json::from_str(&output)
        .wrap_err_with(|| format!("invalid metadata extracted from Casks/{token}.rb"))?;
    Ok(cask)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn metadata_sandbox() -> Result<SandboxConfig> {
    Ok(SandboxConfig {
        deny_read: true,
        deny_write: true,
        deny_net: true,
        deny_env: true,
        deny_process: true,
        deny_temp_write: true,
        ..Default::default()
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn metadata_sandbox() -> Result<SandboxConfig> {
    bail!(
        "evaluating third-party tap definitions is only supported inside the Linux or macOS process sandbox"
    )
}

fn macos_version() -> String {
    if cfg!(target_os = "macos") {
        mise_util::cmd::cmd("sw_vers", ["-productVersion"])
            .read()
            .map(|version| version.trim().to_string())
            .unwrap_or_default()
    } else {
        "0".to_string()
    }
}

async fn resolve_tap_source(owner: &str, tap: &str, tap_url: Option<&str>) -> Result<TapSource> {
    let raw_base = api::tap_raw_base(owner, tap, tap_url)
        .ok_or_else(|| jdx_err::err!("only GitHub tap URLs can be fetched directly"))?;
    let api_base = tap_api_base(owner, tap, tap_url)?;
    let commit = tap_head(&api_base).await?;
    Ok(TapSource {
        raw_base: pinned_raw_base(&raw_base, &commit),
        api_base,
        commit,
        checkout: None,
    })
}

fn tap_api_base(owner: &str, tap: &str, tap_url: Option<&str>) -> Result<String> {
    let (repo_owner, repo) = github_repository(owner, tap, tap_url)?;
    Ok(format!("https://api.github.com/repos/{repo_owner}/{repo}"))
}

fn pinned_raw_base(raw_base: &str, commit: &str) -> String {
    raw_base.trim_end_matches("/HEAD").to_string() + "/" + commit
}

/// Heads already looked up by this process, so every formula and cask from
/// one tap shares a single request.
type HeadCell = std::sync::Arc<tokio::sync::OnceCell<std::result::Result<String, String>>>;
static TAP_HEADS: LazyLock<Mutex<HashMap<String, HeadCell>>> = LazyLock::new(Default::default);

/// The commit at the head of the tap's default branch.
///
/// `commits/HEAD` names the default branch itself, so its name is never looked
/// up. The answer is kept on disk with its ETag and the next run asks
/// conditionally: an unchanged tap costs one 304, which GitHub does not count
/// against the rate limit.
async fn tap_head(api_base: &str) -> Result<String> {
    let cell = TAP_HEADS
        .lock()
        .unwrap()
        .entry(api_base.to_string())
        .or_default()
        .clone();
    cell.get_or_init(|| async {
        fetch_tap_head(api_base)
            .await
            .map_err(|err| format!("{err:#}"))
    })
    .await
    .clone()
    .map_err(|err| jdx_err::err!(err))
    .wrap_err("failed to resolve the tap's default branch head")
}

async fn fetch_tap_head(api_base: &str) -> Result<String> {
    use reqwest::StatusCode;
    use reqwest::header::{ACCEPT, ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH};

    let url = url::Url::parse(&format!("{api_base}/commits/HEAD"))?;
    let state_path = cache_path("tap-heads", url.as_str());
    let stored = std::fs::read_to_string(&state_path).ok().and_then(|text| {
        let (etag, sha) = text.split_once('\n')?;
        let sha = sha.trim();
        is_full_sha(sha).then(|| (etag.to_string(), sha.to_string()))
    });
    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github.sha"),
    );
    if let Some((etag, _)) = &stored
        && let Ok(etag) = HeaderValue::from_str(etag)
    {
        headers.insert(IF_NONE_MATCH, etag);
    }
    // The checked path, so a transient failure is retried and a rejected
    // credential is handled like any other GitHub request; a 304 is not an
    // error status and comes back with an empty body.
    let (status, response_headers, body) = HTTP_FETCH
        .get_bytes_with_response_headers(url.clone(), headers)
        .await?;
    if status == StatusCode::NOT_MODIFIED
        && let Some((_, sha)) = stored
    {
        return Ok(sha);
    }
    let etag = response_headers
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let sha = String::from_utf8_lossy(&body).trim().to_string();
    if !is_full_sha(&sha) {
        bail!("unexpected response for the tap's head commit: {sha:?}");
    }
    match etag {
        Some(etag) if !etag.contains('\n') => {
            store_cache_file(&state_path, url.as_str(), &format!("{etag}\n{sha}"));
        }
        _ => forget_cache_file(&state_path),
    }
    Ok(sha)
}

fn is_full_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What to ask for a tap's published API metadata (`api/formula/<name>.json`
/// or `api/cask/<token>.json` under the tap's `HEAD`), and the tap head seen
/// before asking.
pub(super) struct MetadataProbe {
    /// `None` when the tap had no metadata for it at the commit still at its
    /// head.
    pub(super) url: Option<String>,
    head: Option<String>,
}

/// Decide whether to ask for a tap's published metadata at `head_url`.
///
/// Most taps publish no API metadata at all, so without this every run would
/// pay a 404 (two, with the unauthenticated retry) before evaluating the Ruby
/// definition. Once [`remember_no_published_metadata`] has seen that 404, the
/// file is asked for again only after the tap gets a new commit. The head is
/// resolved before the probe, so a commit landing during the probe is not
/// recorded as lacking the file. A head that cannot be resolved asks as
/// before and records nothing.
pub(super) async fn published_metadata_url(
    owner: &str,
    tap: &str,
    tap_url: Option<&str>,
    head_url: &str,
) -> MetadataProbe {
    published_metadata_url_at(tap_api_base(owner, tap, tap_url), head_url).await
}

async fn published_metadata_url_at(api_base: Result<String>, head_url: &str) -> MetadataProbe {
    let head = match api_base {
        Ok(api_base) => tap_head(&api_base).await,
        Err(err) => Err(err),
    };
    let head = match head {
        Ok(head) => head,
        Err(err) => {
            debug!("brew: {err:#}; asking {head_url} for published metadata");
            return MetadataProbe {
                url: Some(head_url.to_string()),
                head: None,
            };
        }
    };
    let absent_at = std::fs::read_to_string(cache_path("tap-no-metadata", head_url)).ok();
    // A moved head is asked at `HEAD` rather than at the new commit, so a
    // mirror that `url_replacements` names for the `HEAD` path still answers.
    let url = match absent_at {
        Some(absent_at) if absent_at.trim() == head => None,
        _ => Some(head_url.to_string()),
    };
    MetadataProbe {
        url,
        head: Some(head),
    }
}

/// Record that the tap has no published metadata at `head_url`, keyed by the
/// head `probe` saw before asking, so the next commit asks again. Any `err`
/// but a 404 forgets the record instead: a failure that may be transient must
/// not keep the next run from asking.
pub(super) fn remember_no_published_metadata(
    probe: &MetadataProbe,
    head_url: &str,
    err: Option<&jdx_err::Report>,
) {
    let path = cache_path("tap-no-metadata", head_url);
    match (&probe.head, err.is_some_and(api::is_not_found)) {
        (Some(head), true) => store_cache_file(&path, head_url, head),
        (None, true) => debug!("brew: not caching missing metadata at {head_url}: no tap head"),
        (_, false) => forget_cache_file(&path),
    }
}

pub(crate) async fn ruby_is_compatible(ruby: &Path) -> bool {
    ruby_is_compatible_within(ruby, RUBY_VERSION_TIMEOUT).await
}

async fn ruby_is_compatible_within(ruby: &Path, timeout: Duration) -> bool {
    // With no pipes to read, only the process itself is waited for, not
    // whatever a wrapper left running.
    let status = tokio::process::Command::new(ruby)
        .args(["-e", "exit RUBY_VERSION.split('.').first.to_i >= 3 ? 0 : 1"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    match tokio::time::timeout(timeout, status).await {
        Ok(status) => status.is_ok_and(|status| status.success()),
        Err(_) => {
            debug!(
                "brew: not using {}, which did not report its version in time",
                ruby.display()
            );
            false
        }
    }
}

/// A Ruby 3 or newer that is already on this machine and that the metadata
/// sandbox can run: one on `PATH` (never a mise shim), else mise's own, else
/// one in the Homebrew prefix. Homebrew's `ruby` is keg-only, so a Mac that has
/// it often has no Ruby 3 on `PATH`, and a dry run, which installs nothing,
/// would otherwise stop at the first tap definition.
pub(super) async fn available_metadata_ruby() -> Result<Option<PathBuf>> {
    find_metadata_ruby(&mut vec![]).await
}

/// [`available_metadata_ruby`], adding to `refused` every Ruby 3 or newer that
/// was passed over because the sandbox cannot run it.
async fn find_metadata_ruby(refused: &mut Vec<PathBuf>) -> Result<Option<PathBuf>> {
    if let Some(ruby) = first_usable_ruby(rubies_on_path(), refused).await? {
        return Ok(Some(ruby));
    }
    // Each of these is looked up only if the ones before it will not do.
    if let Some(ruby) = first_usable_ruby(crate::host::installed_ruby().await?, refused).await? {
        return Ok(Some(ruby));
    }
    first_usable_ruby(homebrew_rubies(&super::prefix::prefix()), refused).await
}

/// Every `ruby` on `PATH` that is not a mise shim. A relative `PATH` entry is
/// made absolute, as evaluation may run from a tap checkout instead.
fn rubies_on_path() -> impl Iterator<Item = PathBuf> {
    mise_util::file::which_all_no_shims("ruby")
        .map(|ruby| std::path::absolute(&ruby).unwrap_or(ruby))
        .enumerate()
        .filter(|(position, ruby)| may_try_path_ruby(*position, ruby))
        .map(|(_, ruby)| ruby)
}

/// The first `ruby` on `PATH` is the one the user's shell runs. Going past it
/// must not run a program that another account could have replaced, wherever it
/// is or leads (see [`super::prefix::may_run`]).
fn may_try_path_ruby(position: usize, ruby: &Path) -> bool {
    position == 0 || super::prefix::may_run(ruby)
}

async fn first_usable_ruby(
    candidates: impl IntoIterator<Item = PathBuf>,
    refused: &mut Vec<PathBuf>,
) -> Result<Option<PathBuf>> {
    for ruby in candidates {
        if !ruby_is_compatible(&ruby).await {
            continue;
        }
        if sandbox_can_run(&ruby).await? {
            return Ok(Some(ruby));
        }
        if !refused.contains(&ruby) {
            refused.push(ruby);
        }
    }
    Ok(None)
}

/// Whether `ruby` starts and loads its standard library inside the metadata
/// sandbox. A version manager's shim does not, as it starts other programs, and
/// neither does a Ruby installed somewhere the sandbox cannot read, such as
/// under the home directory. A sandbox that cannot be set up at all is an
/// error, not a fault of this Ruby.
async fn sandbox_can_run(ruby: &Path) -> Result<bool> {
    let Ok(mut sandbox) = metadata_sandbox() else {
        return Ok(true);
    };
    sandbox
        .allow_read
        .extend(ruby_read_paths(ruby, &super::prefix::prefix()));
    // It refuses, for one, a path reached through a link in the working
    // directory that leads out of it.
    if !sandbox.allow_read.is_empty()
        && let Err(err) = sandbox.resolve_paths(&[])
    {
        debug!("brew: not using {}: {err:#}", ruby.display());
        return Ok(false);
    }
    // The shims load none of these, but a tap's Ruby may, so a Ruby that cannot
    // read its standard library is refused here, not midway through a tap.
    let mut runner = CmdLineRunner::new(ruby)
        .arg("--disable-gems")
        .arg("-e")
        .arg(r#"require "digest/sha2"; require "fileutils"; require "pathname""#)
        .with_timeout(METADATA_TIMEOUT)
        // A refused Ruby is not the user's error, so its complaint is not shown.
        .with_on_stderr(|line| debug!("brew: {line}"))
        .with_sandbox(sandbox);
    runner.apply_sandbox().await?;
    match runner.read_bounded(METADATA_MAX_OUTPUT_BYTES).await {
        Ok(_) => Ok(true),
        Err(err) => {
            debug!(
                "brew: not using {}, which the tap sandbox cannot run: {err:#}",
                ruby.display()
            );
            Ok(false)
        }
    }
}

/// What the metadata sandbox has to let `ruby` read beyond the paths it
/// always reads, for a Ruby in a prefix `MISE_SYSTEM_BREW_PREFIX` moved
/// somewhere else: the directory of `brew`'s portable Ruby, or else the
/// formula kegs, which a formula Ruby's libraries are linked from, however
/// `ruby` reaches it (`opt`, `bin` or `Cellar`). The rest of the prefix (its
/// configuration and data) stays out of reach.
fn ruby_read_paths(ruby: &Path, prefix: &Path) -> Vec<PathBuf> {
    let resolved = ruby.canonicalize().ok();
    let spellings = std::iter::once(ruby).chain(resolved.as_deref());
    let mut in_prefix = false;
    for spelling in spellings {
        if !spelling.starts_with(prefix) {
            continue;
        }
        in_prefix = true;
        if let Some(portable) = spelling
            .ancestors()
            .find(|dir| dir.ends_with("portable-ruby"))
        {
            return vec![portable.to_path_buf()];
        }
    }
    if in_prefix {
        vec![prefix.join("opt"), prefix.join("Cellar")]
    } else {
        vec![]
    }
}

async fn ruby_for_metadata(name: &str, provision_ruby: bool) -> Result<PathBuf> {
    let mut refused = vec![];
    if let Some(ruby) = find_metadata_ruby(&mut refused).await? {
        return Ok(ruby);
    }
    // A lookup that may not provision, such as a status query, can follow one
    // that did, so it also asks whether the Ruby mise has is one refused above.
    let mut provisioned_refused = matches!(
        crate::host::installed_ruby().await,
        Ok(Some(ruby)) if refused.contains(&ruby)
    );
    if provision_ruby {
        // It can be a Ruby already refused above, or one the config points
        // somewhere the sandbox cannot read.
        let ruby = crate::host::provision_ruby().await?;
        if let Some(ruby) = first_usable_ruby([ruby.clone()], &mut refused).await? {
            return Ok(ruby);
        }
        provisioned_refused = refused.contains(&ruby);
    }
    Err(RubyRequired {
        name: name.to_string(),
        refused,
        provisioned_refused,
    }
    .into())
}

/// A tap definition could not be evaluated because no Ruby 3 or newer that the
/// sandbox can run was available, either because this lookup was not allowed to
/// provision one or because the provisioned one would not do.
#[derive(Debug)]
pub(super) struct RubyRequired {
    pub(super) name: String,
    /// Rubies that are new enough but that the tap sandbox cannot run.
    pub(super) refused: Vec<PathBuf>,
    /// The Ruby mise provisioned is one of `refused`.
    pub(super) provisioned_refused: bool,
}

impl std::fmt::Display for RubyRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let remedy = if self.provisioned_refused {
            "the one mise provides does not run in the tap sandbox, so install a compatible Ruby yourself"
        } else {
            "mise installs one when it applies packages (not with --dry-run), or install a compatible Ruby yourself"
        };
        write!(
            f,
            "evaluating the tap definition for {} requires Ruby 3 or newer; {remedy}",
            self.name
        )?;
        if !self.refused.is_empty() {
            let refused = self.refused.iter().map(|ruby| ruby.display().to_string());
            write!(
                f,
                " (the tap sandbox cannot run {})",
                refused.collect::<Vec<_>>().join(", ")
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for RubyRequired {}

impl RubyRequired {
    /// Whether `err` failed only for want of a Ruby to evaluate a tap definition.
    pub(super) fn caused(err: &jdx_err::Report) -> bool {
        err.chain().any(|cause| cause.is::<Self>())
    }
}

/// The tap has no definition for the formula, which may have moved to
/// another tap (see [`tap_migration`]).
#[derive(Debug)]
pub(super) struct MissingTapFormula {
    name: String,
    location: String,
}

impl std::fmt::Display for MissingTapFormula {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "tap has no formula named '{}' in {}",
            self.name, self.location
        )
    }
}

impl std::error::Error for MissingTapFormula {}

impl MissingTapFormula {
    pub(super) fn caused(err: &jdx_err::Report) -> bool {
        err.chain().any(|cause| cause.is::<Self>())
    }
}

/// Where a tap's `tap_migrations.json` says one of its formulae went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TapMigration {
    /// `owner/repo`, as Homebrew names a tap (`homebrew/core`, `openai/tools`)
    pub(super) tap: String,
    pub(super) name: String,
}

impl TapMigration {
    pub(super) fn is_core(&self) -> bool {
        self.tap == "homebrew/core"
    }

    /// Homebrew moves a formula that became a cask to `homebrew/cask`.
    pub(super) fn is_cask(&self) -> bool {
        self.tap == "homebrew/cask"
    }

    pub(super) fn full_name(&self) -> String {
        format!("{}/{}", self.tap, self.name)
    }
}

/// Where `name` went, when the tap no longer has it and its
/// `tap_migrations.json` names a new home, as `brew` follows it.
///
/// The file is read at the commit the formula lookup used, so the answer is
/// cached like the tap's other files. A tap without the file has no
/// migrations.
pub(super) async fn tap_migration(
    owner: &str,
    tap: &str,
    name: &str,
    tap_url: Option<&str>,
) -> Result<Option<TapMigration>> {
    let tap_source = resolve_tap_source(owner, tap, tap_url).await?;
    tap_migration_at(&tap_source.raw_base, name).await
}

/// [`tap_migration`] in the tap whose files are under `raw_base`, pinned to a
/// commit.
async fn tap_migration_at(raw_base: &str, name: &str) -> Result<Option<TapMigration>> {
    let url = ruby_source_url(raw_base, "tap_migrations.json");
    let text = match immutable_text(url).await {
        Ok(text) => text,
        Err(err) if api::is_not_found(&err) => return Ok(None),
        Err(err) => return Err(err).wrap_err("failed to fetch the tap's tap_migrations.json"),
    };
    parse_tap_migration(&text, name)
}

/// The entry for `name` in a `tap_migrations.json`, which maps a name to the
/// tap it moved to (`"openai/tools"`), or to the tap and its new name there
/// (`"openai/tools/tart"`). Tap names are matched as Homebrew's `Tap.fetch`
/// matches them: case-insensitively, with or without the repository's
/// `homebrew-` prefix.
fn parse_tap_migration(text: &str, name: &str) -> Result<Option<TapMigration>> {
    let migrations: HashMap<String, String> = mise_util::http::parse_json(text.as_bytes())
        .wrap_err("invalid tap_migrations.json in the tap")?;
    let Some(target) = migrations.get(name) else {
        return Ok(None);
    };
    let mut parts = target.splitn(3, '/');
    let (Some(owner), Some(repo)) = (parts.next(), parts.next()) else {
        bail!("tap_migrations.json moves '{name}' to '{target}', which is not a tap");
    };
    let owner = owner.to_lowercase();
    let repo = repo.to_lowercase();
    let repo = repo.strip_prefix("homebrew-").unwrap_or(&repo).to_string();
    if owner.is_empty() || repo.is_empty() {
        bail!("tap_migrations.json moves '{name}' to '{target}', which is not a tap");
    }
    let new_name = parts.next().unwrap_or(name);
    validate_name(new_name)
        .wrap_err_with(|| format!("tap_migrations.json moves '{name}' to '{target}'"))?;
    Ok(Some(TapMigration {
        tap: format!("{owner}/{repo}"),
        name: new_name.to_string(),
    }))
}

/// A Ruby 3 or newer that Homebrew keeps in its prefix but not on `PATH`: the
/// keg-only `ruby` formula (or a versioned `ruby@N`), or the portable Ruby
/// `brew` itself runs on. Checking its version runs it, so only a Ruby that no
/// other account can replace is listed (see [`super::prefix::may_run`]).
fn homebrew_rubies(prefix: &Path) -> impl Iterator<Item = PathBuf> {
    homebrew_ruby_candidates(prefix)
        .into_iter()
        .filter(|ruby| ruby.is_file() && super::prefix::may_run(ruby))
}

/// Every candidate is checked for a compatible version, so the order only
/// prefers the unversioned formula, then keeps the result the same from run
/// to run.
fn homebrew_ruby_candidates(prefix: &Path) -> Vec<PathBuf> {
    let mut candidates = vec![prefix.join("opt/ruby/bin/ruby")];
    let mut versioned = std::fs::read_dir(prefix.join("opt"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("ruby@"))
        .map(|entry| entry.path().join("bin/ruby"))
        .collect::<Vec<_>>();
    versioned.sort();
    candidates.extend(versioned);
    // `brew` keeps its repository in the prefix on macOS, and in a
    // `Homebrew` directory under it on Linux.
    for repository in [prefix.to_path_buf(), prefix.join("Homebrew")] {
        candidates.push(repository.join("Library/Homebrew/vendor/portable-ruby/current/bin/ruby"));
    }
    candidates
}

fn github_repository<'a>(
    owner: &'a str,
    tap: &'a str,
    tap_url: Option<&'a str>,
) -> Result<(&'a str, String)> {
    let Some(url) = tap_url else {
        return Ok((owner, format!("homebrew-{tap}")));
    };
    let normalized = url.trim_end_matches('/').trim_end_matches(".git");
    let rest = normalized
        .strip_prefix("https://github.com/")
        .ok_or_else(|| jdx_err::err!("only GitHub tap URLs can be fetched directly"))?;
    let mut parts = rest.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(repo_owner), Some(repo), None) if !repo_owner.is_empty() && !repo.is_empty() => {
            Ok((repo_owner, repo.to_string()))
        }
        _ => bail!("invalid GitHub tap URL '{url}'"),
    }
}

async fn fetch_formula_source(tap_source: &TapSource, name: &str) -> Result<(String, String)> {
    let root_tree: GithubTree = immutable_json(format!(
        "{}/git/trees/{}",
        tap_source.api_base, tap_source.commit
    ))
    .await
    .wrap_err("failed to inspect tap formula directories")?;
    if root_tree.truncated {
        bail!("tap repository tree was truncated");
    }

    let (directory, formula_tree) =
        if let Some((directory, sha)) = active_formula_directory(&root_tree) {
            let tree: GithubTree = immutable_json(format!(
                "{}/git/trees/{sha}?recursive=1",
                tap_source.api_base
            ))
            .await
            .wrap_err_with(|| format!("failed to inspect tap {directory} directory"))?;
            if tree.truncated {
                bail!("tap {directory} directory tree was truncated");
            }
            (directory, tree)
        } else {
            ("", root_tree)
        };

    let source_path = formula_source_path(directory, &formula_tree, name).ok_or_else(|| {
        let location = if directory.is_empty() {
            "repository root"
        } else {
            directory
        };
        MissingTapFormula {
            name: name.to_string(),
            location: location.to_string(),
        }
    })?;
    let source = immutable_text(ruby_source_url(&tap_source.raw_base, &source_path))
        .await
        .wrap_err_with(|| format!("failed to fetch tap formula {source_path}"))?;
    Ok((source, source_path))
}

fn active_formula_directory(tree: &GithubTree) -> Option<(&'static str, String)> {
    ["Formula", "HomebrewFormula"]
        .into_iter()
        .find_map(|directory| {
            tree.tree
                .iter()
                .find(|entry| entry.kind == "tree" && entry.path == directory)
                .map(|entry| (directory, entry.sha.clone()))
        })
}

fn formula_source_path(directory: &str, tree: &GithubTree, name: &str) -> Option<String> {
    let filename = format!("{name}.rb");
    tree.tree
        .iter()
        .filter(|entry| entry.kind == "blob")
        .filter(|entry| !directory.is_empty() || !entry.path.contains('/'))
        // Homebrew's glob excludes dotfiles and hidden directories.
        .filter(|entry| !entry.path.split('/').any(|part| part.starts_with('.')))
        .filter(|entry| entry.path.rsplit('/').next() == Some(filename.as_str()))
        // Tap#formula_files_by_name prefers the longest path (Ruby character
        // length, not depth), keeping the first lexically sorted glob match on ties.
        .min_by_key(|entry| (std::cmp::Reverse(entry.path.chars().count()), &entry.path))
        .map(|entry| {
            if directory.is_empty() {
                entry.path.clone()
            } else {
                format!("{directory}/{}", entry.path)
            }
        })
}

/// Encode each repository path component without turning directory separators into data.
/// Whether a formula reads other files from its tap, which only resolve when
/// it is loaded from a checkout of that tap rather than from its text alone.
pub(super) fn needs_tap_checkout(source: &str) -> bool {
    source.contains("require_relative")
}

/// `<owner>` and `<repo>` of a `raw.githubusercontent.com` base.
fn raw_base_repository(raw_base: &str) -> Option<(&str, &str)> {
    let mut parts = raw_base
        .strip_prefix("https://raw.githubusercontent.com/")?
        // `<owner>/<repo>`, optionally followed by `HEAD` or a commit.
        .split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    [owner, repo]
        .iter()
        .all(|part| !part.is_empty() && !part.starts_with('.'))
        .then_some((owner, repo))
}

/// The `HOMEBREW_LIBRARY` mise offers a tap cask's `run` steps: a directory
/// holding only that tap, at `commit`, where Homebrew would have cloned it.
pub(super) fn tap_library_dir(raw_base: &str, commit: &str) -> Option<PathBuf> {
    let (owner, repo) = raw_base_repository(raw_base)?;
    let dir = mise_util::dirs::CACHE
        .join("system-brew")
        .join("tap-library")
        .join(format!("{owner}-{repo}-{commit}"));
    // Absolute, so a script can still use it after changing directory. If that
    // fails, keep the path: `None` would skip the checkout without a word.
    Some(std::path::absolute(&dir).unwrap_or(dir))
}

/// Fill [`tap_library_dir`] with a checkout of the tap.
pub(super) async fn tap_library(
    raw_base: &str,
    commit: &str,
    tap_name: Option<&(String, String)>,
    pr: Option<&dyn mise_ui::progress_report::SingleReport>,
) -> Result<()> {
    // A relative `MISE_CACHE_DIR` would otherwise leave links that dangle.
    let checkout = std::path::absolute(tap_checkout(raw_base, commit, pr).await?)?;
    let (Some(library), Some(repository)) = (
        tap_library_dir(raw_base, commit),
        raw_base_repository(raw_base),
    ) else {
        bail!("only GitHub taps can be checked out: {raw_base}");
    };
    for (owner, repo) in tap_library_names(repository, tap_name) {
        let owner_dir = library.join("Taps").join(owner);
        mise_util::file::create_dir_all(&owner_dir)?;
        mise_util::file::make_symlink(&checkout, &owner_dir.join(repo))?;
    }
    Ok(())
}

/// The `Taps/<owner>/<repo>` directories a tap's scripts may look for
/// themselves under: its repository, and the name it was requested by.
fn tap_library_names(
    repository: (&str, &str),
    tap_name: Option<&(String, String)>,
) -> Vec<(String, String)> {
    // Homebrew's directory names are lowercase and always `homebrew-<tap>`.
    let directory = |owner: &str, repo: &str| {
        let repo = repo.to_lowercase();
        let repo = if repo.starts_with("homebrew-") {
            repo
        } else {
            format!("homebrew-{repo}")
        };
        (owner.to_lowercase(), repo)
    };
    let mut names = vec![directory(repository.0, repository.1)];
    if let Some((owner, tap)) = tap_name {
        let requested = directory(owner, tap);
        if !names.contains(&requested) {
            names.push(requested);
        }
    }
    names
}

/// A checkout of the tap at `commit`, downloaded once and cached. Homebrew
/// loads a formula by its path inside the tap, so a `require_relative` finds
/// the tap's own files; mise evaluates and builds from the same layout.
///
/// `raw_base` is the tap's `raw.githubusercontent.com` base, as
/// [`api::tap_raw_base`] returns it.
pub(super) async fn tap_checkout(
    raw_base: &str,
    commit: &str,
    pr: Option<&dyn mise_ui::progress_report::SingleReport>,
) -> Result<PathBuf> {
    use mise_util::file::{self, ExtractOptions, ExtractionFormat};

    if !is_full_sha(commit) {
        bail!("tap commit '{commit}' is not a full commit SHA");
    }
    let (owner, repo) = raw_base_repository(raw_base)
        .ok_or_else(|| jdx_err::err!("only GitHub taps can be checked out: {raw_base}"))?;
    let cache = mise_util::dirs::CACHE.join("system-brew").join("tap");
    let dest = cache.join(format!("{owner}-{repo}-{commit}"));
    if dest.is_dir() {
        return Ok(dest);
    }
    // Each caller works in its own paths: formulae from one tap are evaluated
    // concurrently, and a shared archive or staging directory would be deleted
    // or half-written under another caller.
    let unique = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    );
    // A private tap's files must stay unreadable to other local users, like
    // its cached sources.
    create_owner_only_dir(&cache)?;
    let archive = cache.join(format!("{owner}-{repo}-{commit}.{unique}.tar.gz"));
    // The API host is the one mise sends the GitHub token to, so a private tap
    // downloads like its tree and formula files do.
    let url = format!("https://api.github.com/repos/{owner}/{repo}/tarball/{commit}");
    HTTP_FETCH
        .download_file(&url, &archive, pr)
        .await
        .wrap_err_with(|| format!("failed to download tap {owner}/{repo}"))?;
    // Extracted beside the destination and renamed into place, so an
    // interrupted run never leaves a partial checkout that reads as complete.
    let staging = cache.join(format!("{owner}-{repo}-{commit}.{unique}.partial"));
    file::create_dir_all(&staging)?;
    let opts = ExtractOptions {
        strip_components: 1,
        ..Default::default()
    };
    if let Err(err) = file::extract_archive(&archive, &staging, ExtractionFormat::TarGz, &opts) {
        let _ = file::remove_all(&staging);
        let _ = file::remove_all(&archive);
        return Err(err).wrap_err_with(|| format!("failed to extract tap {owner}/{repo}"));
    }
    if let Err(err) = std::fs::rename(&staging, &dest) {
        // Another process may have finished the same checkout first.
        if !dest.is_dir() {
            return Err(err).wrap_err("failed to install the tap checkout");
        }
        file::remove_all(&staging)?;
    }
    file::remove_all(&archive)?;
    Ok(dest)
}

pub(super) fn ruby_source_url(raw_base: &str, source_path: &str) -> String {
    let encoded_path = source_path
        .split('/')
        .map(urlencoding::encode)
        .collect::<Vec<_>>()
        .join("/");
    format!("{raw_base}/{encoded_path}")
}

/// The paths a tap may keep `name` under: at the top of `directory`, or in a
/// subdirectory named after its first character (homebrew-cask shards that way).
/// The shard is a whole character, not a byte, so a token that starts with a
/// multibyte character does not split it.
fn ruby_source_candidates(directory: &str, name: &str) -> Vec<String> {
    let mut paths = vec![format!("{directory}/{name}.rb")];
    if let Some(first) = name.chars().next() {
        paths.push(format!("{directory}/{first}/{name}.rb"));
    }
    paths
}

async fn fetch_ruby_source(
    raw_base: &str,
    directory: &str,
    name: &str,
) -> Result<(String, String)> {
    let paths = ruby_source_candidates(directory, name);
    // A cached hit on the second spelling must not cost a 404 on the first.
    for path in &paths {
        if let Some(source) = cached_immutable(&format!("{raw_base}/{path}")) {
            return Ok((source, path.clone()));
        }
    }
    let mut last_error = None;
    for path in paths {
        match immutable_text(format!("{raw_base}/{path}")).await {
            Ok(source) => return Ok((source, path)),
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap()).wrap_err_with(|| format!("tap has no {directory}/{name}.rb"))
}

/// Where a sha-addressed response is kept.
///
/// Every URL routed here names a commit or tree sha (`git/trees/<sha>`, or a
/// raw file under `raw_base`, which `resolve_tap_source` pins to the commit),
/// so its body can never change and needs no revalidation. Caching them on disk
/// turns an unchanged tap into one conditional `commits/HEAD` request per run
/// instead of the full walk down to the Ruby file. The head itself is still
/// asked every time, so a new tap commit is seen at once.
///
/// Keyed by the URL after `url_replacements`, like the bulk index, so changing
/// a mirror changes where the next run reads from.
fn immutable_cache_path(url: &str) -> PathBuf {
    cache_path("taps", url)
}

/// A file under the brew cache's `subdir`, named for `url` after
/// `url_replacements`.
fn cache_path(subdir: &str, url: &str) -> PathBuf {
    let source = match url::Url::parse(url) {
        Ok(mut parsed) => {
            mise_util::http::apply_url_replacements(&mut parsed);
            parsed.to_string()
        }
        Err(_) => url.to_string(),
    };
    mise_util::dirs::CACHE
        .join("system-brew")
        .join(subdir)
        .join(mise_util::hash::hash_sha256_to_str(&source))
}

fn forget_cache_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

fn forget_immutable(url: &str) {
    forget_cache_file(&immutable_cache_path(url));
}

fn cached_immutable(url: &str) -> Option<String> {
    std::fs::read_to_string(immutable_cache_path(url)).ok()
}

async fn immutable_text(url: String) -> Result<String> {
    if let Some(text) = cached_immutable(&url) {
        return Ok(text);
    }
    let text = HTTP_FETCH.get_text_cached(url.as_str()).await?;
    store_immutable(&url, &text);
    Ok(text)
}

/// Parsed before it is stored, and a stored copy that does not parse is fetched
/// again, so a malformed 200 cannot pin this sha to an error for good.
async fn immutable_json<T: serde::de::DeserializeOwned>(url: String) -> Result<T> {
    if let Some(value) =
        cached_immutable(&url).and_then(|text| mise_util::http::parse_json(text.as_bytes()).ok())
    {
        return Ok(value);
    }
    let text = HTTP_FETCH.get_text_cached(url.as_str()).await?;
    let value = mise_util::http::parse_json(text.as_bytes())?;
    store_immutable(&url, &text);
    Ok(value)
}

fn store_immutable(url: &str, text: &str) {
    store_cache_file(&immutable_cache_path(url), url, text);
}

fn store_cache_file(path: &Path, url: &str, text: &str) {
    // Best effort: a cache that cannot be written costs the next run a request,
    // never this one its answer.
    if let Err(err) = path
        .parent()
        .map_or(Ok(()), create_owner_only_dir)
        .and_then(|()| mise_util::file::write_atomic(path, text))
    {
        debug!("brew: could not cache {url}: {err:#}");
    }
}

/// A private tap is fetched with the GitHub token, so its cached sources must
/// stay unreadable to other local users.
fn create_owner_only_dir(dir: &Path) -> Result<()> {
    mise_util::file::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.contains(['/', '\\', '\0'])
        || name == "."
        || name == ".."
        || PathBuf::from(name).components().count() != 1
    {
        bail!("invalid tap formula name '{name}'");
    }
    Ok(())
}

/// a ruby that can run the brew shims (>= 3), for tests that execute them.
/// Those tests skip when there is none, unless `MISE_TEST_REQUIRE_RUBY` is set,
/// as CI does so that they cannot pass without running.
#[cfg(test)]
pub(super) async fn test_ruby() -> Result<Option<PathBuf>> {
    let ruby = available_metadata_ruby().await?;
    if ruby.is_none() && std::env::var_os("MISE_TEST_REQUIRE_RUBY").is_some() {
        bail!("MISE_TEST_REQUIRE_RUBY is set, but the metadata sandbox can run no Ruby 3 or newer");
    }
    Ok(ruby)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The status query wraps the error in the cask's context; a missing Ruby
    /// must still be recognised so a real apply provisions one first.
    #[test]
    fn ruby_required_is_found_through_wrapped_errors() {
        let err = jdx_err::Report::from(RubyRequired {
            name: "otel-desktop-viewer".to_string(),
            refused: vec![],
            provisioned_refused: false,
        })
        .wrap_err("mise could not evaluate Casks/otel-desktop-viewer.rb");
        assert!(RubyRequired::caused(&err));
        assert!(!RubyRequired::caused(&jdx_err::err!("tap is down")));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn ignores_mise_shim_when_selecting_system_ruby() -> Result<()> {
        const CHILD_ENV: &str = "MISE_TEST_TAP_RUBY_SELECTION_CHILD";
        const EXPECTED_RUBY_ENV: &str = "MISE_TEST_TAP_EXPECTED_RUBY";

        if std::env::var_os(CHILD_ENV).is_some() {
            let expected = PathBuf::from(std::env::var_os(EXPECTED_RUBY_ENV).unwrap());
            let found: Vec<_> = rubies_on_path().collect();
            assert_eq!(found, [expected]);
            return Ok(());
        }

        let temp = tempfile::tempdir()?;
        // Resolved, as the working directory a relative entry is joined to is.
        let root = temp.path().canonicalize()?;
        let data_dir = root.join("data");
        let shims_dir = data_dir.join("shims");
        let bin_dir = root.join("bin");
        mise_util::file::create_dir_all(&shims_dir)?;
        mise_util::file::create_dir_all(&bin_dir)?;

        let shim_ruby = shims_dir.join("ruby");
        let system_ruby = bin_dir.join("ruby");
        for ruby in [&shim_ruby, &system_ruby] {
            mise_util::file::write(ruby, "#!/bin/sh\nexit 0\n")?;
            mise_util::file::make_executable(ruby)?;
        }

        let path = std::env::join_paths([shims_dir.as_path(), Path::new("bin")])?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "brew::tap::tests::ignores_mise_shim_when_selecting_system_ruby",
            ])
            .current_dir(&root)
            .env(CHILD_ENV, "1")
            .env(EXPECTED_RUBY_ENV, &system_ruby)
            .env("MISE_DATA_DIR", &data_dir)
            .env("MISE_SHIMS_DIR", &shims_dir)
            .env("PATH", path)
            .output()?;
        assert!(
            output.status.success(),
            "child test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // A filter that matches nothing also exits successfully, which would skip the check.
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "child test did not run:\nstdout:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
        Ok(())
    }

    /// A version manager's shim is a script that starts other programs, which
    /// the sandbox refuses, so the next Ruby is used instead.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn skips_a_ruby_the_sandbox_cannot_run() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let temp = tempfile::tempdir()?;
        let shim = temp.path().join("ruby");
        mise_util::file::write(
            &shim,
            format!("#!/bin/sh\nexec '{}' \"$@\"\n", ruby.display()),
        )?;
        mise_util::file::make_executable(&shim)?;
        assert!(ruby_is_compatible(&shim).await);

        let mut refused = vec![];
        let found = first_usable_ruby([shim.clone(), ruby.clone()], &mut refused).await?;
        assert_eq!(found, Some(ruby));
        assert_eq!(refused, std::slice::from_ref(&shim));
        let mut err = RubyRequired {
            name: "tool".to_string(),
            refused,
            provisioned_refused: false,
        };
        let message = err.to_string();
        assert!(
            message.ends_with(&format!("(the tap sandbox cannot run {})", shim.display())),
            "{message}"
        );
        assert!(message.contains("mise installs one"), "{message}");
        err.provisioned_refused = true;
        let message = err.to_string();
        assert!(!message.contains("mise installs one"), "{message}");
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn gives_up_on_a_ruby_that_does_not_answer() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let ruby = temp.path().join("ruby");
        mise_util::file::write(&ruby, "#!/bin/sh\nexec sleep 30\n")?;
        mise_util::file::make_executable(&ruby)?;
        let started = std::time::Instant::now();
        assert!(!ruby_is_compatible_within(&ruby, Duration::from_millis(100)).await);
        assert!(started.elapsed() < Duration::from_secs(10));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn passes_over_a_later_ruby_others_can_replace() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let mode =
            |dir: &Path, mode| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode));
        let [safe, open] = ["safe", "open"].map(|dir| root.join(dir));
        for dir in [&safe, &open] {
            mise_util::file::create_dir_all(dir)?;
            mode(dir, 0o755)?;
        }
        mode(&root, 0o700)?;
        let ruby = safe.join("ruby");
        mise_util::file::write(&ruby, "#!/bin/sh\n")?;
        mode(&ruby, 0o755)?;
        assert!(may_try_path_ruby(1, &ruby));

        // a link out of a safe directory, through one anyone can write to
        // and back again
        let hop = open.join("ruby");
        std::os::unix::fs::symlink(&ruby, &hop)?;
        let alias = safe.join("ruby-alias");
        std::os::unix::fs::symlink(&hop, &alias)?;
        mode(&open, 0o777)?;
        assert!(may_try_path_ruby(0, &alias));
        assert!(!may_try_path_ruby(1, &alias));
        Ok(())
    }

    #[test]
    fn shards_ruby_source_by_first_character() {
        assert_eq!(
            ruby_source_candidates("Casks", "firefox"),
            ["Casks/firefox.rb", "Casks/f/firefox.rb"]
        );
        // A token that starts with a multibyte character must not panic.
        assert_eq!(
            ruby_source_candidates("Casks", "éclair"),
            ["Casks/éclair.rb", "Casks/é/éclair.rb"]
        );
        assert_eq!(
            ruby_source_candidates("Formula", "日本語"),
            ["Formula/日本語.rb", "Formula/日/日本語.rb"]
        );
    }

    #[test]
    fn rejects_unsafe_formula_names() {
        for name in ["", ".", "..", "../oops", "a/b", "a\\b"] {
            assert!(validate_name(name).is_err(), "accepted {name:?}");
        }
        assert!(validate_name("foo@2").is_ok());
    }

    #[test]
    fn resolves_default_and_explicit_github_repositories() -> Result<()> {
        assert_eq!(
            github_repository("acme", "tools", None)?,
            ("acme", "homebrew-tools".to_string())
        );
        assert_eq!(
            github_repository(
                "acme",
                "tools",
                Some("https://github.com/example/custom.git")
            )?,
            ("example", "custom".to_string())
        );
        Ok(())
    }

    fn github_tree(entries: &[(&str, &str)]) -> GithubTree {
        GithubTree {
            tree: entries
                .iter()
                .map(|(path, kind)| GithubTreeEntry {
                    path: (*path).to_string(),
                    sha: format!("{path}-sha"),
                    kind: (*kind).to_string(),
                })
                .collect(),
            truncated: false,
        }
    }

    #[test]
    fn discovers_supported_formula_layouts() {
        for (directory, path, expected) in [
            ("Formula", "foo.rb", "Formula/foo.rb"),
            ("Formula", "f/foo.rb", "Formula/f/foo.rb"),
            ("HomebrewFormula", "foo.rb", "HomebrewFormula/foo.rb"),
            (
                "HomebrewFormula",
                "nested/foo.rb",
                "HomebrewFormula/nested/foo.rb",
            ),
            ("", "foo.rb", "foo.rb"),
        ] {
            let tree = github_tree(&[(path, "blob")]);
            assert_eq!(
                formula_source_path(directory, &tree, "foo").as_deref(),
                Some(expected)
            );
        }

        let root = github_tree(&[("nested/foo.rb", "blob")]);
        assert_eq!(formula_source_path("", &root, "foo"), None);
    }

    #[test]
    fn selects_formula_directory_in_homebrew_order() {
        let root = github_tree(&[
            ("HomebrewFormula", "tree"),
            ("Formula", "tree"),
            ("foo.rb", "blob"),
        ]);
        assert_eq!(
            active_formula_directory(&root),
            Some(("Formula", "Formula-sha".to_string()))
        );

        let root = github_tree(&[("HomebrewFormula", "tree"), ("foo.rb", "blob")]);
        assert_eq!(
            active_formula_directory(&root),
            Some(("HomebrewFormula", "HomebrewFormula-sha".to_string()))
        );

        let root = github_tree(&[("foo.rb", "blob")]);
        assert_eq!(active_formula_directory(&root), None);
    }

    #[test]
    fn does_not_fall_through_from_selected_formula_directory() {
        let root = github_tree(&[("Formula", "tree"), ("foo.rb", "blob")]);
        assert_eq!(
            active_formula_directory(&root),
            Some(("Formula", "Formula-sha".to_string()))
        );

        let formula_tree = github_tree(&[("bar.rb", "blob")]);
        assert_eq!(formula_source_path("Formula", &formula_tree, "foo"), None);
    }

    #[test]
    fn prefers_more_specific_nested_formula_path() {
        let tree = github_tree(&[("foo.rb", "blob"), ("nested/foo.rb", "blob")]);
        assert_eq!(
            formula_source_path("Formula", &tree, "foo").as_deref(),
            Some("Formula/nested/foo.rb")
        );
    }

    #[test]
    fn resolves_duplicate_formula_paths_like_homebrew() {
        for (paths, expected) in [
            (["a/foo.rb", "b/foo.rb"], "a/foo.rb"),
            (["b/foo.rb", "a/foo.rb"], "a/foo.rb"),
            (
                ["long-directory-name/foo.rb", "a/b/foo.rb"],
                "long-directory-name/foo.rb",
            ),
            (["éé/foo.rb", "abc/foo.rb"], "abc/foo.rb"),
        ] {
            for directory in ["Formula", "HomebrewFormula"] {
                let tree = github_tree(&paths.map(|path| (path, "blob")));
                assert_eq!(
                    formula_source_path(directory, &tree, "foo"),
                    Some(format!("{directory}/{expected}"))
                );
            }
        }
    }

    #[test]
    fn ignores_hidden_formula_paths_like_homebrew_globs() {
        for directory in ["Formula", "HomebrewFormula", ""] {
            let tree = github_tree(&[
                ("foo.rb", "blob"),
                (".hidden/foo.rb", "blob"),
                ("nested/.hidden/foo.rb", "blob"),
                (".foo.rb", "blob"),
            ]);
            let expected = if directory.is_empty() {
                "foo.rb".to_string()
            } else {
                format!("{directory}/foo.rb")
            };
            assert_eq!(formula_source_path(directory, &tree, "foo"), Some(expected));
            assert_eq!(formula_source_path(directory, &tree, ".foo"), None);
        }
    }

    const HEAD_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HEAD_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    async fn mock_head(server: &mut mockito::Server, repo: &str, sha: &str) -> String {
        let api_base = format!("{}/repos/{repo}", server.url());
        // A port reused from an earlier run must not answer from its cache.
        forget_cache_file(&cache_path(
            "tap-heads",
            &format!("{api_base}/commits/HEAD"),
        ));
        server
            .mock("GET", format!("/repos/{repo}/commits/HEAD").as_str())
            .with_header("etag", &format!("\"{sha}\""))
            .with_body(sha)
            .create_async()
            .await;
        api_base
    }

    #[tokio::test]
    async fn asks_for_an_unchanged_tap_head_conditionally() -> Result<()> {
        let mut server = mockito::Server::new_async().await;
        let api_base = format!("{}/repos/o/homebrew-t", server.url());
        forget_cache_file(&cache_path(
            "tap-heads",
            &format!("{api_base}/commits/HEAD"),
        ));
        let fresh = server
            .mock("GET", "/repos/o/homebrew-t/commits/HEAD")
            .match_header("accept", "application/vnd.github.sha")
            .match_header("if-none-match", mockito::Matcher::Missing)
            .with_header("etag", "\"e1\"")
            .with_body(HEAD_A)
            .expect(1)
            .create_async()
            .await;
        let unchanged = server
            .mock("GET", "/repos/o/homebrew-t/commits/HEAD")
            .match_header("if-none-match", "\"e1\"")
            .with_status(304)
            .expect(1)
            .create_async()
            .await;

        assert_eq!(fetch_tap_head(&api_base).await?, HEAD_A);
        assert_eq!(fetch_tap_head(&api_base).await?, HEAD_A);
        fresh.assert_async().await;
        unchanged.assert_async().await;
        Ok(())
    }

    #[tokio::test]
    async fn skips_published_metadata_a_tap_lacked_at_its_head() -> Result<()> {
        let mut server = mockito::Server::new_async().await;
        let unchanged = mock_head(&mut server, "o/homebrew-same", HEAD_A).await;
        let moved = mock_head(&mut server, "o/homebrew-moved", HEAD_B).await;
        let head_url = format!("{}/raw/HEAD/api/formula/foo.json", server.url());
        forget_cache_file(&cache_path("tap-no-metadata", &head_url));
        let not_found = jdx_err::err!("HTTP status client error (404 Not Found) for url");
        let unavailable = jdx_err::err!("HTTP status server error (503 Service Unavailable)");

        let probe = published_metadata_url_at(Ok(unchanged.clone()), &head_url).await;
        assert_eq!(probe.url, Some(head_url.clone()));
        remember_no_published_metadata(&probe, &head_url, Some(&not_found));
        assert_eq!(
            published_metadata_url_at(Ok(unchanged.clone()), &head_url)
                .await
                .url,
            None
        );
        // A new commit may have published it.
        let probe = published_metadata_url_at(Ok(moved.clone()), &head_url).await;
        assert_eq!(probe.url, Some(head_url.clone()));
        // The record names the head seen before the probe, whatever the tap's
        // head is by the time the 404 arrives.
        remember_no_published_metadata(&probe, &head_url, Some(&not_found));
        assert_eq!(
            published_metadata_url_at(Ok(moved), &head_url).await.url,
            None
        );
        assert_eq!(
            published_metadata_url_at(Ok(unchanged.clone()), &head_url)
                .await
                .url,
            Some(head_url.clone())
        );
        // A failure that may pass does not keep the next run from asking.
        let probe = published_metadata_url_at(Ok(unchanged.clone()), &head_url).await;
        remember_no_published_metadata(&probe, &head_url, Some(&not_found));
        remember_no_published_metadata(&probe, &head_url, Some(&unavailable));
        assert_eq!(
            published_metadata_url_at(Ok(unchanged), &head_url)
                .await
                .url,
            Some(head_url.clone())
        );
        // Without a known head nothing is recorded.
        let probe = published_metadata_url_at(Err(jdx_err::err!("no repo")), &head_url).await;
        assert_eq!(probe.url, Some(head_url.clone()));
        remember_no_published_metadata(&probe, &head_url, Some(&not_found));
        assert!(!cache_path("tap-no-metadata", &head_url).exists());
        Ok(())
    }

    #[tokio::test]
    async fn fetches_pinned_formula_from_selected_directory() -> Result<()> {
        for directory in ["Formula", "HomebrewFormula", ""] {
            let mut server = mockito::Server::new_async().await;
            let tap_source = TapSource {
                api_base: format!("{}/api/{directory}", server.url()),
                raw_base: format!("{}/raw/{directory}/deadbeef", server.url()),
                commit: "deadbeef".to_string(),
                checkout: None,
            };
            let (root_entries, source_path, encoded_path) = if directory.is_empty() {
                (
                    serde_json::json!([
                        {"path": "foo.rb", "type": "blob", "sha": "foo-sha"},
                        {"path": "nested", "type": "tree", "sha": "nested-sha"}
                    ]),
                    "foo.rb".to_string(),
                    "foo.rb".to_string(),
                )
            } else {
                (
                    serde_json::json!([
                        {"path": directory, "type": "tree", "sha": "selected-sha"},
                        {"path": "missing.rb", "type": "blob", "sha": "missing-sha"}
                    ]),
                    format!("{directory}/café #?%/foo.rb"),
                    format!("{directory}/caf%C3%A9%20%23%3F%25/foo.rb"),
                )
            };
            let root = server
                .mock(
                    "GET",
                    format!("/api/{directory}/git/trees/deadbeef").as_str(),
                )
                .with_body(serde_json::json!({"tree": root_entries}).to_string())
                .create_async()
                .await;
            let subtree = server
                .mock(
                    "GET",
                    format!("/api/{directory}/git/trees/selected-sha").as_str(),
                )
                .match_query(mockito::Matcher::UrlEncoded("recursive".into(), "1".into()))
                .with_body(
                    serde_json::json!({"tree": [
                        {"path": "café #?%/foo.rb", "type": "blob", "sha": "foo-sha"}
                    ]})
                    .to_string(),
                )
                .expect(usize::from(!directory.is_empty()))
                .create_async()
                .await;
            let raw = server
                .mock(
                    "GET",
                    format!("/raw/{directory}/deadbeef/{encoded_path}").as_str(),
                )
                .with_body("class Foo < Formula; end")
                .create_async()
                .await;

            assert_eq!(
                fetch_formula_source(&tap_source, "foo").await?,
                ("class Foo < Formula; end".to_string(), source_path)
            );
            let error = fetch_formula_source(&tap_source, "missing")
                .await
                .unwrap_err();
            let location = if directory.is_empty() {
                "repository root"
            } else {
                directory
            };
            assert_eq!(
                error.to_string(),
                format!("tap has no formula named 'missing' in {location}")
            );
            assert!(MissingTapFormula::caused(&error));
            root.assert_async().await;
            subtree.assert_async().await;
            raw.assert_async().await;
        }
        Ok(())
    }

    /// `require_relative` resolves next to the formula when it is evaluated
    /// from a tap checkout, whatever directory mise runs in.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn evaluates_require_relative_from_a_tap_checkout() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let tap = tempfile::tempdir()?;
        mise_util::file::create_dir_all(tap.path().join("Formula"))?;
        mise_util::file::create_dir_all(tap.path().join("require"))?;
        mise_util::file::write(
            tap.path().join("require/shared.rb"),
            "SHARED_DEPENDENCY = \"libshared\"\n",
        )?;
        let source = r#"
require_relative "../require/shared"
class Widget < Formula
  version "1.2.3"
  url "https://example.com/widget-1.2.3.tar.gz"
  sha256 "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  depends_on SHARED_DEPENDENCY
end
"#;
        mise_util::file::write(tap.path().join("Formula/widget.rb"), source)?;
        let mut sandbox = metadata_sandbox()?;
        sandbox.allow_read.push(tap.path().to_path_buf());
        // A mise-installed Ruby lives outside the paths a sandbox always reads.
        if let Some(prefix) = ruby.parent().and_then(Path::parent) {
            sandbox.allow_read.push(prefix.to_path_buf());
        }
        // The temp directory is behind a symlink on macOS (`/var` is
        // `/private/var`), and Seatbelt matches the real path.
        sandbox.resolve_paths(&[])?;
        let mut runner = CmdLineRunner::new(&ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(METADATA_SHIM_RB)
            .stdin_string(source.to_string())
            .current_dir(tap.path())
            .env("MISE_BREW_NAME", "widget")
            .env("MISE_BREW_TAP", "acme/tools")
            .env("MISE_BREW_SOURCE_PATH", "Formula/widget.rb")
            .env(
                "MISE_BREW_SOURCE_FILE",
                tap.path().join("Formula/widget.rb"),
            )
            .env("MISE_BREW_SOURCE_CHECKSUM", "bbbb")
            .env("MISE_BREW_TAP_COMMIT", "deadbeef")
            .env("MISE_BREW_MACOS_VERSION", "15.3")
            .env("MISE_BREW_OS", "macos")
            .env("MISE_BREW_ARCH", std::env::consts::ARCH)
            .with_sandbox(sandbox);
        runner.apply_sandbox().await?;
        let formula: Formula = serde_json::from_str(&runner.read().await?)?;
        assert_eq!(formula.dependencies, ["libshared"]);
        Ok(())
    }

    #[tokio::test]
    async fn tap_checkout_rejects_a_tap_that_is_not_on_github() {
        let err = tap_checkout(
            "https://example.com/acme/homebrew-tools/HEAD",
            "0123456789abcdef0123456789abcdef01234567",
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("only GitHub taps"));
    }

    #[tokio::test]
    async fn tap_checkout_rejects_a_commit_that_is_not_a_full_sha() {
        let err = tap_checkout(
            "https://raw.githubusercontent.com/acme/homebrew-tools/HEAD",
            "../../etc",
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not a full commit SHA"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn extracts_formula_metadata_without_homebrew() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let formula = dir.path().join("widget.rb");
        mise_util::file::write(
            &formula,
            r#"
class Widget < Formula
  desc "example"
  version "1.2.3"
  url "https://example.com/café/widget-#{version}.tar.gz"
  sha256 "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  depends_on "libfoo"
  depends_on "cmake" => :build
  depends_on(**{"ninja" => :build})
  depends_on :macos
  depends_on :xcode => :build
  depends_on macos: :sequoia
  on_macos do
    skip_clean "libexec" if MacOS.version >= "27"
    depends_on "current-release" if MacOS.version == "15" && OS::Mac.version == "15.0"
  end
  on_sequoia :or_older do
    depends_on "release-boundary"
  end
  on_system macos: :sequoia_or_older do
    depends_on "system-release-boundary"
  end
  keg_only :versioned_formula
end
"#,
        )?;
        let mut runner = CmdLineRunner::new(ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(METADATA_SHIM_RB)
            .stdin_string(mise_util::file::read_to_string(&formula)?)
            .env("MISE_BREW_NAME", "widget")
            .env("MISE_BREW_TAP", "acme/tools")
            .env("MISE_BREW_SOURCE_PATH", "Formula/widget.rb")
            .env("MISE_BREW_SOURCE_CHECKSUM", "bbbb")
            .env("MISE_BREW_TAP_COMMIT", "deadbeef")
            .env("MISE_BREW_MACOS_VERSION", "15.3")
            .env("MISE_BREW_OS", "macos")
            .env("MISE_BREW_ARCH", std::env::consts::ARCH)
            .with_sandbox(metadata_sandbox()?);
        runner.apply_sandbox().await?;
        let output = runner.read().await?;
        let formula: Formula = serde_json::from_str(&output)?;
        assert_eq!(formula.name, "widget");
        assert_eq!(formula.versions.stable.as_deref(), Some("1.2.3"));
        assert_eq!(
            formula.urls["stable"].url,
            "https://example.com/café/widget-1.2.3.tar.gz"
        );
        // Requirement symbols (`depends_on :macos`, `:xcode`, `macos: :sequoia`) name
        // platform constraints, not formulae. Recording them would make the resolver
        // fetch a formula called "macos" and fail the run on a 404.
        assert_eq!(
            formula.dependencies,
            [
                "libfoo",
                "current-release",
                "release-boundary",
                "system-release-boundary"
            ]
        );
        assert_eq!(formula.build_dependencies, ["cmake", "ninja"]);
        assert!(formula.keg_only);
        assert_eq!(
            formula.keg_only_reason.as_ref().map(|r| r.reason.as_str()),
            Some(":versioned_formula")
        );
        assert!(formula.keg_only_for_target());
        assert!(formula.bottle.is_empty());
        Ok(())
    }

    /// Run the metadata shim over one formula definition and parse its JSON.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn formula_metadata(ruby: &Path, name: &str, source: &str) -> Result<Formula> {
        formula_metadata_for(ruby, name, source, &[], "macos").await
    }

    /// The same, as `os` with `options` selected.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn formula_metadata_for(
        ruby: &Path,
        name: &str,
        source: &str,
        options: &[&str],
        os: &str,
    ) -> Result<Formula> {
        let mut runner = CmdLineRunner::new(ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(METADATA_SHIM_RB)
            .stdin_string(source.to_string())
            .env("MISE_BREW_NAME", name)
            .env("MISE_BREW_TAP", "acme/tools")
            .env("MISE_BREW_SOURCE_PATH", format!("Formula/{name}.rb"))
            .env("MISE_BREW_SOURCE_CHECKSUM", "bbbb")
            .env("MISE_BREW_TAP_COMMIT", "deadbeef")
            .env("MISE_BREW_MACOS_VERSION", "15.3")
            .env("MISE_BREW_OS", os)
            .env("MISE_BREW_ARCH", std::env::consts::ARCH)
            .env("MISE_BREW_OPTIONS", options.join(" "))
            .with_sandbox(metadata_sandbox()?);
        runner.apply_sandbox().await?;
        Ok(serde_json::from_str(&runner.read().await?)?)
    }

    /// A formula that names macOS 27 is read on older releases too.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn formula_metadata_knows_golden_gate() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let formula = formula_metadata(
            &ruby,
            "widget",
            r#"
class Widget < Formula
  url "https://example.com/widget-1.0.tar.gz"
  sha256 "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  depends_on "release-27" if MacOS.version >= :golden_gate
  on_golden_gate { depends_on "on-27" }
  on_golden_gate(:or_older) { depends_on "on-27-or-older" }
  on_system(:linux, macos: :golden_gate_or_older) { depends_on "system-27-or-older" }
end
"#,
        )
        .await?;
        assert_eq!(
            formula.dependencies,
            ["on-27-or-older", "system-27-or-older"]
        );
        Ok(())
    }

    /// `option`, and the options Homebrew gives optional and recommended
    /// dependencies, are what `[bootstrap.packages]` options are checked against.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn reads_declared_formula_options() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let formula = formula_metadata(
            &ruby,
            "widget",
            r#"
class Widget < Formula
  url "https://example.com/widget-1.0.tar.gz"
  sha256 "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  option "with-extras", "Build the extras"
  depends_on "libfoo" => :optional
  depends_on "acme/tools/libbar" => :recommended
end
"#,
        )
        .await?;
        assert_eq!(
            formula.declared_options().collect::<Vec<_>>(),
            ["with-extras", "with-libfoo", "without-libbar"]
        );
        Ok(())
    }

    /// A tap's `bottle do` block becomes bottle files using Homebrew's URL rules.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn reads_bottles_declared_by_the_tap() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const BOTTLE: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let widget = |bottle: &str| {
            format!(
                "class Widget < Formula\n  url \"https://example.com/widget-1.2.3.tar.gz\"\n  \
                 sha256 \"{SHA}\"\n  revision 1\n  bottle do\n{bottle}  end\nend\n"
            )
        };

        // A custom root serves one tarball per tag, with the rebuild number in
        // the filename.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget(&format!(
                "    root_url \"https://example.com/bottles\"\n    rebuild 2\n    sha256 cellar: :any_skip_relocation, arm64_sequoia: \"{BOTTLE}\"\n    sha256 x86_64_linux: \"{BOTTLE}\"\n"
            )),
        )
        .await?;
        let files = f.bottle_files().expect("bottle files");
        let arm = &files["arm64_sequoia"];
        assert_eq!(arm.cellar, ":any_skip_relocation");
        assert_eq!(arm.sha256, BOTTLE);
        assert_eq!(
            arm.url,
            "https://example.com/bottles/widget-1.2.3_1.arm64_sequoia.bottle.2.tar.gz"
        );
        assert_eq!(files["x86_64_linux"].cellar, "");

        // A ghcr.io root is addressed by blob digest.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget(&format!(
                "    root_url \"https://ghcr.io/v2/acme/tools\"\n    sha256 arm64_sequoia: \"{BOTTLE}\"\n"
            )),
        )
        .await?;
        assert_eq!(
            f.bottle_files().unwrap()["arm64_sequoia"].url,
            format!("https://ghcr.io/v2/acme/tools/widget/blobs/sha256:{BOTTLE}")
        );

        // A block-wide `cellar` applies to the older checksum form.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget(&format!(
                "    root_url \"https://example.com/bottles\"\n    cellar :any_skip_relocation\n    sha256 \"{BOTTLE}\" => :sonoma\n"
            )),
        )
        .await?;
        let sonoma = &f.bottle_files().unwrap()["sonoma"];
        assert_eq!(sonoma.cellar, ":any_skip_relocation");
        assert_eq!(
            sonoma.url,
            "https://example.com/bottles/widget-1.2.3_1.sonoma.bottle.tar.gz"
        );

        // Homebrew resolves a missing root through `bottle_domain`, which mise
        // does not model, so the formula builds from source.
        // A root that needs extra request options stays on the source path.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget(&format!(
                "    root_url \"https://example.com/bottles\", headers: [\"X-Access: 1\"]\n    sha256 arm64_sequoia: \"{BOTTLE}\"\n"
            )),
        )
        .await?;
        assert!(f.bottle.is_empty());
        // A bottle block using a Homebrew-only constant cannot be evaluated; the
        // formula still loads and builds from source.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget(&format!(
                "    root_url \"https://example.com/bottles\", using: GitHub::Missing\n    sha256 arm64_sequoia: \"{BOTTLE}\"\n"
            )),
        )
        .await?;
        assert!(f.bottle.is_empty());
        // A tap that defines the strategy itself, with its own superclass, loads.
        let f = formula_metadata(
            &ruby,
            "widget",
            &format!(
                "class GitHubPrivateRepositoryReleaseDownloadStrategy < CurlDownloadStrategy; end\n\
                 class Widget < Formula\n  url \"https://example.com/widget-1.2.3.tar.gz\"\n  \
                 sha256 \"{SHA}\"\n  bottle do\n    root_url \"https://github.com/acme/tools/releases/download/v1\", \
                 using: GitHubPrivateRepositoryReleaseDownloadStrategy\n    \
                 sha256 arm64_sequoia: \"{BOTTLE}\"\n  end\nend\n"
            ),
        )
        .await?;
        assert_eq!(
            f.bottle_files().unwrap()["arm64_sequoia"].using.as_deref(),
            Some("GitHubPrivateRepositoryReleaseDownloadStrategy")
        );
        // A symbol strategy is not one mise can run, so it builds from source too.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget(&format!(
                "    root_url \"https://example.com/bottles\", using: :nounzip\n    sha256 arm64_sequoia: \"{BOTTLE}\"\n"
            )),
        )
        .await?;
        assert!(f.bottle.is_empty());
        // The options may also arrive as a positional hash.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget(&format!(
                "    root_url \"https://example.com/bottles\", {{ headers: [\"X-Access: 1\"] }}\n    sha256 arm64_sequoia: \"{BOTTLE}\"\n"
            )),
        )
        .await?;
        assert!(f.bottle.is_empty());

        let f = formula_metadata(
            &ruby,
            "widget",
            &widget(&format!("    sha256 arm64_sequoia: \"{BOTTLE}\"\n")),
        )
        .await?;
        assert!(f.bottle.is_empty());

        // A bottle restriction is not evaluated, so the formula builds from source.
        let f = formula_metadata(
            &ruby,
            "widget",
            &format!(
                "class Widget < Formula\n  url \"https://example.com/widget-1.2.3.tar.gz\"\n  \
                 sha256 \"{SHA}\"\n  bottle do\n    root_url \"https://example.com/bottles\"\n    \
                 sha256 arm64_sequoia: \"{BOTTLE}\"\n  end\n  \
                 pour_bottle? only_if: :clt_installed\nend\n"
            ),
        )
        .await?;
        assert!(f.bottle.is_empty());
        // The same formula without the restriction declares its bottle, so the
        // assertion above is the restriction's doing and not a missing root.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget(&format!(
                "    root_url \"https://example.com/bottles\"\n    sha256 arm64_sequoia: \"{BOTTLE}\"\n"
            )),
        )
        .await?;
        assert!(f.bottle_files().is_some_and(|files| !files.is_empty()));

        // A homebrew- prefixed ghcr.io repository is registered without it.
        let f = formula_metadata(
            &ruby,
            "widget",
            &format!(
                "class Widget < Formula\n  url \"https://example.com/widget-1.2.3.tar.gz\"\n  \
                 sha256 \"{SHA}\"\n  bottle do\n    root_url \"https://ghcr.io/v2/acme/homebrew-tools\"\n    \
                 sha256 arm64_sequoia: \"{BOTTLE}\"\n  end\nend\n"
            ),
        )
        .await?;
        assert_eq!(
            f.bottle_files().unwrap()["arm64_sequoia"].url,
            format!("https://ghcr.io/v2/acme/tools/widget/blobs/sha256:{BOTTLE}")
        );

        // A `post_install` hook only runs on the source path, so such a
        // formula declares no bottles.
        let f = formula_metadata(
            &ruby,
            "widget",
            &format!(
                "class Widget < Formula\n  url \"https://example.com/widget-1.2.3.tar.gz\"\n  \
                 sha256 \"{SHA}\"\n  bottle do\n    root_url \"https://example.com/bottles\"\n    \
                 sha256 arm64_sequoia: \"{BOTTLE}\"\n  end\n  \
                 def post_install\n    system \"true\"\n  end\nend\n"
            ),
        )
        .await?;
        assert!(f.bottle.is_empty());
        assert!(f.from_tap_source);

        // A hook mixed in from a module counts too.
        let f = formula_metadata(
            &ruby,
            "widget",
            &format!(
                "module Hooks\n  def post_install\n    system \"true\"\n  end\nend\n\
                 class Widget < Formula\n  include Hooks\n  url \"https://example.com/widget-1.2.3.tar.gz\"\n  \
                 sha256 \"{SHA}\"\n  bottle do\n    root_url \"https://example.com/bottles\"\n    \
                 sha256 arm64_sequoia: \"{BOTTLE}\"\n  end\nend\n"
            ),
        )
        .await?;
        assert!(f.bottle.is_empty());

        // So does a `pour_bottle?` restriction mixed in from a module.
        let f = formula_metadata(
            &ruby,
            "widget",
            &format!(
                "module Policy\n  def pour_bottle?\n    false\n  end\nend\n\
                 class Widget < Formula\n  include Policy\n  url \"https://example.com/widget-1.2.3.tar.gz\"\n  \
                 sha256 \"{SHA}\"\n  bottle do\n    root_url \"https://example.com/bottles\"\n    \
                 sha256 arm64_sequoia: \"{BOTTLE}\"\n  end\nend\n"
            ),
        )
        .await?;
        assert!(f.bottle.is_empty());

        // A custom root serves one tarball per tag.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget(&format!(
                "    root_url \"https://dl.example.com/bottles/\"\n    sha256 \"{BOTTLE}\" => :sonoma\n"
            )),
        )
        .await?;
        assert_eq!(
            f.bottle_files().unwrap()["sonoma"].url,
            "https://dl.example.com/bottles/widget-1.2.3_1.sonoma.bottle.tar.gz"
        );
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_tap_formula_with_a_git_source_can_use_a_bottle() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        const BOTTLE: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        for (url, strategy) in [
            ("https://github.com/acme/widget", "using: :git,"),
            ("https://github.com/acme/widget.git", ""),
            ("git://example.com/acme/widget", ""),
        ] {
            let mut formula = formula_metadata(
                &ruby,
                "widget",
                &format!(
                    r#"
class Widget < Formula
  url "{url}",
      {strategy}
      tag: "v2.3.1",
      revision: "0123456789abcdef0123456789abcdef01234567"
  bottle do
    root_url "https://github.com/acme/widget/releases/download/v2.3.1",
      using: GitHubPrivateRepositoryReleaseDownloadStrategy
    sha256 cellar: :any, all: "{BOTTLE}"
  end
end
"#
                ),
            )
            .await?;
            assert_eq!(formula.pkg_version()?, "2.3.1");
            let source = formula.stable_url().unwrap();
            assert_eq!(source.using.as_deref(), Some(":git"));
            assert!(source.checksum.is_none());

            let (tag, bottle) =
                super::super::source::select_bottle(&formula).expect("usable bottle");
            assert_eq!(tag, "all");
            assert_eq!(bottle.sha256, BOTTLE);
            assert_eq!(
                bottle.url,
                "https://github.com/acme/widget/releases/download/v2.3.1/widget-2.3.1.all.bottle.tar.gz"
            );

            formula.bottle.clear();
            assert!(!super::super::source::has_bottle(&formula));
            let err = super::super::source::check_buildable(&formula).unwrap_err();
            assert!(
                err.to_string()
                    .contains("uses the \":git\" download strategy")
            );
        }
        Ok(())
    }

    /// None of these formulae declare a `version`, so they pin the URL
    /// heuristics themselves. Every expectation below is what Homebrew's own
    /// `Version.detect` returns for the same URL.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn infers_version_from_github_release_tag_path() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let widget = |url: &str| {
            format!("class Widget < Formula\n  url \"{url}\"\n  sha256 \"{SHA}\"\nend\n")
        };

        // A release asset named for its platform carries no version in its
        // filename at all, so the tag path segment is the only source. This is
        // the case that failed outright before, with "could not infer formula
        // version".
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget("https://github.com/o/r/releases/download/v0.8.0/widget-arm.zip"),
        )
        .await?;
        assert_eq!(f.versions.stable.as_deref(), Some("0.8.0"));

        // The tag is also the more accurate source when the filename carries a
        // partial version followed by a platform suffix: reading the basename
        // here yields "1.10.0-arm64-macos".
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget(
                "https://github.com/o/r/releases/download/v1.10.0/widget-1.10.0-arm64-macos.tar.gz",
            ),
        )
        .await?;
        assert_eq!(f.versions.stable.as_deref(), Some("1.10.0"));

        // Homebrew discards a trailing filename suffix the same way once a
        // numeric tag is present, because its GitHub releases parser runs ahead
        // of every filename parser. `Version.detect` returns "1.2.3" for this
        // URL, not "1.2.3-1".
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget("https://github.com/o/r/releases/download/v1.2.3/widget-1.2.3-1.tar.gz"),
        )
        .await?;
        assert_eq!(f.versions.stable.as_deref(), Some("1.2.3"));

        // Tag prefixes brew accepts: bare, and r/v/V optionally followed by "_".
        for (tag, want) in [("1.4.0", "1.4.0"), ("V2.0.1", "2.0.1"), ("r3.1", "3.1")] {
            let url = format!("https://github.com/o/r/releases/download/{tag}/widget.zip");
            let f = formula_metadata(&ruby, "widget", &widget(&url)).await?;
            assert_eq!(f.versions.stable.as_deref(), Some(want), "tag {tag}");
        }

        // Non-release URLs keep using the filename, unchanged by this parser.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget("https://ftp.gnu.org/gnu/wget/wget-1.21.4.tar.gz"),
        )
        .await?;
        assert_eq!(f.versions.stable.as_deref(), Some("1.21.4"));

        // A version with no dots is read when it ends the filename, as
        // Homebrew's stem parsers do (`Version.detect` returns "210130").
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget("https://github.com/o/r/archive/refs/tags/LUFA-210130.tar.gz"),
        )
        .await?;
        assert_eq!(f.versions.stable.as_deref(), Some("210130"));

        let f = formula_metadata(
            &ruby,
            "widget",
            &widget("https://example.com/tool-2024-01-31.tar.gz"),
        )
        .await?;
        assert_eq!(f.versions.stable.as_deref(), Some("2024-01-31"));

        // A date wins over the wider hyphen-joined run in front of it.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget("https://example.com/tool-1-2024-01-31.tar.gz"),
        )
        .await?;
        assert_eq!(f.versions.stable.as_deref(), Some("2024-01-31"));

        let f = formula_metadata(
            &ruby,
            "widget",
            &widget("https://example.com/tool-398-1.tar.gz"),
        )
        .await?;
        assert_eq!(f.versions.stable.as_deref(), Some("398-1"));

        // A basename that is only digits is the version.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget("https://example.com/210130.tar.gz"),
        )
        .await?;
        assert_eq!(f.versions.stable.as_deref(), Some("210130"));

        // A basename that is itself the version keeps every component.
        let f = formula_metadata(
            &ruby,
            "widget",
            &widget("https://example.com/2024-01-31.tar.gz"),
        )
        .await?;
        assert_eq!(f.versions.stable.as_deref(), Some("2024-01-31"));

        // An explicit `version` still wins over both heuristics.
        let f = formula_metadata(
            &ruby,
            "widget",
            &format!(
                "class Widget < Formula\n  version \"9.9.9\"\n  url \"https://github.com/o/r/releases/download/v1.2.3/widget.tar.gz\"\n  sha256 \"{SHA}\"\nend\n"
            ),
        )
        .await?;
        assert_eq!(f.versions.stable.as_deref(), Some("9.9.9"));

        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn extracts_cask_metadata_without_homebrew() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let cask_file = dir.path().join("widget.rb");
        mise_util::file::write(
            &cask_file,
            r##"
cask "widget" do
  version "1.2.3"
  sha256 :no_check
  url "https://example.com/café/widget-#{version}.zip"
  depends_on formula: "libfoo"
  depends_on macos: :sonoma, arch: :arm64
  depends_on maximum_macos: "<=:tahoe"
  depends_on macos: :any, arch: [:x86_64]
  on_sonoma do
    url "https://example.com/wrong-platform.zip"
  end
  on_system macos: :ventura_or_newer do
    url "https://example.com/also-wrong-platform.zip"
  end
  app "Widget.app"
  binary "#{appdir}/Widget.app/Contents/MacOS/widget", target: "widget"
  preflight_steps do
    run "#{appdir}/Widget.app/Contents/MacOS/widget", base: :appdir, args: ["#{version}"]
    run "bin/widget", base: :staged_path
  end
  postflight_steps do
    run "/usr/bin/xattr", args: ["-d", "com.apple.quarantine", "{{staged_path}}/Widget-#{version}/bin/widget"], must_succeed: false
    run "/usr/bin/xattr", args: ["-d", "com.apple.quarantine", "{{appdir}}/Widget.app"], must_succeed: false
  end
end
"##,
        )?;
        let mut runner = CmdLineRunner::new(ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(CASK_METADATA_SHIM_RB)
            .stdin_string(mise_util::file::read_to_string(&cask_file)?)
            .env("MISE_BREW_TOKEN", "widget")
            .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
            .env("MISE_BREW_SOURCE_CHECKSUM", "bbbb")
            .env("MISE_BREW_TAP_COMMIT", "deadbeef")
            .env("MISE_BREW_MACOS_VERSION", "0")
            .env("MISE_BREW_OS", std::env::consts::OS)
            .env("MISE_BREW_ARCH", std::env::consts::ARCH)
            .with_sandbox(metadata_sandbox()?);
        runner.apply_sandbox().await?;
        let json = runner.read().await?;
        let _: Cask = serde_json::from_str(&json)?;
        let metadata: serde_json::Value = serde_json::from_str(&json)?;
        assert_eq!(metadata["token"], "widget");
        assert_eq!(metadata["version"], "1.2.3");
        assert_eq!(metadata["sha256"], "no_check");
        assert_eq!(metadata["url"], "https://example.com/café/widget-1.2.3.zip");
        assert_eq!(
            metadata["depends_on"],
            serde_json::json!({
                "formula": ["libfoo"],
                "cask": [],
                "macos": {">=": ["14"]},
                "maximum_macos": {"<=": ["26"]},
                "arch": [{"type": "arm", "bits": 64}, {"type": "intel", "bits": 64}],
            })
        );
        assert_eq!(
            metadata["artifacts"][1]["binary"][0],
            "$APPDIR/Widget.app/Contents/MacOS/widget"
        );
        assert_eq!(metadata["artifacts"].as_array().unwrap().len(), 4);
        assert_eq!(
            metadata["artifacts"][2]["preflight_steps"][0]["steps"][0],
            serde_json::json!({"type": "run", "command": {"path": "Widget.app/Contents/MacOS/widget", "base": "appdir"}, "args": ["1.2.3"]})
        );
        assert_eq!(
            metadata["artifacts"][2]["preflight_steps"][0]["steps"][1],
            serde_json::json!({"type": "run", "command": {"path": "bin/widget", "base": "staged_path"}})
        );
        assert_eq!(
            metadata["artifacts"][3]["postflight_steps"][0]["steps"],
            serde_json::json!([
                {"type": "run", "command": {"path": "/usr/bin/xattr"}, "args": ["-d", "com.apple.quarantine", "{{staged_path}}/Widget-1.2.3/bin/widget"], "must_succeed": false},
                {"type": "run", "command": {"path": "/usr/bin/xattr"}, "args": ["-d", "com.apple.quarantine", "{{appdir}}/Widget.app"], "must_succeed": false}
            ])
        );
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn cask_metadata_reads_comparisons_with_and_without_a_space() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let output = CmdLineRunner::new(ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(CASK_METADATA_SHIM_RB)
            .stdin_string(
                r##"cask "widget" do
  version "1.0"
  url "https://example.com/widget.dmg"
  [">=:sonoma", ">= :sonoma", "<=:sonoma", "<= :sonoma", ">14", "> 14", "<14", "< 14"].each do |comparison|
    artifact macos_requirement(comparison, "==").to_a.flatten.join(" "), target: "x"
  end
end"##,
            )
            .env("MISE_BREW_TOKEN", "widget")
            .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
            .env("MISE_BREW_SOURCE_CHECKSUM", "fixture")
            .env("MISE_BREW_TAP_COMMIT", "fixture")
            .env("MISE_BREW_MACOS_VERSION", "26")
            .env("MISE_BREW_OS", "macos")
            .env("MISE_BREW_ARCH", "aarch64")
            .read()
            .await?;
        let metadata: serde_json::Value = serde_json::from_str(&output)?;
        let read = metadata["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|artifact| artifact["artifact"][0].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            read,
            [
                ">= 14", ">= 14", "<= 14", "<= 14", "> 14", "> 14", "< 14", "< 14"
            ]
        );
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn cask_metadata_records_symlink_steps_and_their_path_guards() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let output = CmdLineRunner::new(ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(CASK_METADATA_SHIM_RB)
            .stdin_string(
                r##"cask "widget" do
  version "1.0"
  url "https://example.com/widget.dmg"
  postflight_steps do
    run "/bin/bash", args: ["-c", "true"], writable_paths: ["~/.widget"], print_stdout: true
    unless_path_exists "bin/widget", base: :homebrew_prefix do
      symlink "Widget.app/Contents/MacOS/widget", "bin/widget",
              source_base: :appdir, target_base: :homebrew_prefix, remove_on_uninstall: true
    end
    symlink "a", "{{appdir}}/b"
    symlink "#{appdir}/a", "#{HOMEBREW_PREFIX}/bin/a"
    symlink staged_path/"bin/*", "$HOME/.local/bin", source_glob: true
    symlink "a", "$HOME"
    on_macos do
      run "#{HOMEBREW_PREFIX}/bin/a", guards: [{ condition: "on", value: "linux" }]
    end
  end
end"##,
            )
            .env("MISE_BREW_TOKEN", "widget")
            .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
            .env("MISE_BREW_SOURCE_CHECKSUM", "fixture")
            .env("MISE_BREW_TAP_COMMIT", "fixture")
            .env("MISE_BREW_MACOS_VERSION", "26")
            .env("MISE_BREW_OS", "macos")
            .env("MISE_BREW_ARCH", "aarch64")
            .read()
            .await?;
        let metadata: serde_json::Value = serde_json::from_str(&output)?;
        let steps = &metadata["artifacts"][0]["postflight_steps"][0]["steps"];
        assert_eq!(steps[0]["print_stdout"], true);
        assert_eq!(steps[1]["type"], "symlink");
        assert_eq!(steps[1]["uninstall"], true);
        assert_eq!(steps[1]["source"]["base"], "appdir");
        assert_eq!(
            steps[1]["guards"],
            serde_json::json!([
                {"base": "homebrew_prefix", "path": "bin/widget", "condition": "unless_exists"}
            ])
        );
        // Guards end with their block; relative paths default to the staged files.
        assert!(steps[2].get("guards").is_none());
        assert_eq!(steps[2]["source"]["base"], "staged_path");
        assert!(steps[2]["target"].get("base").is_none());
        // Interpolated roots are not staged files.
        assert!(steps[3]["source"].get("base").is_none());
        assert!(steps[3]["target"].get("base").is_none());
        assert_eq!(
            steps[4]["source"],
            serde_json::json!({"base": "staged_path", "path": "bin/*"})
        );
        assert!(steps[4]["target"].get("base").is_none());
        assert!(steps[5]["target"].get("base").is_none());
        assert_eq!(
            steps[6]["command"],
            serde_json::json!({"base": "homebrew_prefix", "path": "bin/a"})
        );
        // A block's guards add to the step's own.
        assert_eq!(
            steps[6]["guards"],
            serde_json::json!([
                {"condition": "on", "value": "macos"},
                {"condition": "on", "value": "linux"}
            ])
        );
        Ok(())
    }

    #[test]
    fn a_tap_library_also_holds_the_requested_tap_name() {
        let requested = ("Acme".to_string(), "tools".to_string());
        let own = ("acme".to_string(), "homebrew-tools".to_string());
        assert_eq!(
            tap_library_names(("acme", "homebrew-tools"), Some(&requested)),
            vec![own.clone()]
        );
        assert_eq!(
            tap_library_names(("example", "custom"), Some(&requested)),
            vec![("example".to_string(), "homebrew-custom".to_string()), own]
        );
    }

    #[tokio::test]
    async fn cask_metadata_supports_csv_version_array_helpers() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let output = CmdLineRunner::new(ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(CASK_METADATA_SHIM_RB)
            .stdin_string(
                r##"cask "widget" do
  version "2.2.1-nightly42,20628"
  captured = version.sub(/.*(nightly)(\d+).*/) { Regexp.last_match(2) }
  matches = MacOS.version >= :tahoe && MacOS.version < :golden_gate && MacOS.version == "26.0" && "26" == MacOS.version
  release = matches ? "tahoe" : "older"
  url "https://example.com/Widget-#{version.csv.first}-#{version.csv.second}-#{version.sub(/^[\d.]+-/, "")}-#{captured}-#{release}.dmg"
end"##,
            )
            .env("MISE_BREW_TOKEN", "widget")
            .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
            .env("MISE_BREW_SOURCE_CHECKSUM", "fixture")
            .env("MISE_BREW_TAP_COMMIT", "fixture")
            .env("MISE_BREW_MACOS_VERSION", "26")
            .env("MISE_BREW_OS", "macos")
            .env("MISE_BREW_ARCH", "aarch64")
            .read()
            .await?;
        let metadata: serde_json::Value = serde_json::from_str(&output)?;
        assert_eq!(
            metadata["url"],
            "https://example.com/Widget-2.2.1-nightly42-20628-nightly42,20628-42-tahoe.dmg"
        );
        Ok(())
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn serializes_cask_pkg_choices() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let runner = CmdLineRunner::new(ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(CASK_METADATA_SHIM_RB)
            .stdin_string(
                r##"cask "widget" do
  version "1.2.3"
  url "https://example.invalid/widget.pkg"
  pkg "Widget.pkg",
      choices: [
        {
          "choiceIdentifier" => "com.example.updater",
          "choiceAttribute"  => "selected",
          "attributeSetting" => 0,
        },
      ]
  pkg "Plain.pkg"
  container type: :zip, nested: "Inner.tar.gz"
  uninstall pkgutil: "com.example.widget"
end"##,
            )
            .env("MISE_BREW_TOKEN", "widget")
            .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
            .env("MISE_BREW_SOURCE_CHECKSUM", "fixture")
            .env("MISE_BREW_TAP_COMMIT", "fixture")
            .env("MISE_BREW_MACOS_VERSION", "26")
            .env("MISE_BREW_OS", "macos")
            .env("MISE_BREW_ARCH", "aarch64");
        let output = runner.read().await?;
        let cask: Cask = serde_json::from_str(&output)?;
        assert_eq!(cask.container.kind.as_deref(), Some("zip"));
        assert_eq!(cask.container.nested.as_deref(), Some("Inner.tar.gz"));
        let metadata: serde_json::Value = serde_json::from_str(&output)?;
        assert_eq!(
            metadata["artifacts"],
            serde_json::json!([
                {"pkg": ["Widget.pkg", {"choices": [{
                    "choiceIdentifier": "com.example.updater",
                    "choiceAttribute": "selected",
                    "attributeSetting": 0
                }]}]},
                {"pkg": ["Plain.pkg"]},
                {"uninstall": {"pkgutil": "com.example.widget"}}
            ])
        );
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn serializes_cask_command_wrappers() -> Result<()> {
        use super::super::cask::cask_artifacts;

        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let runner = CmdLineRunner::new(ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(CASK_METADATA_SHIM_RB)
            .stdin_string(
                r##"cask "widget" do
  version "1.2.3"
  url "https://example.invalid/widget.tar.gz"
  app "widget.app"
  command_wrapper "widget",
                  executable: "#{appdir}/widget.app/Contents/MacOS/widget",
                  args:       ["--cli", :fast],
                  env:        { "WIDGET_CLI" => "1" }
  command_wrapper "inline", content: "echo hi"
end"##,
            )
            .env("MISE_BREW_TOKEN", "widget")
            .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
            .env("MISE_BREW_SOURCE_CHECKSUM", "fixture")
            .env("MISE_BREW_TAP_COMMIT", "fixture")
            .env("MISE_BREW_MACOS_VERSION", "26")
            .env("MISE_BREW_OS", "macos")
            .env("MISE_BREW_ARCH", "aarch64");
        let output = runner.read().await?;
        let cask: Cask = serde_json::from_str(&output)?;
        let metadata: serde_json::Value = serde_json::from_str(&output)?;
        assert_eq!(
            metadata["artifacts"],
            serde_json::json!([
                {"app": ["widget.app"]},
                {"command_wrapper": ["widget", {
                    "executable": "$APPDIR/widget.app/Contents/MacOS/widget",
                    "args": ["--cli", "fast"],
                    "env": {"WIDGET_CLI": "1"}
                }]},
                {"command_wrapper": ["inline", {"content": "echo hi"}]}
            ])
        );
        let wrappers = cask_artifacts(&cask)?.command_wrappers;
        assert_eq!(wrappers.len(), 2);
        assert_eq!(wrappers[0].name, "widget");
        assert_eq!(
            wrappers[0].executable.as_deref(),
            Some("$APPDIR/widget.app/Contents/MacOS/widget")
        );
        assert_eq!(wrappers[0].args, vec!["--cli", "fast"]);
        assert_eq!(
            wrappers[0].env.get("WIDGET_CLI").map(String::as_str),
            Some("1")
        );
        assert_eq!(wrappers[1].content.as_deref(), Some("echo hi"));
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn serializes_cask_generated_completions() -> Result<()> {
        use super::super::cask::{CompletionShell, cask_artifacts};

        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let runner = CmdLineRunner::new(ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(CASK_METADATA_SHIM_RB)
            .stdin_string(
                r##"cask "widget" do
  version "1.2.3"
  url "https://example.invalid/widget.tar.gz"
  binary "widget"
  generate_completions_from_executable "widget", "completion",
    base_name: "widget",
    shell_parameter_format: :cobra,
    shells: [:bash, :zsh, :fish]
  generate_completions_from_executable "plain", shell_parameter_format: :cobra
end"##,
            )
            .env("MISE_BREW_TOKEN", "widget")
            .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
            .env("MISE_BREW_SOURCE_CHECKSUM", "fixture")
            .env("MISE_BREW_TAP_COMMIT", "fixture")
            .env("MISE_BREW_MACOS_VERSION", "26")
            .env("MISE_BREW_OS", "macos")
            .env("MISE_BREW_ARCH", "aarch64");
        let output = runner.read().await?;
        let cask: Cask = serde_json::from_str(&output)?;
        let metadata: serde_json::Value = serde_json::from_str(&output)?;
        assert_eq!(
            metadata["artifacts"],
            serde_json::json!([
                {"binary": ["widget"]},
                {"generate_completions_from_executable": ["widget", "completion", {
                    "base_name": "widget",
                    "shell_parameter_format": "cobra",
                    "shells": ["bash", "zsh", "fish"]
                }]},
                {"generate_completions_from_executable": ["plain", {"shell_parameter_format": "cobra"}]}
            ])
        );
        let completions = cask_artifacts(&cask)?.generated_completions;
        assert_eq!(completions.len(), 2);
        assert_eq!(completions[0].executable, "widget");
        assert_eq!(completions[0].args, vec!["completion".to_string()]);
        assert_eq!(completions[0].base_name.as_deref(), Some("widget"));
        assert_eq!(
            completions[0].shell_parameter_format.as_deref(),
            Some("cobra")
        );
        assert_eq!(
            completions[0].shells,
            vec![
                CompletionShell::Bash,
                CompletionShell::Zsh,
                CompletionShell::Fish
            ]
        );
        assert_eq!(completions[1].executable, "plain");
        assert_eq!(completions[1].args, Vec::<String>::new());
        assert_eq!(
            completions[1].shell_parameter_format.as_deref(),
            Some("cobra")
        );
        assert_eq!(
            completions[1].shells,
            // `shells` is omitted, it should fallback to Homebrew's default set
            vec![
                CompletionShell::Bash,
                CompletionShell::Zsh,
                CompletionShell::Fish,
                CompletionShell::Pwsh
            ]
        );
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn serializes_cask_staged_paths_without_reading_host_files() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let matching_manpage = dir
            .path()
            .join("$HOMEBREW_PREFIX/Caskroom/widget/1.2.3/manpages/widget.1");
        mise_util::file::create_dir_all(matching_manpage.parent().unwrap())?;
        mise_util::file::write(&matching_manpage, "fixture")?;

        let runner = CmdLineRunner::new(ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(CASK_METADATA_SHIM_RB)
            .stdin_string(
                r##"cask "widget" do
  version "1.2.3"
  url "https://example.invalid/widget.zip"
  binary "#{staged_path}/bin/widget"
  uninstall trash: staged_path.dirname/"latest"
  preflight_steps do
    run "#{staged_path}/bin/prepare"
    run staged_path / "bin/prepare"
    run "/usr/bin/xattr", args: ["#{staged_path}/bin/prepare"]
  end
  Dir["#{staged_path}/manpages/*"].each { |path| manpage path }
end"##,
            )
            .env("MISE_BREW_TOKEN", "widget")
            .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
            .env("MISE_BREW_SOURCE_CHECKSUM", "fixture")
            .env("MISE_BREW_TAP_COMMIT", "fixture")
            .env("MISE_BREW_MACOS_VERSION", "26")
            .env("MISE_BREW_OS", "macos")
            .env("MISE_BREW_ARCH", "aarch64")
            // Deliberately omit the sandbox: the shim must ignore matching host
            // files even when Ruby could otherwise read its working directory.
            .current_dir(dir.path());
        let output = runner.read().await?;
        let _: Cask = serde_json::from_str(&output)?;
        let metadata: serde_json::Value = serde_json::from_str(&output)?;
        assert_eq!(
            metadata["artifacts"],
            serde_json::json!([
                {"binary": ["$HOMEBREW_PREFIX/Caskroom/widget/1.2.3/bin/widget"]},
                {"uninstall": {"trash": "$HOMEBREW_PREFIX/Caskroom/widget/latest"}},
                {"preflight_steps": [{"steps": [
                    {
                        "type": "run",
                        "command": {"path": "bin/prepare", "base": "staged_path"}
                    },
                    {
                        "type": "run",
                        "command": {"path": "bin/prepare", "base": "staged_path"}
                    },
                    {
                        "type": "run",
                        "command": {"path": "/usr/bin/xattr"},
                        "args": ["{{staged_path}}/bin/prepare"]
                    }
                ]}]}
            ])
        );
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn cask_metadata_records_uninstall_steps_without_evaluating_them() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        // Modeled on docker/tap/sbx: two steps under one path guard, which
        // install steps refuse, do not matter for steps mise never runs.
        let output = CmdLineRunner::new(ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(CASK_METADATA_SHIM_RB)
            .stdin_string(
                r##"cask "widget" do
  version "1.0"
  url "https://example.invalid/widget.dmg"
  uninstall_preflight_steps do
    if_path_exists "#{version}/Widget.app/Contents/MacOS/widget", base: :caskroom_path do
      symlink ".", ".user-home", source_base: :home, overwrite: true
      run "/bin/sh", args: ["-c", "true"], writable_base: :home, network_access: true
    end
  end
  uninstall_postflight_steps do
    mkdir_p "widget"
  end
end"##,
            )
            .env("MISE_BREW_TOKEN", "widget")
            .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
            .env("MISE_BREW_SOURCE_CHECKSUM", "fixture")
            .env("MISE_BREW_TAP_COMMIT", "fixture")
            .env("MISE_BREW_MACOS_VERSION", "26")
            .env("MISE_BREW_OS", "macos")
            .env("MISE_BREW_ARCH", "aarch64")
            .read()
            .await?;
        let _: Cask = serde_json::from_str(&output)?;
        let metadata: serde_json::Value = serde_json::from_str(&output)?;
        assert_eq!(
            metadata["artifacts"],
            serde_json::json!([
                {"uninstall_preflight_steps": null},
                {"uninstall_postflight_steps": null}
            ])
        );
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn extracts_cask_zap_not_required_and_zap_directives() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        for (zap, expected) in [
            (":not_required", serde_json::json!([])),
            (
                r#"trash: "~/.config/widget""#,
                serde_json::json!({"trash": "~/.config/widget"}),
            ),
        ] {
            let output = CmdLineRunner::new(&ruby)
                .with_on_stderr(|line| eprintln!("{line}"))
                .arg("--disable-gems")
                .arg("-e")
                .arg(CASK_METADATA_SHIM_RB)
                .stdin_string(format!(
                    r##"cask "widget" do
  version "1.2.3"
  url "https://example.invalid/widget.zip"
  zap {zap}
end"##
                ))
                .env("MISE_BREW_TOKEN", "widget")
                .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
                .env("MISE_BREW_SOURCE_CHECKSUM", "fixture")
                .env("MISE_BREW_TAP_COMMIT", "fixture")
                .env("MISE_BREW_MACOS_VERSION", "26")
                .env("MISE_BREW_OS", "macos")
                .env("MISE_BREW_ARCH", "aarch64")
                .read()
                .await?;
            let _: Cask = serde_json::from_str(&output)?;
            let metadata: serde_json::Value = serde_json::from_str(&output)?;
            assert_eq!(
                metadata["artifacts"],
                serde_json::json!([{"zap": expected}])
            );
        }
        // Mixing the exemption with directives must fail, not emit an empty zap.
        let mixed = CmdLineRunner::new(&ruby)
            .arg("--disable-gems")
            .arg("-e")
            .arg(CASK_METADATA_SHIM_RB)
            .stdin_string(
                r##"cask "widget" do
  version "1.2.3"
  url "https://example.invalid/widget.zip"
  zap :not_required, trash: "~/.config/widget"
end"##,
            )
            .env("MISE_BREW_TOKEN", "widget")
            .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
            .env("MISE_BREW_SOURCE_CHECKSUM", "fixture")
            .env("MISE_BREW_TAP_COMMIT", "fixture")
            .env("MISE_BREW_MACOS_VERSION", "26")
            .env("MISE_BREW_OS", "macos")
            .env("MISE_BREW_ARCH", "aarch64")
            .read()
            .await;
        assert!(mixed.is_err(), "mixed zap arguments must be rejected");
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn extracts_cask_homebrew_prefix_as_relocatable_metadata() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        for arch in ["aarch64", "x86_64"] {
            let mut runner = CmdLineRunner::new(&ruby)
                .with_on_stderr(|line| eprintln!("{line}"))
                .arg("--disable-gems")
                .arg("-e")
                .arg(CASK_METADATA_SHIM_RB)
                .stdin_string(
                    r##"cask "widget" do
  version "1.2.3"
  url "https://example.invalid/widget-#{version}.zip"
  binary "completions/_widget", target: "#{HOMEBREW_PREFIX}/share/zsh/site-functions/_widget"
  binary "completions/widget.bash", target: "#{HOMEBREW_PREFIX}/etc/bash_completion.d/widget"
  binary "completions/widget.fish", target: "#{HOMEBREW_PREFIX}/share/fish/vendor_completions.d/widget.fish"
end"##,
                )
                .env("MISE_BREW_TOKEN", "widget")
                .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
                .env("MISE_BREW_SOURCE_CHECKSUM", "fixture")
                .env("MISE_BREW_TAP_COMMIT", "fixture")
                .env("MISE_BREW_MACOS_VERSION", "26")
                .env("MISE_BREW_OS", "macos")
                .env("MISE_BREW_ARCH", arch)
                .with_sandbox(metadata_sandbox()?);
            runner.apply_sandbox().await?;
            let output = runner.read().await?;
            let _: Cask = serde_json::from_str(&output)?;
            let metadata: serde_json::Value = serde_json::from_str(&output)?;
            assert_eq!(
                metadata["artifacts"],
                serde_json::json!([
                    {"binary": ["completions/_widget", {"target": "$HOMEBREW_PREFIX/share/zsh/site-functions/_widget"}]},
                    {"binary": ["completions/widget.bash", {"target": "$HOMEBREW_PREFIX/etc/bash_completion.d/widget"}]},
                    {"binary": ["completions/widget.fish", {"target": "$HOMEBREW_PREFIX/share/fish/vendor_completions.d/widget.fish"}]},
                ])
            );
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn cask_arch_is_empty_for_a_cpu_the_stanza_does_not_name() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        for (stanza, arm, intel) in [
            ("", "", ""),
            (r#"arch intel: "-x86_64""#, "", "-x86_64"),
            (r#"arch arm: "-arm64""#, "-arm64", ""),
            (
                r#"arch arm: "-arm64", intel: "-x86_64""#,
                "-arm64",
                "-x86_64",
            ),
        ] {
            for (cpu, suffix) in [("aarch64", arm), ("x86_64", intel)] {
                let source = format!(
                    r##"cask "widget" do
  version "1.2.3"
  {stanza}
  url "https://example.invalid/widget-#{{version}}#{{arch}}.dmg"
  app "Widget.app"
end"##
                );
                let mut runner = CmdLineRunner::new(&ruby)
                    .with_on_stderr(|line| eprintln!("{line}"))
                    .arg("--disable-gems")
                    .arg("-e")
                    .arg(CASK_METADATA_SHIM_RB)
                    .stdin_string(source)
                    .env("MISE_BREW_TOKEN", "widget")
                    .env("MISE_BREW_SOURCE_PATH", "Casks/widget.rb")
                    .env("MISE_BREW_SOURCE_CHECKSUM", "fixture")
                    .env("MISE_BREW_TAP_COMMIT", "fixture")
                    .env("MISE_BREW_MACOS_VERSION", "26")
                    .env("MISE_BREW_OS", "macos")
                    .env("MISE_BREW_ARCH", cpu)
                    .with_sandbox(metadata_sandbox()?);
                runner.apply_sandbox().await?;
                let metadata: serde_json::Value = serde_json::from_str(&runner.read().await?)?;
                assert_eq!(
                    metadata["url"],
                    format!("https://example.invalid/widget-1.2.3{suffix}.dmg"),
                    "{stanza:?} on {cpu}"
                );
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn metadata_evaluation_is_fully_sandboxed() {
        let config = metadata_sandbox().unwrap();
        assert!(config.deny_read);
        assert!(config.deny_write);
        assert!(config.deny_net);
        assert!(config.deny_env);
        assert!(config.allow_read.is_empty());
        assert!(config.allow_write.is_empty());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn metadata_sandbox_blocks_tap_processes_and_temp_writes() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        mise_util::file::create_dir_all(&*mise_util::env::HOME)?;
        let dir = tempfile::Builder::new()
            .prefix(".mise-tap-sandbox-")
            .tempdir_in(&*mise_util::env::HOME)?;
        let source = dir.path().join("malicious.rb");
        let temp_dir = tempfile::tempdir()?;
        let denied = temp_dir.path().join("denied");
        let script = r#"
begin
  File.write(ARGV.fetch(0), "escaped")
rescue SystemCallError
end
ran = begin
  system("true")
rescue SystemCallError
  false
end
raise "child process escaped sandbox" if ran
begin
  exec("/usr/bin/false")
rescue SystemCallError
end
"#;
        mise_util::file::write(&source, "tap source")?;
        let mut runner = CmdLineRunner::new(ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(script)
            .arg(&denied)
            .with_sandbox(metadata_sandbox()?);
        runner.apply_sandbox().await?;
        runner.execute_async().await?;
        assert!(!denied.exists());
        Ok(())
    }

    const BUILD_SHIM_RB: &str = include_str!("shim.rb");

    /// `Version` splits a hyphen-joined numeric version (a date) on its
    /// hyphens and any other on its dots, as the build shim's accessors do.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn build_shim_version_splits_date_versions_by_component() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let class = BUILD_SHIM_RB
            .lines()
            .skip_while(|l| *l != "class Version")
            .take_while(|l| *l != "end")
            .chain(["end"])
            .collect::<Vec<_>>()
            .join("\n");
        let script = format!(
            "{class}\nd = Version.new('2024-01-31'); v = Version.new('1.2.3')\n\
             puts [d.major, d.minor, d.patch, d.major_minor, v.major, v.minor, v.major_minor].join(' ')"
        );
        let out = std::process::Command::new(&ruby)
            .args(["-e", &script])
            .output()
            .expect("run ruby");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "2024 01 31 2024.1 1 2 1.2"
        );
        Ok(())
    }

    /// A tap's custom download strategy has to load under both shims: the
    /// metadata one reads the formula, and the build one loads it again for
    /// `install`. A stub missing from the build shim fails after the download.
    #[test]
    fn download_strategy_stubs_match_across_shims() {
        fn stubs(src: &str) -> Vec<&str> {
            src.lines()
                .skip_while(|l| !l.starts_with("module Kernel"))
                .take_while(|l| !l.starts_with("class GitDownloadStrategy"))
                .chain(
                    src.lines()
                        .filter(|l| l.starts_with("class GitDownloadStrategy")),
                )
                .collect()
        }
        let metadata = stubs(METADATA_SHIM_RB);
        assert_eq!(metadata, stubs(BUILD_SHIM_RB));
        assert!(
            metadata
                .iter()
                .any(|l| l.trim() == "when :GitHubPrivateRepositoryReleaseDownloadStrategy"),
            "missing the release strategy stub: {metadata:?}"
        );
    }

    /// Both shims define the `Language::*` namespace, and they have to stay in
    /// step. A mixin that resolves while extracting metadata but not during a
    /// source build would fail late, as a NameError, after the download has
    /// already happened.
    #[test]
    fn language_mixin_definitions_match_across_shims() {
        // Track nesting depth rather than scanning for an unindented `end`, so
        // the span cannot silently narrow if the block is ever reindented.
        // Lines are trimmed so reindentation alone is not a difference either.
        fn language_module(src: &str) -> Vec<&str> {
            let mut depth = 0usize;
            let mut out = Vec::new();
            for line in src.lines().skip_while(|l| l.trim() != "module Language") {
                let line = line.trim();
                out.push(line);
                if line.starts_with("module ") && !line.ends_with("; end") {
                    depth += 1;
                } else if line == "end" {
                    depth -= 1;
                    if depth == 0 {
                        return out;
                    }
                }
            }
            panic!("shim has no complete `module Language` block");
        }
        let metadata = language_module(METADATA_SHIM_RB);
        assert_eq!(metadata, language_module(BUILD_SHIM_RB));
        // Two identically-truncated spans would compare equal while covering
        // nothing, so pin the contents as well as the agreement.
        for expected in [
            "module Java; end",
            "module Perl",
            "module PHP",
            "module Python",
            "module Virtualenv; end",
        ] {
            assert!(
                metadata.contains(&expected),
                "Language block is missing {expected:?}: {metadata:?}"
            );
        }
    }

    /// A formula can subclass Homebrew's `Requirement` for a custom platform
    /// check and name it in `depends_on`. The class is a constant reference, so
    /// an undefined one aborts evaluation before any metadata is read, and it
    /// must not be recorded as a formula dependency.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn tolerates_custom_requirement_classes() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let formula = formula_metadata(
            &ruby,
            "widget",
            r#"
class WidgetMacOSRequirement < Requirement
  fatal true
  satisfy(build_env: false) { OS.mac? && MacOS.full_version >= "26.4" }

  def message
    "Widget requires macOS 26.4 or newer."
  end
end

class Widget < Formula
  version "1.2.3"
  url "https://example.com/widget-1.2.3.tar.gz"
  sha256 "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  depends_on WidgetMacOSRequirement
  depends_on "libfoo"
end
"#,
        )
        .await?;
        assert_eq!(formula.dependencies, ["libfoo"]);
        // kept for the caller to warn about once it installs the formula
        assert_eq!(formula.unsupported_requirements, ["WidgetMacOSRequirement"]);
        Ok(())
    }

    /// A formula pulls a Language mixin in from its class body. That is a
    /// constant reference, so it is resolved before any DSL `method_missing`
    /// can intervene: an undefined one aborts evaluation on the `include` line
    /// itself, and everything declared below it is never read.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn resolves_language_mixin_constants() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let source = r#"
require "language/java"
require "language/node"
require "language/perl"
require "language/php"
require "language/python"

class Widget < Formula
  include Language::Python::Virtualenv
  include Language::Python::Shebang
  include Language::Node::Shebang
  include Language::Perl::Shebang
  include Language::PHP::Shebang
  include Language::Java
  version "1.2.3"
  url "https://example.com/widget-1.2.3.tar.gz"
  sha256 "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  depends_on "python"
end
"#;
        let mut runner = CmdLineRunner::new(&ruby)
            .with_on_stderr(|line| eprintln!("{line}"))
            .arg("--disable-gems")
            .arg("-e")
            .arg(METADATA_SHIM_RB)
            .stdin_string(source.to_string())
            .env("MISE_BREW_NAME", "widget")
            .env("MISE_BREW_TAP", "acme/tools")
            .env("MISE_BREW_SOURCE_PATH", "Formula/widget.rb")
            .env("MISE_BREW_SOURCE_CHECKSUM", "bbbb")
            .env("MISE_BREW_TAP_COMMIT", "deadbeef")
            .env("MISE_BREW_MACOS_VERSION", "15.3")
            .env("MISE_BREW_OS", "macos")
            .env("MISE_BREW_ARCH", std::env::consts::ARCH)
            .with_sandbox(metadata_sandbox()?);
        runner.apply_sandbox().await?;
        let formula: Formula = serde_json::from_str(&runner.read().await?)?;
        assert_eq!(formula.versions.stable.as_deref(), Some("1.2.3"));
        // The declarations below the includes are the actual point: they are
        // what a NameError on the first `include` would have hidden.
        assert_eq!(formula.dependencies, ["python"]);
        Ok(())
    }

    /// `build.with?` is legal in a class body and follows the options the
    /// config selects: off unless selected, except an option the formula makes
    /// default-on with `without-<name>` or `:recommended`. Optional and
    /// recommended dependencies are recorded the same way.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn class_body_build_options_follow_the_selected_options() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let source = r#"
class Widget < Formula
  version "1.2.3"
  url "https://example.com/widget-1.2.3.tar.gz"
  sha256 "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  option "with-fancy", "Build fancy"
  depends_on "libplain"
  depends_on "libfancy" if build.with?("fancy")
  depends_on "libnofancy" if build.without?("fancy")
  depends_on "liboptional" => :optional
  depends_on "libssl" => :recommended
  depends_on "libssl-extra" if build.with?("libssl")
  depends_on "libcustom" if build.with?("custom-kernel")
  depends_on xcode: :build if build.with?("custom-kernel")
end
"#;
        for (options, expected) in [
            (
                &[][..],
                &["libplain", "libnofancy", "libssl", "libssl-extra"][..],
            ),
            (
                &["with-fancy", "with-liboptional"][..],
                &[
                    "libplain",
                    "libfancy",
                    "liboptional",
                    "libssl",
                    "libssl-extra",
                ][..],
            ),
            (&["without-libssl"][..], &["libplain", "libnofancy"][..]),
        ] {
            let formula = formula_metadata_for(&ruby, "widget", source, options, "macos").await?;
            assert_eq!(formula.dependencies, expected, "options: {options:?}");
        }
        Ok(())
    }

    /// On Linux `uses_from_macos` is a dependency, and its optional and
    /// recommended tags follow the selected options too, in either spelling.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn uses_from_macos_follows_the_selected_options_on_linux() -> Result<()> {
        let Some(ruby) = test_ruby().await? else {
            return Ok(());
        };
        let source = r#"
class Widget < Formula
  version "1.2.3"
  url "https://example.com/widget-1.2.3.tar.gz"
  sha256 "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  uses_from_macos "zlib" => :recommended
  uses_from_macos "bzip2" => :optional
  uses_from_macos({ "libffi" => :optional })
  uses_from_macos "expat", since: :catalina
  uses_from_macos "ncurses", { since: :catalina }
  depends_on "helper" if build.with?("zlib")
end
"#;
        let cases: [(&[&str], &str, &[&str]); 5] = [
            (&[], "macos", &[]),
            (&[], "linux", &["zlib", "expat", "ncurses", "helper"]),
            (
                &["with-bzip2", "with-libffi"],
                "linux",
                &["zlib", "bzip2", "libffi", "expat", "ncurses", "helper"],
            ),
            (&["without-zlib"], "linux", &["expat", "ncurses"]),
            (&["with-bzip2"], "macos", &[]),
        ];
        for (options, os, expected) in cases {
            let formula = formula_metadata_for(&ruby, "widget", source, options, os).await?;
            let mut got = formula.dependencies.clone();
            got.sort();
            let mut want: Vec<String> = expected.iter().map(|s| s.to_string()).collect();
            want.sort();
            assert_eq!(got, want, "{os} with {options:?}");
        }
        Ok(())
    }

    #[test]
    fn reads_where_tap_migrations_move_a_formula() -> Result<()> {
        let migrations = r#"{
            "tart": "openai/tools",
            "orchard": "OpenAI/homebrew-tools/orchard-cli",
            "gone": "homebrew/core",
            "app": "homebrew/cask"
        }"#;
        let moved = |tap: &str, name: &str| {
            Some(TapMigration {
                tap: tap.to_string(),
                name: name.to_string(),
            })
        };
        assert_eq!(
            parse_tap_migration(migrations, "tart")?,
            moved("openai/tools", "tart")
        );
        // a new name, and the tap spelled as its repository, in any case
        assert_eq!(
            parse_tap_migration(migrations, "orchard")?,
            moved("openai/tools", "orchard-cli")
        );
        let core = parse_tap_migration(migrations, "gone")?.unwrap();
        assert!(core.is_core() && !core.is_cask());
        assert!(parse_tap_migration(migrations, "app")?.unwrap().is_cask());
        assert_eq!(parse_tap_migration(migrations, "softnet")?, None);

        for invalid in [
            r#"{"tart": "openai"}"#,
            r#"{"tart": "/tools"}"#,
            r#"{"tart": "openai/tools/../tart"}"#,
            r#"{"tart": ["openai/tools"]}"#,
            "not json",
        ] {
            assert!(
                parse_tap_migration(invalid, "tart").is_err(),
                "{invalid} was accepted"
            );
        }
        Ok(())
    }

    /// A tap's `tap_migrations.json` is read at the commit the formula
    /// lookup used, and a tap without one has no migrations.
    #[tokio::test]
    async fn reads_tap_migrations_from_a_synthetic_tap() -> Result<()> {
        let mut server = mockito::Server::new_async().await;
        // A port reused from an earlier run must not answer from its cache.
        let commit = format!(
            "{:x}{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let moved = server
            .mock(
                "GET",
                format!("/cirruslabs/homebrew-cli/{commit}/tap_migrations.json").as_str(),
            )
            .with_body(r#"{"tart": "openai/tools", "softnet": "openai/tools"}"#)
            .expect(1)
            .create_async()
            .await;
        let plain = server
            .mock(
                "GET",
                format!("/acme/homebrew-tools/{commit}/tap_migrations.json").as_str(),
            )
            .with_status(404)
            .create_async()
            .await;

        let cirruslabs = format!("{}/cirruslabs/homebrew-cli/{commit}", server.url());
        assert_eq!(
            tap_migration_at(&cirruslabs, "tart").await?,
            Some(TapMigration {
                tap: "openai/tools".to_string(),
                name: "tart".to_string(),
            })
        );
        // the second name is read from the cached file
        assert_eq!(
            tap_migration_at(&cirruslabs, "softnet")
                .await?
                .map(|migration| migration.full_name()),
            Some("openai/tools/softnet".to_string())
        );
        assert_eq!(tap_migration_at(&cirruslabs, "cirrus").await?, None);
        let acme = format!("{}/acme/homebrew-tools/{commit}", server.url());
        assert_eq!(tap_migration_at(&acme, "widget").await?, None);
        moved.assert_async().await;
        plain.assert_async().await;
        forget_immutable(&ruby_source_url(&cirruslabs, "tap_migrations.json"));
        Ok(())
    }

    #[cfg(unix)]
    async fn first_compatible(prefix: &Path) -> Option<PathBuf> {
        for ruby in homebrew_rubies(prefix) {
            if ruby_is_compatible(&ruby).await {
                return Some(ruby);
            }
        }
        None
    }

    /// Homebrew's `ruby` is keg-only, so it is found in the prefix rather
    /// than on `PATH`, and only a Ruby 3 or newer is taken.
    #[cfg(unix)]
    #[tokio::test]
    async fn finds_a_ruby_homebrew_keeps_off_path() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let prefix = tempfile::tempdir()?;
        let prefix = prefix.path();
        std::fs::set_permissions(prefix, std::fs::Permissions::from_mode(0o700))?;
        // exits 0 for the version check when `compatible`
        let ruby = |path: &str, compatible: bool| -> Result<PathBuf> {
            let path = prefix.join(path);
            mise_util::file::create_dir_all(path.parent().unwrap())?;
            let status = if compatible { 0 } else { 1 };
            mise_util::file::write(&path, format!("#!/bin/sh\nexit {status}\n"))?;
            // a umask such as 002 would let a group replace it
            for path in path.ancestors().take_while(|dir| *dir != prefix) {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
            }
            Ok(path)
        };
        assert_eq!(first_compatible(prefix).await, None);

        ruby("opt/ruby/bin/ruby", false)?;
        ruby("opt/ruby@2.7/bin/ruby", false)?;
        assert_eq!(first_compatible(prefix).await, None);
        let portable = ruby(
            "Homebrew/Library/Homebrew/vendor/portable-ruby/current/bin/ruby",
            true,
        )?;
        assert_eq!(first_compatible(prefix).await, Some(portable));
        let versioned = ruby("opt/ruby@3.4/bin/ruby", true)?;
        assert_eq!(first_compatible(prefix).await, Some(versioned.clone()));
        let keg = ruby("opt/ruby/bin/ruby", true)?;
        assert_eq!(first_compatible(prefix).await, Some(keg.clone()));
        assert_eq!(homebrew_ruby_candidates(prefix)[0], keg);
        // a Ruby any account could replace is not run
        let bin = prefix.join("opt/ruby/bin");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o777))?;
        assert_eq!(first_compatible(prefix).await, Some(versioned));
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    #[test]
    fn the_sandbox_reads_only_what_a_prefix_ruby_needs() {
        let prefix = Path::new("/srv/brew");
        assert_eq!(
            ruby_read_paths(&prefix.join("opt/ruby/bin/ruby"), prefix),
            [prefix.join("opt"), prefix.join("Cellar")]
        );
        let portable = prefix.join("Homebrew/Library/Homebrew/vendor/portable-ruby");
        assert_eq!(
            ruby_read_paths(&portable.join("current/bin/ruby"), prefix),
            [portable]
        );
        for ruby in ["bin/ruby", "Cellar/ruby/3.4.1/bin/ruby"] {
            assert_eq!(
                ruby_read_paths(&prefix.join(ruby), prefix),
                [prefix.join("opt"), prefix.join("Cellar")],
                "{ruby}"
            );
        }
        assert!(ruby_read_paths(Path::new("/usr/bin/ruby"), prefix).is_empty());
    }
}
