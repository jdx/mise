// Shared template logic for backends
use crate::backend::platform_target::PlatformTarget;
use crate::config::Settings;
use crate::file;
use crate::hash;
use crate::http::HTTP;
use crate::platform::Platform;
use crate::toolset::ToolVersion;
use crate::toolset::ToolVersionOptions;
use crate::ui::progress_report::SingleReport;
use indexmap::IndexSet;
use jdx_err::{Result, WrapErr, bail};
use reqwest::header::HeaderMap;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use super::platform_tokens::{
    BINARY_ARCH_TOKENS, BINARY_OS_TOKENS, is_arch_token, is_os_token, is_platform_or_version_token,
};

/// Regex pattern for matching version suffixes like -v1.2.3, _1.2.3, etc.
static VERSION_PATTERN: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[-_]v?\d+(\.\d+)*(-[a-zA-Z0-9]+(\.\d+)?)?$").unwrap());

// ========== Checksum Fetching Helpers ==========

/// Fetches a checksum for a specific file from a SHASUMS256.txt-style file.
/// Uses cached HTTP requests since the same SHASUMS file is fetched for all platforms.
///
/// The algorithm is detected from the SHASUMS file name (e.g. `*.sha512`,
/// `SHA512SUMS`, defaulting to sha256), since the file lists bare hashes without
/// declaring it.
///
/// # Arguments
/// * `shasums_url` - URL to the SHASUMS256.txt file
/// * `filename` - The filename to look up in the SHASUMS file
///
/// # Returns
/// * `Some("<algo>:<hash>")` if found
/// * `None` if the SHASUMS file couldn't be fetched or filename not found
pub(crate) async fn fetch_checksum_from_shasums_with_headers(
    shasums_url: &str,
    filename: &str,
    headers: &HeaderMap,
) -> Option<String> {
    match HTTP
        .get_text_cached_with_headers(shasums_url, headers)
        .await
    {
        Ok(shasums_content) => {
            let shasums = hash::parse_shasums(&shasums_content);
            let algo = crate::backend::asset_matcher::detect_checksum_algorithm(
                &get_filename_from_url(shasums_url),
            );
            shasums.get(filename).map(|h| format!("{algo}:{h}"))
        }
        Err(e) => {
            debug!("Failed to fetch SHASUMS from {}: {e}", shasums_url);
            None
        }
    }
}

/// Returns `true` if the file at `shasums_url` parses as a SHASUMS-style list
/// with at least one `<hash>  <filename>` entry (as opposed to a bare individual
/// checksum file that has only a hash).
///
/// Used to decide whether a [`fetch_checksum_from_shasums`] miss means "this is
/// an individual checksum file, scan it for the hash" or "this is a SHASUMS list
/// that simply has no row for our artifact" — in which case falling back to a
/// first-hash scan would silently pick another platform's checksum.
pub(crate) async fn shasums_has_entries(shasums_url: &str, headers: &HeaderMap) -> bool {
    match HTTP
        .get_text_cached_with_headers(shasums_url, headers)
        .await
    {
        Ok(content) => !hash::parse_shasums(&content).is_empty(),
        Err(_) => false,
    }
}

/// Fetches a checksum from an individual checksum file (e.g., file.tar.gz.sha256).
/// The checksum file should contain just the hash, optionally followed by filename.
///
/// # Arguments
/// * `checksum_url` - URL to the checksum file (e.g., `https://example.com/file.tar.gz.sha256`)
/// * `algo` - The algorithm name to prefix (e.g., "sha256")
///
/// # Returns
/// * `Some("<algo>:<hash>")` if found
/// * `None` if the checksum file couldn't be fetched
///
/// Uses the in-process cache so that resolving an individual checksum file
/// doesn't re-fetch the same URL already probed by [`fetch_checksum_from_shasums`]
/// / [`shasums_has_entries`] for that platform.
pub(crate) async fn fetch_checksum_from_file_with_headers(
    checksum_url: &str,
    algo: &str,
    headers: &HeaderMap,
) -> Option<String> {
    match HTTP
        .get_text_cached_with_headers(checksum_url, headers)
        .await
    {
        Ok(content) => parse_checksum_file_content(&content, algo),
        Err(e) => {
            debug!("Failed to fetch checksum from {}: {e}", checksum_url);
            None
        }
    }
}

/// [`fetch_checksum_from_shasums_with_headers`] without extra request headers.
pub(crate) async fn fetch_checksum_from_shasums(
    shasums_url: &str,
    filename: &str,
) -> Option<String> {
    fetch_checksum_from_shasums_with_headers(shasums_url, filename, &HeaderMap::new()).await
}

/// [`fetch_checksum_from_file_with_headers`] without extra request headers.
pub(crate) async fn fetch_checksum_from_file(checksum_url: &str, algo: &str) -> Option<String> {
    fetch_checksum_from_file_with_headers(checksum_url, algo, &HeaderMap::new()).await
}

/// The checksum a publisher lists in the individual checksum file at `checksum_url`, for an
/// install that has no checksum pinned. See [`fetch_published_checksum`].
pub(crate) async fn fetch_published_checksum_from_file(
    checksum_url: &str,
    algo: &str,
) -> Result<Option<String>> {
    fetch_published_checksum(checksum_url, |content| {
        parse_checksum_file_content(content, algo)
    })
    .await
}

/// Unlike the `fetch_checksum_from_*` helpers, which treat every failure as "no checksum",
/// this fails unless the answer is clear: a checksum file that exists must list the artifact,
/// and a failed request other than a 404 is an error, so a flaky or interfered-with request
/// cannot turn the check off. Only a 404, a release that never published the file, gives
/// `Ok(None)`.
///
/// This uses the uncached `get_text`: the in-process cache keeps only the message of a failed
/// request, and recognizing a 404 by its message would also match a URL or version that
/// happens to contain "404".
async fn fetch_published_checksum(
    checksum_url: &str,
    parse: impl FnOnce(&str) -> Option<String>,
) -> Result<Option<String>> {
    let content = match HTTP.get_text(checksum_url).await {
        Ok(content) => content,
        Err(e) if is_not_found(&e) => return Ok(None),
        Err(e) => {
            return Err(e)
                .wrap_err_with(|| format!("failed to fetch checksum from {checksum_url}"));
        }
    };
    match parse(&content) {
        Some(checksum) => Ok(Some(checksum)),
        None => bail!("{checksum_url} does not list a checksum for this archive"),
    }
}

/// Whether `e` is an HTTP 404 response, by its status rather than its message.
pub(crate) fn is_not_found(e: &jdx_err::Report) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
            == Some(reqwest::StatusCode::NOT_FOUND)
    })
}

fn parse_checksum_file_content(content: &str, algo: &str) -> Option<String> {
    // PowerShell Get-FileHash output:
    // Hash      : 7FDD...
    for line in content.lines() {
        if let Some((key, value)) = line.split_once(':')
            && key.trim().eq_ignore_ascii_case("hash")
        {
            let hash = value.trim();
            if is_checksum_hex(hash, algo) {
                return Some(format!("{algo}:{}", hash.to_lowercase()));
            }
        }
    }

    // Standard formats are typically "<hash>  <filename>" or just "<hash>".
    content
        .split_whitespace()
        .find(|token| is_checksum_hex(token, algo))
        .map(|hash| format!("{algo}:{}", hash.to_lowercase()))
}

/// Evaluate a checksum expression (expr-lang) against a manifest body to extract
/// a single checksum string for a target platform.
///
/// The raw manifest is injected as a `body` string; `vars` supplies additional
/// context such as `version`, `os`, `arch`, `url`, and `filename` so the
/// expression can select the right entry. The expression must evaluate to an
/// `algo:hash` string. Manifests that store the hash and algorithm separately
/// build the prefix in the expression itself, e.g. `entry.algo + ":" + entry.hash`
/// (or a literal `"sha256:" + entry.hash` when the algorithm is fixed).
///
/// The result is normalized to `algo:hash`. Returns `None` when evaluation fails
/// or the result is not a usable `algo:hash`.
pub(crate) fn eval_checksum_expr(
    expr_str: &str,
    body: &str,
    vars: &[(&str, &str)],
) -> Option<String> {
    use expr::{Context, Value};

    // `fromJSON(body)` builds the whole document.
    if let Err(err) = mise_util::http::ensure_json_values_bounded(body.as_bytes()) {
        debug!("checksum expression not evaluated: {err}");
        return None;
    }
    let mut ctx = Context::default();
    ctx.insert("body".to_string(), Value::String(body.to_string()));
    for (key, value) in vars {
        ctx.insert((*key).to_string(), Value::String((*value).to_string()));
    }

    let env = crate::backend::expr_env::environment();
    match env.eval(expr_str, &ctx) {
        Ok(Value::String(s)) => normalize_checksum(&s),
        Ok(other) => {
            debug!("checksum_expr did not evaluate to a string: {other:?}");
            None
        }
        Err(e) => {
            debug!("failed to evaluate checksum_expr '{expr_str}': {e}");
            None
        }
    }
}

/// Normalize an `algo:hash` checksum string. The algorithm name is
/// case-insensitive (e.g. `SHA256` from a manifest). Returns `None` when the
/// value has no `algo:` prefix or the hash isn't valid hex for that algorithm.
///
/// mise stores and verifies checksums as `algo:hash` everywhere, so a bare hash
/// is rejected rather than guessed — the expression must qualify it (e.g.
/// `"sha256:" + entry.hash`).
fn normalize_checksum(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let Some((algo, hash)) = raw.split_once(':') else {
        debug!("checksum_expr result is not in algo:hash form: {raw}");
        return None;
    };
    let algo = algo.trim().to_ascii_lowercase();
    let hash = hash.trim();
    if is_checksum_hex(hash, &algo) {
        Some(format!("{algo}:{}", hash.to_lowercase()))
    } else {
        debug!("checksum value is not valid {algo} hex: {hash}");
        None
    }
}

fn is_checksum_hex(s: &str, algo: &str) -> bool {
    let expected_len = match algo {
        "sha1" => 40,
        "sha256" | "blake3" => 64,
        "sha512" => 128,
        "md5" => 32,
        _ => return false,
    };

    s.len() == expected_len && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Whether `algorithm` is md5 or sha1. Whoever publishes a file can make a
/// second one with the same such hash, so it still checks a download but is
/// never what pins a file in `mise.lock`.
pub(crate) fn is_weak_checksum_algorithm(algorithm: &str) -> bool {
    algorithm.eq_ignore_ascii_case("md5") || algorithm.eq_ignore_ascii_case("sha1")
}

/// [`is_weak_checksum_algorithm`] for a checksum written `algorithm:hash`.
pub(crate) fn is_weak_checksum(checksum: &str) -> bool {
    checksum
        .split_once(':')
        .is_some_and(|(algorithm, _)| is_weak_checksum_algorithm(algorithm.trim()))
}

/// Whether two checksums of the same algorithm differ. Those of two algorithms can both be right:
/// an install records its own beside the one the config pins.
pub(crate) fn checksums_contradict(configured: &str, recorded: &str) -> bool {
    match (configured.split_once(':'), recorded.split_once(':')) {
        (Some((algorithm, configured)), Some((other, recorded))) => {
            algorithm.trim().eq_ignore_ascii_case(other.trim())
                && !configured.trim().eq_ignore_ascii_case(recorded.trim())
        }
        _ => false,
    }
}

/// Whether `checksum` pins a file in `mise.lock`: `algorithm:hash` with an
/// algorithm mise checks, other than md5 or sha1. A checksum that does not
/// (a bare hash names no algorithm, so no download is checked against it) is
/// replaced by the sha256 of a download checked against it where it can be.
pub(crate) fn is_strong_pin(checksum: &str) -> bool {
    crate::hash::is_verifiable_checksum(checksum) && !is_weak_checksum(checksum)
}

pub(crate) trait VerifiableError: Sized + Send + Sync + 'static {
    fn is_not_found(&self) -> bool;
    fn into_eyre(self) -> jdx_err::Report;
}

impl VerifiableError for jdx_err::Report {
    fn is_not_found(&self) -> bool {
        // The release was found; its checksum could not be read, and the
        // message may quote that download's 404.
        if self
            .chain()
            .any(|cause| cause.is::<super::asset_matcher::UnverifiableAsset>())
        {
            return false;
        }
        // GitHub's answer after mise-versions failed. The status is in the
        // cause, and the message quotes mise-versions' failure and the tag,
        // either of which may hold "404".
        if self
            .chain()
            .any(|cause| cause.is::<mise_util::versions_host::GithubRetryFailed>())
        {
            return mise_util::versions_host::is_not_found(self);
        }
        if self.to_string().contains("404") {
            return true;
        }
        self.chain().any(|cause| {
            if let Some(err) = cause.downcast_ref::<reqwest::Error>() {
                err.status() == Some(reqwest::StatusCode::NOT_FOUND)
            } else {
                false
            }
        })
    }

    fn into_eyre(self) -> jdx_err::Report {
        self
    }
}

/// Builds the ordered list of tags to try for a requested version.
///
/// Every version mise lists has already had its tag decoration removed by
/// `strip_version_prefix`, so the tag has to be reconstructed here. When a tag
/// repeats the configured `version_prefix` -- tag `a-a-1.2.3` with
/// `version_prefix = "a-"` is listed as `a-1.2.3` -- the listed version still
/// starts with the prefix, and re-prefixing it is the only way back to the tag
/// it came from. Prefixing is therefore tried first even in that case, so a
/// version mise listed always round-trips to its own tag; the version is still
/// tried unprefixed afterwards for users who spell out a tag by hand, down to
/// the bare version with every copy of the prefix removed.
///
/// Without a prefix, `v` goes first only for a version that starts with a
/// digit. Any other version already carries its tag's own decoration
/// (`cli-2.6.0`, `kustomize/v5.8.1`), and guessing `vcli-2.6.0` first costs a
/// 404 from mise-versions and another from GitHub before the real tag is tried.
pub(crate) fn tag_candidates(
    version: &str,
    version_prefix: Option<&str>,
    repo: Option<&str>,
) -> Vec<String> {
    let mut candidates = if let Some(prefix) = version_prefix {
        // If a custom prefix is configured, try both prefixed and non-prefixed versions
        let mut candidates = vec![format!("{prefix}{version}"), version.to_string()];
        // Strip one prefix, the inverse of how the version was listed: a
        // `version_prefix` that appears twice in a tag is reached by stripping
        // once, not by stripping everything.
        if let Some(stripped) = version.strip_prefix(prefix) {
            candidates.push(stripped.to_string());
        }
        // Last resort: every copy of the prefix removed. Stripping once is the
        // better guess, but a request written with the prefix repeated used to
        // reach the bare tag this way, so keep it reachable.
        candidates.push(version.trim_start_matches(prefix).to_string());
        candidates
    } else if version == "latest" {
        vec![version.to_string()]
    } else if version.starts_with('v') {
        vec![
            version.to_string(),
            version.trim_start_matches('v').to_string(),
        ]
    } else if version.starts_with(|c: char| c.is_ascii_digit()) {
        vec![format!("v{version}"), version.to_string()]
    } else {
        vec![version.to_string(), format!("v{version}")]
    };

    // Also try repo@version formats (e.g., tectonic@0.15.0) when no prefix is configured
    // Try both the repo short name and full repo name
    // Skip this for "latest" since it's a special keyword, not an actual tag
    if version_prefix.is_none()
        && version != "latest"
        && let Some(full_repo) = repo
    {
        // Try short name first (more common), e.g., "tectonic@0.15.0"
        if let Some(short_name) = full_repo.split('/').next_back() {
            candidates.push(format!("{short_name}@{version}"));
        }
        // Also try full repo name, e.g., "tectonic-typesetting/tectonic@0.15.0"
        candidates.push(format!("{full_repo}@{version}"));
    }

    // An empty or already-prefixed version can produce the same tag twice; don't
    // spend a second request on a tag that was already tried.
    candidates
        .into_iter()
        .collect::<IndexSet<_>>()
        .into_iter()
        .collect()
}

/// The tag a release lookup resolved to earlier in this process, per
/// `(api_url, repo, version, version_prefix)`. The API URL keeps a
/// repository on github.com apart from one of the same name on an enterprise
/// host.
///
/// One command looks the same release up several times -- to resolve an exact
/// version, to select its asset, to detect and to verify its provenance, and
/// again for every lockfile platform -- and a tag that 404s is not cached, so
/// without this every lookup repeats each wrong guess against mise-versions
/// and then GitHub. Only a tag the resolver accepted is recorded, and it is
/// tried first rather than alone, so a stale entry costs a request, not a
/// result.
type ResolvedTagKey = (String, String, String, Option<String>);
static RESOLVED_TAGS: LazyLock<Mutex<HashMap<ResolvedTagKey, String>>> =
    LazyLock::new(Default::default);

fn resolved_tag_key(
    api_url: &str,
    repo: &str,
    version: &str,
    version_prefix: Option<&str>,
) -> ResolvedTagKey {
    (
        api_url.trim_end_matches('/').to_ascii_lowercase(),
        repo.to_ascii_lowercase(),
        version.to_string(),
        version_prefix.map(str::to_string),
    )
}

/// [`try_allowed_release_tags`] over every tag.
#[cfg(test)]
pub(crate) async fn try_release_tags<F, Fut, T, E>(
    version: &str,
    version_prefix: Option<&str>,
    repo: Option<&str>,
    api_url: Option<&str>,
    known_tag: Option<&str>,
    resolver: F,
) -> Result<T>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = std::result::Result<T, E>>,
    E: VerifiableError,
{
    try_allowed_release_tags(
        version,
        version_prefix,
        repo,
        api_url,
        known_tag,
        |_| true,
        resolver,
    )
    .await
}

/// Resolves `version` by trying its tag spellings with `resolver`: the
/// version prefix (if set), a `v` prefix, and `repo@version` forms, over only
/// the tags `allowed` accepts (hints included), for a tool whose options leave
/// some of a version's spellings unlisted.
///
/// `known_tag` -- the tag a version list recorded for `version` -- goes before
/// the guessed spellings. With the `api_url` that `repo` lives on, a tag that
/// already resolved for this release earlier in the process goes first.
///
/// Those two are hints, not answers: one that fails for any reason -- say its
/// release lacks the asset this resolver wants -- moves on to the generated
/// spellings, which keep the old rule of stopping at anything but a 404. If
/// nothing resolves, the hint's own error is the one reported.
pub(crate) async fn try_allowed_release_tags<F, Fut, T, E>(
    version: &str,
    version_prefix: Option<&str>,
    repo: Option<&str>,
    api_url: Option<&str>,
    known_tag: Option<&str>,
    allowed: impl Fn(&str) -> bool,
    resolver: F,
) -> Result<T>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = std::result::Result<T, E>>,
    E: VerifiableError,
{
    let key = repo
        .zip(api_url)
        .map(|(repo, api_url)| resolved_tag_key(api_url, repo, version, version_prefix));
    let resolved = key
        .as_ref()
        .and_then(|key| RESOLVED_TAGS.lock().unwrap().get(key).cloned());
    let hints: IndexSet<String> = resolved
        .into_iter()
        .chain(known_tag.map(str::to_string))
        .filter(|tag| allowed(tag))
        .collect();
    let generated = tag_candidates(version, version_prefix, repo)
        .into_iter()
        .filter(|tag| allowed(tag) && !hints.contains(tag))
        .map(|tag| (tag, false));
    let candidates = hints
        .iter()
        .cloned()
        .map(|tag| (tag, true))
        .chain(generated);

    let mut errors = vec![];
    let mut hint_error = None;
    for (candidate, is_hint) in candidates {
        match resolver(candidate.clone()).await {
            Ok(res) => {
                if let Some(key) = key {
                    RESOLVED_TAGS.lock().unwrap().insert(key, candidate);
                }
                return Ok(res);
            }
            Err(e) if e.is_not_found() => errors.push(e.into_eyre()),
            Err(e) if is_hint => {
                hint_error.get_or_insert(e.into_eyre());
            }
            Err(e) => return Err(e.into_eyre()),
        }
    }
    if let Some(err) = hint_error {
        return Err(err);
    }
    Err(errors
        .pop()
        .unwrap_or_else(|| jdx_err::err!("No matching release found for {version}")))
}

thread_local! {
    /// The platform [`for_target`] lays files out for, in place of this machine's.
    static UNPACK_TARGET: std::cell::RefCell<Option<PlatformTarget>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with the platform-specific option lookups and the `os()`/`arch()`
/// of the templates the install helpers render answering for `target` instead
/// of this machine.
///
/// `mise lock` records what an install on each platform unpacks
/// ([`crate::install_tree`]). It runs the same unpacking code an install runs,
/// on the artifacts it downloaded for `target`, inside this. `f` must not
/// await: the target is kept for the current thread.
pub(crate) fn for_target<T>(target: &PlatformTarget, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<PlatformTarget>);
    impl Drop for Restore {
        fn drop(&mut self) {
            UNPACK_TARGET.with(|current| *current.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(UNPACK_TARGET.with(|current| current.replace(Some(target.clone()))));
    READ_CONTENTS.with(|read| read.set(false));
    FOLDED_CASE.with(|folded| folded.set(false));
    // Every install removes AppleDouble sidecars, macOS after folding their
    // attributes in. Here they are only removed, on every host: the digest
    // holds no attributes, and a stand-in's are made up.
    file::without_appledouble_merge(f)
}

/// The platform [`for_target`] is unpacking for, if any.
pub(crate) fn unpack_target() -> Option<PlatformTarget> {
    UNPACK_TARGET.with(|current| current.borrow().clone())
}

thread_local! {
    /// Whether the last [`for_target`] on this thread read a file's contents
    /// to decide how to lay the install out ([`is_executable`]).
    static READ_CONTENTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the last [`for_target`] on this thread looked up a path that
    /// this host's filesystem, unlike Windows', tells apart by case ([`exists`]).
    static FOLDED_CASE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the files being unpacked are laid out for Windows: inside
/// [`for_target`], whether its target is Windows, and otherwise whether this
/// machine is.
pub(crate) fn unpacks_for_windows() -> bool {
    unpack_target().map_or(cfg!(windows), |target| target.os_name() == "windows")
}

/// Whether the install being laid out runs `path` as a program, by the rule of
/// the platform it is unpacked for ([`unpacks_for_windows`]): on Windows an
/// extension `windows_executable_extensions` lists or a shebang, elsewhere an
/// execute bit. So `mise lock` on Linux picks the same binary for `bin` or
/// `rename_exe` that an install on Windows picks. Inside [`for_target`] the
/// setting's default list counts, whatever this machine sets: a digest has to
/// mean the same on every host, and one whose setting differs does not check
/// Windows digests ([`windows_extensions_are_default`]).
pub(crate) fn is_executable(path: &Path) -> bool {
    if !unpacks_for_windows() {
        return file::is_executable(path);
    }
    if !path.is_file() {
        return false;
    }
    let known = match unpack_target() {
        Some(_) => has_default_windows_extension(path),
        None => file::has_known_executable_extension(path),
    };
    if known {
        return true;
    }
    READ_CONTENTS.with(|read| read.set(true));
    file::has_shebang(path)
}

/// The default of `windows_executable_extensions`, as written.
static DEFAULT_WINDOWS_EXTENSIONS: std::sync::LazyLock<std::collections::BTreeSet<String>> =
    std::sync::LazyLock::new(|| {
        mise_settings::load_defaults()
            .map(|defaults| {
                defaults
                    .windows_executable_extensions
                    .iter()
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    });

/// Whether `path` has an extension the default `windows_executable_extensions`
/// lists, matched as [`file::has_known_executable_extension`] matches the
/// setting: the file's extension lowercased, the listed one as written.
fn has_default_windows_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .map_or(String::new(), |ext| ext.to_string_lossy().to_lowercase());
    DEFAULT_WINDOWS_EXTENSIONS.contains(&ext)
}

/// Whether this machine's `windows_executable_extensions` counts the same
/// files as executable as its default, by which `mise lock` lays out every
/// Windows install ([`is_executable`]). Compared as written, as the setting
/// is matched: `EXE` matches no file, so it is not the default's `exe`.
pub(crate) fn windows_extensions_are_default() -> bool {
    let set: std::collections::BTreeSet<String> = crate::config::Settings::get()
        .windows_executable_extensions
        .iter()
        .cloned()
        .collect();
    set == *DEFAULT_WINDOWS_EXTENSIONS
}

/// The `Contents/MacOS` directories of the macOS app bundles of an install: the
/// one at its root, left by stripping the `.app` wrapper, or those of the
/// `*.app` directories in it, as a disk image unpacks. None when the root holds
/// an executable itself, which keeps the root on `PATH`.
pub(crate) fn app_bundle_bin_paths(install_path: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(install_path) else {
        return vec![];
    };
    let entries: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    if entries.iter().any(|p| p.is_file() && is_executable(p)) {
        return vec![];
    }
    let macos_dir = |bundle: &Path| {
        let dir = bundle.join("Contents").join("MacOS");
        (exists(&dir) && dir.is_dir()).then_some(dir)
    };
    if let Some(dir) = macos_dir(install_path) {
        return vec![dir];
    }
    let mut paths: Vec<PathBuf> = entries
        .iter()
        .filter(|p| p.extension().is_some_and(|ext| ext == "app"))
        .filter_map(|p| macos_dir(p))
        .collect();
    paths.sort();
    paths
}

/// Whether `path` exists, as the install steps that pick a layout by name ask
/// it. Windows finds a file whatever the case of its name, and Linux does not,
/// so when laying out an install for Windows on such a host, a missing `path`
/// with a differently cased match is noted ([`unpack_depends_on_case`]): an
/// install on Windows would find it and lay the files out otherwise.
pub(crate) fn exists(path: &Path) -> bool {
    if path.exists() {
        return true;
    }
    if unpacks_for_windows() && has_case_variant(path) {
        FOLDED_CASE.with(|folded| folded.set(true));
    }
    false
}

/// Whether `path`, which is missing, is there when each component is matched
/// regardless of case, as Windows matches it, Unicode case included.
fn has_case_variant(path: &Path) -> bool {
    let Some(missing) = path.ancestors().take_while(|p| !p.exists()).last() else {
        return false;
    };
    let Some(mut found) = missing.parent().map(Path::to_path_buf) else {
        return false;
    };
    let rest = path.strip_prefix(&found).unwrap_or(path);
    for component in rest.components() {
        let name = component.as_os_str().to_string_lossy().to_lowercase();
        let entry = std::fs::read_dir(&found)
            .into_iter()
            .flatten()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().to_lowercase() == name);
        match entry {
            Some(entry) => found = entry.path(),
            None => return false,
        }
    }
    true
}

/// Whether the last [`for_target`] on this thread laid the install out by a
/// name this host tells apart by case and Windows does not ([`exists`]): the
/// files would not be the ones an install on Windows leaves.
pub(crate) fn unpack_depends_on_case() -> bool {
    FOLDED_CASE.with(|folded| folded.get())
}

/// Whether the last [`for_target`] on this thread chose part of the layout by
/// a file's contents, which a stand-in for the artifact
/// ([`mise_archive_list::stand_in`]) does not have: a digest taken from its
/// files could differ from the real install's.
pub(crate) fn unpack_read_contents() -> bool {
    READ_CONTENTS.with(|read| read.get())
}

/// The platform an install on this machine downloads for: the one the `os` and `arch`
/// settings (`MISE_OS`, `MISE_ARCH`) choose, which are this machine's unless set. Inside
/// [`for_target`], its target.
///
/// Every option lookup and template of an install uses this one, and not the platform mise
/// was built for, so that the `url`, its checksum and the lockfile key name the same build.
/// `baseline` is there on an x64 CPU without AVX2, for `avx2()`.
pub(crate) fn install_target() -> PlatformTarget {
    unpack_target().unwrap_or_else(|| {
        let mut platform = Platform::current();
        if platform.arch == "x64" && !crate::platform::host_has_avx2() {
            let musl = platform.libc() == Some("musl");
            platform.qualifier = Some(if musl { "musl-baseline" } else { "baseline" }.to_string());
        }
        PlatformTarget::new(platform)
    })
}

/// Returns all possible aliases for the platform installs download for (os, arch),
/// with the preferred spelling first (macos/x64, linux/x64, etc): the configured
/// platform (`MISE_OS`, `MISE_ARCH`), or inside [`for_target`], its target.
pub(crate) fn platform_aliases() -> Vec<(String, String)> {
    if let Some(target) = unpack_target() {
        return target_platform_aliases(&target);
    }
    let settings = Settings::get();
    os_arch_aliases(settings.os(), settings.arch())
}

/// The spellings an option key may give `os`, the preferred one first.
fn os_aliases(os: &str) -> Vec<&str> {
    match os {
        "macos" | "darwin" => vec!["macos", "darwin"],
        _ => vec![os],
    }
}

/// The spellings an option key may give `arch`, the preferred one first.
fn arch_aliases(arch: &str) -> Vec<&str> {
    match arch {
        "x64" | "amd64" | "x86_64" => vec!["x64", "amd64", "x86_64"],
        "arm64" | "aarch64" => vec!["arm64", "aarch64"],
        _ => vec![arch],
    }
}

fn os_arch_aliases(os: &str, arch: &str) -> Vec<(String, String)> {
    let mut aliases = vec![];
    for os in os_aliases(os) {
        for arch in arch_aliases(arch) {
            aliases.push((os.to_string(), arch.to_string()));
        }
    }
    aliases
}

/// The preferred spelling of `platform`, an `os-arch` key such as `darwin-amd64`
/// (`macos-x64`). The platform option lookups try every spelling of a platform, so
/// two keys with the same preferred spelling name the same platform.
pub(crate) fn preferred_platform_spelling(platform: &str) -> String {
    let Some((os, arch)) = platform.split_once('-') else {
        return platform.to_string();
    };
    format!("{}-{}", os_aliases(os)[0], arch_aliases(arch)[0])
}

/// Looks up a value in ToolVersionOptions using nested platform key format.
/// Supports nested format (platforms.macos-x64.url) with os-arch dash notation.
/// Also supports both "platforms" and "platform" prefixes.
pub(crate) fn lookup_platform_key(opts: &ToolVersionOptions, key_type: &str) -> Option<String> {
    lookup_platform_value_for_aliases(
        platform_aliases(),
        key_type,
        |key| opts.get_nested_string(key),
        |key| opts.get_string(key),
    )
}

/// Looks up an option value with platform-specific fallback.
/// First tries platform-specific lookup, then falls back to the base key.
///
/// # Arguments
/// * `opts` - The tool version options to search
/// * `key` - The option key to look up (e.g., "bin_path", "checksum")
///
/// # Returns
/// * `Some(value)` if found in platform-specific or base options
/// * `None` if not found
pub(crate) fn lookup_with_fallback(opts: &ToolVersionOptions, key: &str) -> Option<String> {
    lookup_platform_key(opts, key).or_else(|| opts.get_string(key))
}

/// The `url` a download for a platform takes, and the `bin` named with it.
pub(crate) struct PlatformDownload {
    pub(crate) url: Option<String>,
    pub(crate) bin: Option<String>,
}

/// The [`platform_download_on`] the platform installs download for ([`platform_aliases`]).
pub(crate) fn platform_download(opts: &ToolVersionOptions) -> PlatformDownload {
    let (os, arch) = platform_aliases().remove(0);
    platform_download_on(opts, &os, &arch)
}

/// The `url` and `bin` of the download for `os`-`arch`.
///
/// The `url` is that of the first spelling of the platform (`macos-arm64`, then
/// `darwin-arm64`, ...) that sets one, else the top-level `url`. The `bin` is [`platform_bin`]
/// of the spelling that set the `url`. With no platform `url`, the `bin` is looked up by
/// itself, as for an install whose artifact does not come from a `url`.
pub(crate) fn platform_download_on(
    opts: &ToolVersionOptions,
    os: &str,
    arch: &str,
) -> PlatformDownload {
    for (os, arch) in os_arch_aliases(os, arch) {
        let platform = format!("{os}-{arch}");
        if let Some(url) = platform_entry_string(opts, &platform, "url") {
            return PlatformDownload {
                url: Some(url),
                bin: platform_bin(opts, &platform),
            };
        }
    }
    PlatformDownload {
        url: opts.get_string("url"),
        bin: platform_bin(opts, &preferred_platform_spelling(&format!("{os}-{arch}"))),
    }
}

/// The `bin` a download for `platform`, the `os-arch` spelling whose `url` is downloaded, names
/// its binary after: the `bin` of that spelling, else the first `bin` among the other spellings
/// of the same platform (in the order [`lookup_platform_key`] tries them), else the top-level
/// `bin`. The installer, a stub run and `generate tool-stub --lock` all read it here, so they
/// agree on the binary's name.
///
/// A spelling's own `bin` comes first, so a spelling that sets only a `bin` does not name the
/// binary of another spelling's archive that names its own. When the spelling with the `url`
/// sets none, the first other spelling's `bin` is the one earlier releases installed under.
pub(crate) fn platform_bin(opts: &ToolVersionOptions, platform: &str) -> Option<String> {
    let (os, arch) = platform.split_once('-')?;
    platform_entry_string(opts, platform, "bin")
        .or_else(|| {
            os_arch_aliases(os, arch)
                .into_iter()
                .find_map(|(os, arch)| platform_entry_string(opts, &format!("{os}-{arch}"), "bin"))
        })
        .or_else(|| opts.get_string("bin"))
}

/// `key` as `platform`, an `os-arch` key, sets it, under any of the spellings
/// [`lookup_platform_key`] reads, in its order: `platforms.<os>-<arch>.<key>`, the flat
/// `platforms_<os>_<arch>_<key>`, then the same under `platform`.
pub(crate) fn platform_entry_string(
    opts: &ToolVersionOptions,
    platform: &str,
    key: &str,
) -> Option<String> {
    let (os, arch) = platform.split_once('-')?;
    ["platforms", "platform"].into_iter().find_map(|prefix| {
        opts.get_nested_string(&format!("{prefix}.{os}-{arch}.{key}"))
            .or_else(|| opts.get_string(&format!("{prefix}_{os}_{arch}_{key}")))
    })
}

/// Looks up a raw option value with platform-specific fallback.
/// Like [`lookup_with_fallback`] but preserves the original `toml::Value` so
/// callers can distinguish scalar and table forms (e.g. `rename_exe`).
pub(crate) fn lookup_value_with_fallback<'a>(
    opts: &'a ToolVersionOptions,
    key: &str,
) -> Option<&'a toml::Value> {
    lookup_platform_value(opts, key).or_else(|| opts.opts.get(key))
}

fn lookup_nested_value<'a>(opts: &'a ToolVersionOptions, key: &str) -> Option<&'a toml::Value> {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.len() < 2 {
        return None;
    }

    let mut value = opts.opts.get(parts[0])?;
    for part in &parts[1..] {
        let table = value.as_table()?;
        value = table.get(*part)?;
    }
    Some(value)
}

fn lookup_platform_value_for_aliases<T>(
    aliases: Vec<(String, String)>,
    key_type: &str,
    mut nested_lookup: impl FnMut(&str) -> Option<T>,
    mut flat_lookup: impl FnMut(&str) -> Option<T>,
) -> Option<T> {
    for (os, arch) in aliases {
        for prefix in ["platforms", "platform"] {
            let nested_key = format!("{prefix}.{os}-{arch}.{key_type}");
            if let Some(val) = nested_lookup(&nested_key) {
                return Some(val);
            }

            let flat_key = format!("{prefix}_{os}_{arch}_{key_type}");
            if let Some(val) = flat_lookup(&flat_key) {
                return Some(val);
            }
        }
    }
    None
}

/// Returns all possible aliases for a given platform target (os, arch).
fn target_platform_aliases(target: &PlatformTarget) -> Vec<(String, String)> {
    os_arch_aliases(target.os_name(), target.arch_name())
}

/// Looks up a value in ToolVersionOptions for a specific target platform.
/// Used for cross-platform lockfile generation.
pub(crate) fn lookup_platform_key_for_target(
    opts: &ToolVersionOptions,
    key_type: &str,
    target: &PlatformTarget,
) -> Option<String> {
    lookup_platform_value_for_aliases(
        target_platform_aliases(target),
        key_type,
        |key| opts.get_nested_string(key),
        |key| opts.get_string(key),
    )
}

/// Looks up a raw option value for a specific target platform.
pub(crate) fn lookup_platform_value_for_target<'a>(
    opts: &'a ToolVersionOptions,
    key_type: &str,
    target: &PlatformTarget,
) -> Option<&'a toml::Value> {
    lookup_platform_value_for_aliases(
        target_platform_aliases(target),
        key_type,
        |key| lookup_nested_value(opts, key),
        |key| opts.opts.get(key),
    )
}

/// Looks up a raw platform-specific option value.
pub(crate) fn lookup_platform_value<'a>(
    opts: &'a ToolVersionOptions,
    key_type: &str,
) -> Option<&'a toml::Value> {
    lookup_platform_value_for_aliases(
        platform_aliases(),
        key_type,
        |key| lookup_nested_value(opts, key),
        |key| opts.opts.get(key),
    )
}

/// Whether the lookup this list describes would get a value out of `value`.
///
/// Existence is not enough. `ToolVersionOptions`'s nested lookup converts scalars and returns
/// nothing for a table or an array, so a `url` written as either resolves to no URL — and listing
/// its platform as available would send the reader looking for a key that is already there.
fn resolves_to_a_value(value: &toml::Value) -> bool {
    crate::toolset::scalar_value_to_string(value).is_some()
}

/// Lists platform keys (e.g. "macos-x64") for which a given key_type exists (e.g. "url").
pub(crate) fn list_available_platforms_with_key(
    opts: &ToolVersionOptions,
    key_type: &str,
) -> Vec<String> {
    let mut set = IndexSet::new();

    // Gather from flat keys
    for (k, v) in opts.iter() {
        if let Some(rest) = k
            .strip_prefix("platforms_")
            .or_else(|| k.strip_prefix("platform_"))
            && let Some(platform_part) = rest.strip_suffix(&format!("_{}", key_type))
            && resolves_to_a_value(v)
        {
            // Only convert the OS/arch separator underscore to a dash, preserving
            // underscores inside architecture names like x86_64
            let platform_key = if let Some((os_part, rest)) = platform_part.split_once('_') {
                format!("{os_part}-{rest}")
            } else {
                platform_part.to_string()
            };
            set.insert(platform_key);
        }
    }

    // Read the keys that are actually there rather than probing a grid of known OS and arch
    // tokens. The grid could only see platforms it already knew the name of, so a key mise does
    // not recognise -- a typo like `lnux-x64`, an underscore where a dash belongs -- came back as
    // nothing at all, and the caller reported "requires 'url' option" to someone who had written
    // one. Naming what is declared is the whole point of this list.
    //
    // Two shapes, because `ToolVersionOptions::contains_key` resolves both: a nested table, and a
    // literal dotted key at the top level. Together they are a superset of what the grid saw.
    for (k, v) in opts.iter() {
        // `platforms = { "lnux-x64" = { url = "..." } }`
        if k == "platforms" || k == "platform" {
            if let Some(table) = v.as_table() {
                for (platform_key, entry) in table {
                    if entry
                        .as_table()
                        .and_then(|entry| entry.get(key_type))
                        .is_some_and(resolves_to_a_value)
                    {
                        set.insert(platform_key.clone());
                    }
                }
            }
            continue;
        }
        // `"platforms.lnux-x64.url" = "..."` written as one key
        for prefix in ["platforms.", "platform."] {
            if let Some(rest) = k.strip_prefix(prefix)
                && let Some(platform_key) = rest.strip_suffix(&format!(".{key_type}"))
                && resolves_to_a_value(v)
            {
                set.insert(platform_key.to_string());
            }
        }
    }

    set.into_iter().collect()
}

pub(crate) fn template_string(template: &str, tv: &ToolVersion) -> String {
    // `os()`/`arch()` resolve to the platform the option lookups use, so a templated
    // `url` names the build that `checksum_url` and the lockfile key do.
    template_string_for_target(template, tv, &install_target())
}

/// Like [`template_string`] but renders `os()`/`arch()` for an explicit target
/// platform. Used by cross-platform `mise lock` to build URLs and checksum-file URLs for
/// platforms other than the one mise runs on.
pub(crate) fn template_string_for_target(
    template: &str,
    tv: &ToolVersion,
    target: &PlatformTarget,
) -> String {
    render_template(template, &tv.version, tera_for(None, target))
}

/// The template engine whose `os()`, `arch()`, `libc()` and `avx2()` answer for `target`.
/// `dir` is where its functions run commands and read files.
pub(crate) fn tera_for(dir: Option<&Path>, target: &PlatformTarget) -> crate::tera::TeraEngine {
    crate::tera::get_tera_for_target(
        dir,
        target.os_name(),
        target.arch_name(),
        target.qualifier(),
    )
}

/// The template engine for what configures an install: `os()` and `arch()` are those of the
/// platform it downloads for ([`install_target`]).
pub(crate) fn install_tera(dir: Option<&Path>) -> crate::tera::TeraEngine {
    tera_for(dir, &install_target())
}

/// Renders a template that must not fall back to its source text on failure, such as
/// a credential header: sending a literal `{{ env.TOKEN }}` to a server is worse than
/// failing. `version` is only defined for templates rendered for a concrete version.
/// `os()` and `arch()` are those of `target`, the platform the request is for.
pub(crate) fn template_string_strict(
    template: &str,
    version: Option<&str>,
    target: &PlatformTarget,
) -> Result<String> {
    if !crate::tera::contains_template_syntax(template) {
        return Ok(template.to_string());
    }
    let mut ctx = crate::tera::BASE_CONTEXT.clone();
    if let Some(version) = version {
        ctx.insert("version", version);
    }
    let mut tera = tera_for(None, target);
    Ok(crate::tera::render_str(&mut tera, template, &ctx)?)
}

/// Rewrite each legacy `{name}` placeholder of `template` as `{{ name }}`, except a name that
/// `template` also writes as `{{name}}`, for a template that has Tera syntax as well. One Tera
/// render then substitutes the placeholders and turns the text that the config-load render
/// escaped back into the data it was, which a plain replace would leave escaped. A `{` just
/// before a placeholder is escaped, so that it cannot join the new `{{` into `{{{`.
///
/// Only the text between template tags is rewritten. A `{name}` inside a tag, such as in the
/// string argument of `{{ os(macos="t-{version}") }}`, or in a `{% raw %}` block is text that
/// Tera outputs as it is, and a `{{ name }}` put there would come out as those characters.
/// `tera_v1` is whether Tera 1 renders the result, whose strings take no `\` escapes, and
/// not Tera 2; a backend that always renders with one of them passes that one.
pub(crate) fn legacy_placeholders_as_tera(template: &str, names: &[&str], tera_v1: bool) -> String {
    let legacy: Vec<(&str, String)> = names
        .iter()
        .map(|name| (*name, format!("{{{name}}}")))
        .filter(|(_, legacy)| {
            template.contains(legacy.as_str()) && !template.contains(&format!("{{{legacy}}}"))
        })
        .collect();
    if legacy.is_empty() {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(at) = legacy_tag_open(rest, &legacy) {
        let (text, tag) = rest.split_at(at);
        out.push_str(&rewrite_legacy_placeholders(text, &legacy));
        // A raw block is copied whole: what looks like a tag in it, such as an unclosed `{{`,
        // is text, so the scan goes on after its `{% endraw %}`.
        let end = crate::tera::raw_block_end(tag).or_else(|| {
            let close = match tag.as_bytes()[1] {
                b'{' => "}}",
                b'%' => "%}",
                _ => "#}",
            };
            crate::tera::template_tag_end_for(tag, close, tera_v1)
        });
        let Some(end) = end else {
            // an unclosed tag runs to the end, as Tera reads it
            out.push_str(tag);
            return out;
        };
        out.push_str(&tag[..end]);
        rest = &tag[end..];
    }
    out.push_str(&rewrite_legacy_placeholders(rest, &legacy));
    out
}

/// Where the first template tag (`{{`, `{%` or `{#`) of `text` opens. A `{` just before a
/// legacy placeholder is not one: `{{version}` is a `{` and a placeholder, not a tag.
fn legacy_tag_open(text: &str, legacy: &[(&str, String)]) -> Option<usize> {
    let bytes = text.as_bytes();
    (0..bytes.len().saturating_sub(1)).find(|&i| {
        bytes[i] == b'{'
            && matches!(bytes[i + 1], b'{' | b'%' | b'#')
            && !legacy
                .iter()
                .any(|(_, placeholder)| text[i + 1..].starts_with(placeholder.as_str()))
    })
}

/// Rewrite each placeholder in `text`, which holds no template tag, as a Tera expression.
fn rewrite_legacy_placeholders(text: &str, legacy: &[(&str, String)]) -> String {
    let mut out = text.to_string();
    for (name, placeholder) in legacy {
        if !out.contains(placeholder.as_str()) {
            continue;
        }
        let mut next = String::with_capacity(out.len());
        let mut pieces = out.split(placeholder.as_str()).peekable();
        while let Some(piece) = pieces.next() {
            next.push_str(piece);
            if pieces.peek().is_some() {
                if next.ends_with('{') {
                    next.pop();
                    next.push_str("{{ \"{\" }}");
                }
                next.push_str(&format!("{{{{ {name} }}}}"));
            }
        }
        out = next;
    }
    out
}

/// [`template_string_for_target`] that is `None` where it would fall back to
/// the template's own text because it does not render. It has no effects: a
/// template that runs a command or reads a file or the environment does not
/// render.
pub(crate) fn try_template_string_for_target(
    template: &str,
    tv: &ToolVersion,
    target: &PlatformTarget,
) -> Option<String> {
    if !crate::tera::contains_template_syntax(template) {
        return Some(template_string_for_target(template, tv, target));
    }
    let mut tera = crate::tera::get_tera_for_target_without_exec(
        None,
        target.os_name(),
        target.arch_name(),
        target.qualifier(),
    );
    let mut ctx = crate::tera::BASE_CONTEXT.clone();
    ctx.insert("version", &tv.version);
    let legacy = template.contains("{version}") && !template.contains("{{version}}");
    let source = if legacy {
        legacy_placeholders_as_tera(template, &["version"], tera.is_v1())
    } else {
        template.to_string()
    };
    crate::tera::render_str(&mut tera, &source, &ctx).ok()
}

fn render_template(template: &str, version: &str, mut tera: crate::tera::TeraEngine) -> String {
    // Check for legacy {version} syntax and emit deprecation warning
    let legacy = template.contains("{version}") && !template.contains("{{version}}");
    if legacy {
        deprecated_at!(
            "2026.3.0",
            "2027.3.0",
            "legacy-version-template",
            "Use {{{{ version }}}} instead of {{version}} in URL templates"
        );
    }
    let legacy_replace = || template.replace("{version}", version);

    if !crate::tera::contains_template_syntax(template) {
        return if legacy {
            legacy_replace()
        } else {
            template.to_string()
        };
    }

    // Use Tera rendering for templates
    // Supports {{ version }}, {{ os() }}, {{ arch() }}, etc.
    let mut ctx = crate::tera::BASE_CONTEXT.clone();
    ctx.insert("version", version);

    let source = if legacy {
        legacy_placeholders_as_tera(template, &["version"], tera.is_v1())
    } else {
        template.to_string()
    };
    match crate::tera::render_str(&mut tera, &source, &ctx) {
        Ok(rendered) => rendered,
        Err(e) => {
            warn!("Failed to render template '{}': {}", template, e);
            if legacy {
                legacy_replace()
            } else {
                template.to_string()
            }
        }
    }
}

pub fn get_filename_from_url(url_str: &str) -> String {
    let filename = if let Some(name) = super::github::workflow::artifact_name_in_url(url_str) {
        name.to_string()
    } else if let Ok(url) = url::Url::parse(url_str) {
        // Use proper URL parsing to get the path and extract filename
        url.path_segments()
            .and_then(|mut segments| segments.next_back())
            .filter(|segment| !segment.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "download".to_string())
    } else {
        // Fallback to simple parsing for non-URL strings or malformed URLs
        url_str
            .split('/')
            .next_back()
            .unwrap_or(url_str)
            .to_string()
    };
    // Callers join this under a download directory. Decoding can turn `%2F` or
    // `%2E%2E` into path syntax, so an unusable result keeps the encoded name,
    // which stays a single inert component (as brew casks do). A raw name that
    // would itself leave the directory, such as a literal `C:x` on Windows, is
    // not used at all.
    match urlencoding::decode(&filename) {
        Ok(decoded) if !is_unusable_file_name(&decoded) => decoded.into_owned(),
        _ if !escapes_directory(&filename) => filename,
        _ => "download".to_string(),
    }
}

/// Whether `name` joined under a directory would name something other than a
/// file in it. On Windows a `:` makes it a drive or a stream.
fn escapes_directory(name: &str) -> bool {
    name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\0'])
        || (cfg!(windows) && name.contains(['\\', ':']))
}

/// Whether `name` cannot stand as a single path component under a directory.
/// The Windows-only rules are path syntax there and ordinary names elsewhere.
fn is_unusable_file_name(name: &str) -> bool {
    if escapes_directory(name) {
        return true;
    }
    cfg!(windows)
        && (name.ends_with([' ', '.'])
            || name
                .chars()
                .any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*')))
}

/// Whether anything describes what is inside the archive.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArchiveLayout {
    /// A signed manifest names each executable by path, so a file has to keep
    /// the name it was given: renaming it would put it somewhere the manifest
    /// does not point.
    Declared,
    /// Nothing describes the release, so mise reads the layout off the archive
    /// and may tidy an obvious platform suffix off a lone binary.
    Guessed,
}

/// The format [`install_artifact`] reads the artifact at `file_path` as: the
/// `format` option (options as [`ToolVersionOptions::literal`] gives them), or
/// else what its file name says.
pub(crate) fn artifact_format(
    opts: &ToolVersionOptions,
    file_path: &Path,
) -> file::ExtractionFormat {
    if let Some(format_opt) = lookup_with_fallback(opts, "format") {
        file::ExtractionFormat::from_ext(&format_opt).unwrap_or(file::ExtractionFormat::Raw)
    } else {
        file::ExtractionFormat::from_file_name(
            &file_path.file_name().unwrap_or_default().to_string_lossy(),
        )
    }
}

pub(crate) fn install_artifact(
    tv: &crate::toolset::ToolVersion,
    file_path: &Path,
    opts: &ToolVersionOptions,
    layout: ArchiveLayout,
    pr: Option<&dyn SingleReport>,
) -> jdx_err::Result<()> {
    // `bin_path` is rendered, so it reads the escaped options; every other
    // option here names a file or a count and reads the plain text.
    let template_opts = opts;
    let opts = &opts.literal();
    let install_path = tv.install_path();
    let mut strip_components = lookup_platform_key(opts, "strip_components")
        .or_else(|| opts.get_string("strip_components"))
        .and_then(|s| s.parse().ok());

    // `bin` historically accepts a path within the install directory (for
    // example `bin/tiny`), while rename_exe names a file in one search dir.
    if let Some(name) = platform_download(opts).bin {
        ensure_safe_relative_bin_path("bin", &name)?;
    }
    // Table-form rename_exe is not a scalar and is validated in apply_rename_exe.
    if let Some(name) = lookup_with_fallback(opts, "rename_exe") {
        ensure_plain_bin_name("rename_exe", &name)?;
    }
    let bin_path = lookup_with_fallback(template_opts, "bin_path")
        .map(|template| render_bin_path(&template, tv))
        .transpose()?;

    file::remove_all(&install_path)?;
    file::create_dir_all(&install_path)?;

    let format = artifact_format(opts, file_path);

    // Get file extension and detect format
    let file_name = file_path.file_name().unwrap().to_string_lossy();

    if !format.is_archive() && format != file::ExtractionFormat::Raw {
        // Handle compressed single binary
        let ext = Path::new(&*file_name)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let decompressed_name = file_name.trim_end_matches(&format!(".{}", ext));

        // Determine the destination path with support for bin_path
        let rename_exe = lookup_with_fallback(opts, "rename_exe");
        let dest = if let Some(bin_path) = &bin_path {
            let bin_dir = install_path.join(bin_path);
            file::create_dir_all(&bin_dir)?;
            if let Some(rename_to) = rename_exe {
                bin_dir.join(rename_binary_name(decompressed_name, &rename_to))
            } else {
                bin_dir.join(decompressed_name)
            }
        } else if let Some(bin_name) = platform_download(opts).bin {
            install_path.join(bin_name_for_download(decompressed_name, &bin_name))
        } else if let Some(rename_to) = rename_exe {
            install_path.join(rename_binary_name(decompressed_name, &rename_to))
        } else {
            // Auto-clean binary names by removing OS/arch suffixes
            let cleaned_name = clean_binary_name(decompressed_name, Some(&tv.ba().tool_name));
            install_path.join(cleaned_name)
        };

        file::decompress_file(file_path, &dest, format)?;

        file::make_executable(&dest)?;
    } else if format == file::ExtractionFormat::Raw {
        // Copy the file directly to the bin_path directory or install_path
        if let Some(bin_path) = &bin_path {
            let bin_dir = install_path.join(bin_path);
            file::create_dir_all(&bin_dir)?;
            let original_name = file_path.file_name().unwrap().to_string_lossy();
            let dest_name = lookup_with_fallback(opts, "rename_exe")
                .map(|rename_to| rename_binary_name(&original_name, &rename_to))
                .unwrap_or_else(|| original_name.to_string());
            let dest = bin_dir.join(dest_name);
            file::copy(file_path, &dest)?;
            file::make_executable(&dest)?;
        } else if let Some(bin_name) = platform_download(opts).bin {
            // If bin is specified, rename the file to this name
            let original_name = file_path.file_name().unwrap().to_string_lossy();
            let dest = install_path.join(bin_name_for_download(&original_name, &bin_name));
            file::copy(file_path, &dest)?;
            file::make_executable(&dest)?;
        } else if let Some(rename_to) = lookup_with_fallback(opts, "rename_exe") {
            let original_name = file_path.file_name().unwrap().to_string_lossy();
            let dest = install_path.join(rename_binary_name(&original_name, &rename_to));
            file::copy(file_path, &dest)?;
            file::make_executable(&dest)?;
        } else {
            // Always auto-clean binary names by removing OS/arch suffixes
            let original_name = file_path.file_name().unwrap().to_string_lossy();
            let cleaned_name = clean_binary_name(&original_name, Some(&tv.ba().tool_name));
            let dest = install_path.join(cleaned_name);
            file::copy(file_path, &dest)?;
            file::make_executable(&dest)?;
        }
    } else {
        // Handle archive formats
        // Auto-detect if we need strip_components=1 before extracting
        // Only do this if strip_components was not explicitly set by the user AND bin_path is not configured
        if strip_components.is_none()
            && bin_path.is_none()
            && let Ok(should_strip) = file::should_strip_components(file_path, format)
            && should_strip
        {
            debug!("Auto-detected single directory archive, extracting with strip_components=1");
            strip_components = Some(1);
        }
        let extract_opts = file::ExtractOptions {
            strip_components: strip_components.unwrap_or(0),
            pr,
            ..Default::default()
        };

        // Extract with determined strip_components
        file::extract_archive(file_path, &install_path, format, &extract_opts)?;
        // The steps below rename, chmod and link paths under the install
        // directory by name, so a link the archive shipped must not lead out.
        file::ensure_symlinks_stay_within(&install_path)?;

        // Extract just the repo name from tool_name (e.g., "opsgenie/opsgenie-lamp" -> "opsgenie-lamp")
        let full_tool_name = tv.ba().tool_name.as_str();
        let tool_name = full_tool_name.rsplit('/').next().unwrap_or(full_tool_name);

        // Determine search directory based on bin_path option
        let explicit_bin_path = bin_path.as_ref().map(|p| install_path.join(p));

        // Handle bin= option for archives (renames executable to specified name)
        // bin= values are relative to install_path, so always use install_path or explicit bin_path
        if let Some(bin_name) = platform_download(opts).bin {
            let search_dir = explicit_bin_path.as_deref().unwrap_or(&install_path);
            make_configured_bin_executable(search_dir, &bin_name)?;
            rename_executable_in_dir(search_dir, &bin_name, Some(tool_name))?;
        }

        // Handle rename_exe option for archives
        // When bin_path is not explicitly set, auto-detect bin/ subdirectory to match
        // the same logic used by discover_bin_paths() for PATH construction
        if let Some(rename_value) = lookup_value_with_fallback(opts, "rename_exe") {
            let search_dir = archive_bin_search_dir(&install_path, explicit_bin_path.as_deref());
            apply_rename_exe(&search_dir, rename_value, Some(tool_name))?;
        }

        // When neither bin= nor rename_exe= is set, auto-clean a single extracted
        // binary whose filename carries an OS/arch platform suffix (e.g. a linux
        // archive shipping `tool-macos-aarch64`), mirroring the behavior for
        // single-file (non-archive) downloads. See discussion #6532.
        if may_clean_archive_binary(layout, opts) {
            let search_dir = archive_bin_search_dir(&install_path, explicit_bin_path.as_deref());
            auto_clean_single_archive_binary(&search_dir, tool_name)?;
        }
    }
    Ok(())
}

/// Directory to search for an archive's executable: an explicit `bin_path` when
/// configured, else the conventional `bin/` subdirectory if it exists, else the
/// install root. Mirrors the `bin/` auto-detection used by `discover_bin_paths()`
/// for PATH construction so renaming/auto-cleaning targets the same location.
fn archive_bin_search_dir(install_path: &Path, explicit_bin_path: Option<&Path>) -> PathBuf {
    if let Some(dir) = explicit_bin_path {
        return dir.to_path_buf();
    }
    let bin_dir = install_path.join("bin");
    if exists(&bin_dir) && bin_dir.is_dir() {
        bin_dir
    } else {
        install_path.to_path_buf()
    }
}

/// When an archive contains a single binary whose filename carries an OS/arch
/// platform suffix (e.g. `tool-macos-aarch64`), rename it to the cleaned name
/// (`tool`), matching what single-file (non-archive) downloads already do.
///
/// Only acts when the directory holds exactly one file (after dropping hidden
/// files, LICENSE/README, and docs) and cleaning actually changes its name, so
/// multi-file archives and files without a platform suffix are left untouched.
/// See discussion #6532.
/// Whether mise may rename the archive's lone binary to the tool's name.
/// Only when nothing else has said what the file should be called: not when
/// the caller was handed a manifest, and not when `bin=` or `rename_exe=`
/// already names it.
fn may_clean_archive_binary(layout: ArchiveLayout, opts: &ToolVersionOptions) -> bool {
    layout == ArchiveLayout::Guessed
        && platform_download(opts).bin.is_none()
        && lookup_value_with_fallback(opts, "rename_exe").is_none()
}

fn auto_clean_single_archive_binary(dir: &Path, tool_name: &str) -> jdx_err::Result<()> {
    // Only act on an unambiguously single-binary archive: exactly one file after
    // dropping obvious non-binaries (hidden files, LICENSE/README, and known doc
    // extensions via should_skip_file). Any other companion file makes the
    // archive multi-file and we must not rename — a clean-named companion binary
    // and a plain metadata file (e.g. CHANGELOG) are indistinguishable when a zip
    // extracts them without an exec bit and they carry no platform suffix, so the
    // only safe, deterministic choice is to leave multi-file archives untouched
    // (users can disambiguate with `bin=`/`rename_exe=`). See discussion #6532.
    let files = file::ls(dir)?
        .into_iter()
        .filter(|p| p.is_file())
        .filter(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            !should_skip_file(&name, true)
        })
        .collect::<Vec<_>>();
    let [path] = files.as_slice() else {
        return Ok(());
    };
    let file_name = path.file_name().unwrap().to_string_lossy().to_string();
    let cleaned_name = clean_binary_name(&file_name, Some(tool_name));
    // The sole file has no platform suffix; nothing to clean.
    if cleaned_name == file_name {
        return Ok(());
    }
    let dest = dir.join(&cleaned_name);
    if exists(&dest) {
        return Ok(());
    }
    file::rename(path, &dest)?;
    file::make_executable(&dest)?;
    debug!("Auto-cleaned archive binary {file_name} -> {cleaned_name}");
    Ok(())
}

fn make_configured_bin_executable(search_dir: &Path, bin_name: &str) -> Result<()> {
    ensure_safe_relative_bin_path("bin", bin_name)?;
    let bin_path = search_dir.join(bin_name);
    if exists(&bin_path) && bin_path.is_file() {
        file::make_executable(bin_path)?;
    }
    Ok(())
}

/// The checksum the lockfile records for this platform, if the entry describes
/// the download of `url`. It names a kept download that can be reused, and is
/// still checked after the download. An entry written for another URL, such as
/// before a setting changed where the tool is fetched from, pins nothing, and
/// neither does a checksum no download has confirmed (`checksum_source`).
pub(crate) fn lock_checksum(
    tv: &crate::toolset::ToolVersion,
    platform_key: &str,
    url: &str,
) -> Option<String> {
    let info = tv.lock_platforms.get(platform_key)?;
    if info.url.is_some() && !is_lock_url(info.url.as_deref(), url) {
        return None;
    }
    info.pin_checksum().cloned()
}

/// `url` as a lockfile records it: without the login that fetches it. The
/// lockfile is committed, and the login in a mirror setting (`node.mirror_url`,
/// `go.download_mirror`, `ruby.precompiled_url`) is the user's own.
pub(crate) fn lock_url(url: &str) -> String {
    mise_util::redactions::strip_url_credentials_in_value(url).into_owned()
}

/// Whether the lockfile URL `locked` names the artifact downloaded from `url`.
/// A login is no part of that, on either side: `url` carries the one in the
/// user's config, and an existing lockfile entry may carry one too. Neither is
/// spelling: `https://host:443/a` names the same artifact as `https://host/a`,
/// which is how a URL with a login put back on is written out.
pub(crate) fn is_lock_url(locked: Option<&str>, url: &str) -> bool {
    locked.is_some_and(|locked| {
        let (locked, url) = (lock_url(locked), lock_url(url));
        locked == url
            || matches!(
                (url::Url::parse(&locked), url::Url::parse(&url)),
                (Ok(locked), Ok(url)) if locked == url
            )
    })
}

/// A URL from mise.lock as it is downloaded. The lockfile records it without
/// a login, so an artifact on the server of `base`, the mirror or channel the
/// user configured (same scheme, host and port), is fetched with the login
/// configured there. A URL with a login of its own, or on another server,
/// is returned as it is.
pub(crate) fn with_login_of(mut url: url::Url, base: &url::Url) -> url::Url {
    if url.username().is_empty() && url.password().is_none() && url.origin() == base.origin() {
        let _ = url.set_username(base.username());
        let _ = url.set_password(base.password());
    }
    url
}

/// [`lock_url`] for a `mise lock` entry of the artifact at `url`. With no
/// checksum yet, or only an md5 or sha1 one, and lockfile generation on, the
/// artifact is hashed through `url` itself, checked against the weak checksum
/// and pinned by its sha256: the recorded URL, without its login, would only
/// answer with an authentication error when `mise lock` hashed it.
///
/// `headers` are sent with that download, as the install sends them; they
/// are not recorded.
pub(crate) async fn resolve_lock_url(
    url: &str,
    headers: Option<&crate::lockfile::DownloadHeaders>,
    checksum: &mut Option<String>,
) -> Result<String> {
    let lock_url = lock_url(url);
    if checksum.as_deref().is_none_or(is_weak_checksum)
        && lock_url != url
        && crate::config::Settings::get().generate_lockfiles()
    {
        crate::lockfile::generate::download_for_strong_checksum(url, headers, checksum).await?;
    }
    Ok(lock_url)
}

/// The locked entry `info`, whose archive `archive` was just downloaded from
/// `download_url` and verified, as the lockfile update writes it: without the
/// login an older mise.lock recorded in its URLs, as a fresh install records
/// them. When the download sent a login, from mise.lock or from the user's
/// config, and `info` has no sha256, blake3 or sha512 pin, the archive is
/// pinned by its sha256 now: `mise lock` could not fetch it through the
/// recorded URL, which has no login. A strong pin is left as it is.
pub(crate) fn forget_locked_login(
    info: &mut crate::lockfile::PlatformInfo,
    download_url: &str,
    archive: &Path,
) -> Result<()> {
    pin_download_with_login(
        &mut info.checksum,
        &mut info.checksum_source,
        download_url,
        archive,
    )?;
    info.url = info.url.as_deref().map(lock_url);
    info.url_api = info.url_api.as_deref().map(lock_url);
    Ok(())
}

/// The pin [`forget_locked_login`] gives an entry, for any lockfile entry's
/// `checksum` and `checksum_source`: when `download_url` holds a login and
/// `checksum` is missing or md5 or sha1, it becomes the sha256 of `archive`,
/// downloaded from there and verified.
pub(crate) fn pin_download_with_login(
    checksum: &mut Option<String>,
    checksum_source: &mut Option<crate::lockfile::ChecksumSource>,
    download_url: &str,
    archive: &Path,
) -> Result<()> {
    if lock_url(download_url) != download_url && checksum.as_deref().is_none_or(is_weak_checksum) {
        *checksum = Some(format!("sha256:{}", hash::file_hash_sha256(archive, None)?));
        *checksum_source = None;
    }
    Ok(())
}

/// The checksum a tool pinned for this platform, in its options or in the
/// lockfile.
pub(crate) fn pinned_checksum(
    tv: &crate::toolset::ToolVersion,
    platform_key: &str,
    opts: &crate::toolset::ToolVersionOptions,
) -> Option<String> {
    lookup_with_fallback(&opts.literal(), "checksum").or_else(|| {
        tv.lock_platforms
            .get(platform_key)
            .and_then(|platform| platform.pin_checksum().cloned())
    })
}

pub(crate) fn verify_artifact(
    _tv: &crate::toolset::ToolVersion,
    file_path: &Path,
    opts: &crate::toolset::ToolVersionOptions,
    pr: Option<&dyn SingleReport>,
) -> Result<()> {
    let opts = &opts.literal();
    // Check platform-specific checksum first, then fall back to generic
    let checksum = lookup_with_fallback(opts, "checksum");

    if let Some(checksum) = checksum {
        verify_checksum_str(file_path, &checksum, pr)?;
    }

    // Check platform-specific size first, then fall back to generic
    let size_str = lookup_with_fallback(opts, "size");

    if let Some(size_str) = size_str {
        let expected_size: u64 = size_str
            .parse()
            .wrap_err_with(|| format!("invalid size option: {size_str}"))?;
        let actual_size = file_path.metadata()?.len();
        if actual_size != expected_size {
            bail!(
                "Size mismatch: expected {}, got {}",
                expected_size,
                actual_size
            );
        }
    }

    Ok(())
}

pub(crate) fn verify_checksum_str(
    file_path: &Path,
    checksum: &str,
    pr: Option<&dyn SingleReport>,
) -> Result<()> {
    if let Some((algo, hash_str)) = checksum.split_once(':') {
        hash::ensure_checksum(file_path, hash_str, pr, algo)?;
    } else {
        bail!("Invalid checksum format: {}", checksum);
    }
    Ok(())
}

/// File extensions that indicate non-binary files.
const SKIP_EXTENSIONS: &[&str] = &[".txt", ".md", ".json", ".yml", ".yaml"];

/// File names (case-insensitive) that should be skipped when looking for executables.
const SKIP_FILE_NAMES: &[&str] = &["LICENSE", "README"];

/// Checks if a file should be skipped when searching for executables.
///
/// # Arguments
/// * `file_name` - The file name to check
/// * `strict` - If true, also checks against SKIP_FILE_NAMES and README.* patterns
///
/// # Returns
/// * `true` if the file should be skipped (not a binary)
/// * `false` if the file might be a binary
fn should_skip_file(file_name: &str, strict: bool) -> bool {
    // Skip hidden files
    if file_name.starts_with('.') {
        return true;
    }

    // Skip known non-binary extensions
    if SKIP_EXTENSIONS.iter().any(|ext| file_name.ends_with(ext)) {
        return true;
    }

    // In strict mode, also skip LICENSE/README files
    if strict {
        let upper = file_name.to_uppercase();
        if SKIP_FILE_NAMES.iter().any(|name| upper == *name) || upper.starts_with("README.") {
            return true;
        }
    }

    false
}

/// Renames the first executable file found in a directory to a new name.
/// Used by the `rename_exe` and `bin` options to rename binaries after archive extraction.
///
/// # Parameters
/// - `dir`: The directory to search for executables
/// - `new_name`: The new name for the executable
/// - `tool_name`: Optional hint for finding non-executable files by name matching.
///   When provided, if no executable is found, will search for files matching the tool name
///   and make them executable before renaming.
pub(crate) fn rename_executable_in_dir(
    dir: &Path,
    new_name: &str,
    tool_name: Option<&str>,
) -> jdx_err::Result<()> {
    // This helper is shared by `bin`, which may be a nested path within the
    // install directory, and scalar `rename_exe`, which is validated as a plain
    // file name by apply_rename_exe before reaching here.
    ensure_safe_relative_bin_path("rename target", new_name)?;
    let target_path = dir.join(new_name);

    // Check if target already exists before iterating
    // (read_dir order is non-deterministic, so we must check first)
    if exists(&target_path) && target_path.is_file() && is_executable(&target_path) {
        return Ok(());
    }

    // Check for stripped macOS .app bundle (Contents/MacOS at root level)
    // This happens when auto-strip removes the .app wrapper directory
    let contents_macos = dir.join("Contents").join("MacOS");
    if exists(&contents_macos) && contents_macos.is_dir() {
        // Rename within Contents/MacOS instead of moving to root
        let target_in_macos = contents_macos.join(new_name);
        if rename_executable_in_app_bundle(&contents_macos, &target_in_macos, tool_name)? {
            return Ok(());
        }
    }

    // Check for macOS .app bundles and look inside Contents/MacOS/
    for entry in file::ls(dir)? {
        if entry.is_dir() {
            let dir_name = entry.file_name().unwrap().to_string_lossy();
            if dir_name.ends_with(".app") {
                let macos_dir = entry.join("Contents").join("MacOS");
                if exists(&macos_dir) && macos_dir.is_dir() {
                    // Try to rename executable inside the .app bundle
                    if rename_executable_in_app_bundle(&macos_dir, &target_path, tool_name)? {
                        return Ok(());
                    }
                }
            }
        }
    }

    // First pass: Find executables in the directory (non-recursive for top level)
    // When tool_name is available, prefer an exact match, then a substring match,
    // then fall back to the first executable found.
    let mut substring_match: Option<PathBuf> = None;
    let mut fallback_path: Option<PathBuf> = None;
    for path in file::ls(dir)? {
        if path.is_file() && is_executable(&path) {
            let file_name = path.file_name().unwrap().to_string_lossy();
            if should_skip_file(&file_name, false) {
                continue;
            }
            if let Some(tool_name) = tool_name {
                if *file_name == *tool_name {
                    let target_path_with_extension =
                        keep_required_extensions(dir, &file_name, new_name, target_path);
                    move_executable(&path, &target_path_with_extension)?;
                    debug!(
                        "Renamed {} to {}",
                        path.display(),
                        target_path_with_extension.display()
                    );
                    return Ok(());
                }
                if file_name.to_lowercase().contains(&tool_name.to_lowercase()) {
                    if substring_match.is_none() {
                        substring_match = Some(path);
                    }
                } else if fallback_path.is_none() {
                    fallback_path = Some(path);
                }
            } else {
                let target_path_with_extension =
                    keep_required_extensions(dir, &file_name, new_name, target_path);
                move_executable(&path, &target_path_with_extension)?;
                debug!(
                    "Renamed {} to {}",
                    path.display(),
                    target_path_with_extension.display()
                );
                return Ok(());
            }
        }
    }
    // Prefer substring match over arbitrary fallback
    let best_match = substring_match.or(fallback_path);
    if let Some(path) = best_match {
        let file_name = path.file_name().unwrap().to_string_lossy();
        let target_path_with_extension =
            keep_required_extensions(dir, &file_name, new_name, target_path.clone());
        move_executable(&path, &target_path_with_extension)?;
        debug!(
            "Renamed {} to {} (fallback)",
            path.display(),
            target_path_with_extension.display()
        );
        return Ok(());
    }

    // Second pass: Find non-executable files by name matching (for ZIP archives without exec bit)
    if let Some(tool_name) = tool_name {
        for path in file::ls(dir)? {
            if path.is_file() {
                let file_name = path.file_name().unwrap().to_string_lossy();
                if should_skip_file(&file_name, true) {
                    continue;
                }

                // Check if filename matches tool name pattern or the target name
                if file_name.to_lowercase().contains(&tool_name.to_lowercase())
                    || *file_name == *new_name
                {
                    let target_path_with_extension =
                        keep_required_extensions(dir, &file_name, new_name, target_path);

                    file::make_executable(&path)?;
                    move_executable(&path, &target_path_with_extension)?;
                    debug!(
                        "Found and renamed {} to {} (added exec permissions)",
                        path.display(),
                        target_path_with_extension.display()
                    );
                    return Ok(());
                }
            }
        }
    }

    Ok(())
}

/// Applies the `rename_exe` option to freshly-extracted archive contents.
///
/// Two forms are supported:
/// - String — `rename_exe = "plz"` — renames the tool's primary executable
///   (located via the `tool_name` hint) to the given name. This is the original
///   single-binary behavior.
/// - Table — `rename_exe = { "ols-*" = "ols", "odinfmt-*" = "odinfmt" }` — renames
///   every matched executable. Keys are source names that may contain glob
///   patterns (matched against the file name); values are the new names. This
///   lets archives that ship several binaries expose all of them under clean
///   names.
pub(crate) fn apply_rename_exe(
    search_dir: &Path,
    value: &toml::Value,
    tool_name: Option<&str>,
) -> jdx_err::Result<()> {
    match value {
        toml::Value::Table(entries) => {
            // Validate every target before renaming anything, so a bad entry
            // fails the install without leaving a half-applied table.
            for target in entries.values() {
                if let Some(target) = target.as_str() {
                    ensure_plain_bin_name("rename_exe", target)?;
                }
            }
            // Snapshot the directory once and consume each matched file, so a
            // rename's *output* can never become a later entry's *input*
            // (e.g. `tool-*`→`tool` then `tool`→`x` must not rename twice) and a
            // single file satisfies at most one mapping. `file::ls` is sorted, so
            // a glob matching several files resolves deterministically.
            let mut available: Vec<PathBuf> = file::ls(search_dir)?
                .into_iter()
                // Do not follow archive-provided symlinks: chmod on a symlink
                // follows its target and could change permissions outside the
                // extraction directory.
                .filter(|p| {
                    matches!(
                        p.symlink_metadata(),
                        Ok(metadata) if metadata.file_type().is_file()
                    )
                })
                .collect();
            for (source, target) in entries {
                let Some(target) = target.as_str() else {
                    warn!("rename_exe: target for '{source}' is not a string, skipping");
                    continue;
                };
                match take_matching(&mut available, source)? {
                    Some(path) => {
                        let file_name = path.file_name().unwrap().to_string_lossy().to_string();
                        finish_rename(search_dir, &path, &file_name, target)?;
                    }
                    None => warn!(
                        "rename_exe: no file matching '{source}' found in {}",
                        search_dir.display()
                    ),
                }
            }
            Ok(())
        }
        toml::Value::String(new_name) => {
            ensure_plain_bin_name("rename_exe", new_name)?;
            rename_executable_in_dir(search_dir, new_name, tool_name)
        }
        other => {
            warn!("rename_exe: expected a string or table, got {other}");
            Ok(())
        }
    }
}

/// Removes and returns the first file in `available` matching `pattern` — an
/// exact file name (preferred) or a glob such as `ols-*`. Consuming the match
/// keeps one file from satisfying two mappings and keeps a rename output from
/// being re-matched by a later pattern.
fn take_matching(available: &mut Vec<PathBuf>, pattern: &str) -> jdx_err::Result<Option<PathBuf>> {
    // An exact file name honors the user's explicit choice, even for files a glob
    // heuristic would skip.
    let exact = std::ffi::OsStr::new(pattern);
    if let Some(idx) = available.iter().position(|p| p.file_name() == Some(exact)) {
        return Ok(Some(available.remove(idx)));
    }

    // For a glob, skip obvious non-binary collateral (LICENSE, README, *.txt/.md,
    // …) the same way the string-form rename path does, so e.g. `ols-*` grabs the
    // real binary rather than `ols-license.txt`, which would sort first.
    let glob = glob::Pattern::new(pattern)
        .map_err(|e| jdx_err::err!("invalid rename_exe pattern '{pattern}': {e}"))?;
    if let Some(idx) = available.iter().position(|p| {
        p.file_name()
            .map(|n| {
                let name = n.to_string_lossy();
                !should_skip_file(&name, true) && glob.matches(&name)
            })
            .unwrap_or(false)
    }) {
        return Ok(Some(available.remove(idx)));
    }

    Ok(None)
}

/// Largest metadata file mise reads whole out of a downloaded archive (a
/// crate's `Cargo.toml`, an artifact bundle's `info.json`). Parsing one takes
/// many times its size in memory, and the extraction limit is sized for disk
/// space, so it does not bound that. Real files of this kind are at most tens
/// of KiB.
pub(crate) const ARCHIVE_METADATA_LIMIT: u64 = 1024 * 1024;

/// Reads a metadata file out of an unpacked download, refusing one that is not
/// a regular file (a shipped link to `/dev/zero` or a pipe) or is larger than
/// [`ARCHIVE_METADATA_LIMIT`].
pub(crate) fn read_archive_metadata(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut body = String::new();
    file::open_regular_file(path)
        .and_then(|file| {
            file.take(ARCHIVE_METADATA_LIMIT + 1)
                .read_to_string(&mut body)
        })
        .wrap_err_with(|| format!("failed to read {}", file::display_path(path)))?;
    if body.len() as u64 > ARCHIVE_METADATA_LIMIT {
        bail!(
            "not reading {}: it is larger than {} MiB, the most mise reads from a downloaded package's metadata",
            file::display_path(path),
            ARCHIVE_METADATA_LIMIT / 1024 / 1024
        );
    }
    Ok(body)
}

/// Rejects `bin`/`rename_exe` names that are not plain file names (`../tool`,
/// `/abs/tool`, `bin/tool`), which would otherwise be joined onto the install
/// or search directory and place the binary outside it.
pub(crate) fn ensure_plain_bin_name(option: &str, name: &str) -> jdx_err::Result<()> {
    if !file::is_plain_file_name(name) {
        bail!(
            "{option}: '{name}' must be a plain file name \
             (no path separators or parent directories)"
        );
    }
    Ok(())
}

/// Rejects a release asset name that is not a plain file name. The name comes
/// from the forge's release JSON (a GitLab link label is free text) and is
/// joined onto a download directory, so `../tool` or `/abs/tool` would
/// otherwise write the download outside it.
pub(crate) fn ensure_plain_asset_name(name: &str) -> jdx_err::Result<()> {
    if !file::is_plain_file_name(name) {
        bail!(
            "release asset name {name:?} must be a plain file name \
             (no path separators or parent directories)"
        );
    }
    Ok(())
}

/// Rejects a configured binary path that is absolute or contains parent
/// components, while preserving the established `bin = "bin/tool"` form.
pub(crate) fn ensure_safe_relative_bin_path(option: &str, path: &str) -> jdx_err::Result<()> {
    if !file::is_safe_relative_path(path) {
        bail!(
            "{option}: '{path}' must be a safe relative path \
             (no absolute paths or parent directories)"
        );
    }
    Ok(())
}

/// Rejects a configured `bin_path` that is absolute or contains parent
/// components. It is joined onto the install directory and the result goes on
/// PATH, so `/abs/dir` or `../dir` would otherwise put any directory there.
/// Unlike `bin` it names a directory, so `.` (the install directory itself) and
/// a leading `./` are allowed.
pub(crate) fn ensure_safe_relative_bin_dir(option: &str, path: &str) -> jdx_err::Result<()> {
    let normalized = path.replace('\\', "/");
    let rest = normalized.trim_start_matches("./");
    if !rest.is_empty() && rest != "." && !file::is_safe_relative_path(rest) {
        bail!(
            "{option}: '{path}' must be a directory inside the install directory \
             (no absolute paths or parent directories)"
        );
    }
    Ok(())
}

/// Renders the `bin_path` option, checking what it rendered to rather than the
/// template. See [`ensure_safe_relative_bin_dir`]. Laying out a Windows
/// install on another OS, a `\` separates directories as it does on Windows.
pub(crate) fn render_bin_path(template: &str, tv: &ToolVersion) -> jdx_err::Result<String> {
    let bin_path = template_string(template, tv);
    ensure_safe_relative_bin_dir("bin_path", &bin_path)?;
    Ok(windows_separators(bin_path))
}

/// `path` with each `\` written `/` when unpacking for Windows on another OS,
/// where a `\` would be part of a name.
fn windows_separators(path: String) -> String {
    if !cfg!(windows) && unpacks_for_windows() {
        path.replace('\\', "/")
    } else {
        path
    }
}

/// Renames `path` (named `file_name`) to `target` within `dir`, preserving any
/// required extension and ensuring the result is executable. A collision on the
/// target (two mappings pointing at the same name, or the archive already
/// containing that name) is unsatisfiable, so it fails the install loudly rather
/// than silently dropping a binary and reporting success.
fn finish_rename(dir: &Path, path: &Path, file_name: &str, target: &str) -> jdx_err::Result<()> {
    let target_path = keep_required_extensions(dir, file_name, target, dir.join(target));
    // Ensure the binary is executable whether or not we move it: ZIP archives drop
    // the exec bit, and the file may already carry the desired name.
    if !file::is_executable(path) {
        file::make_executable(path)?;
    }
    if path == target_path {
        return Ok(());
    }
    if exists(&target_path) {
        bail!(
            "rename_exe: cannot rename '{}' to '{}': target already exists. \
             Check for duplicate or overlapping rename_exe mappings.",
            path.display(),
            target_path.display()
        );
    }
    file::rename(path, &target_path)?;
    debug!("Renamed {} to {}", path.display(), target_path.display());
    Ok(())
}

/// Renames the executable `path` to `target_path` for the `bin` and string
/// `rename_exe` options. A symlink is only renamed within its own directory:
/// the archive's links were checked where the archive put them, and from
/// another directory (out of a `.app` bundle, or into the one a nested `bin`
/// names) the same relative target names another path, which can be outside the
/// install directory. Later install steps write and chmod through that path.
fn move_executable(path: &Path, target_path: &Path) -> jdx_err::Result<()> {
    if path.parent() != target_path.parent() && path.is_symlink() {
        bail!(
            "cannot move the symlink {} to {}: from there its target would name a different path. \
             Point `bin` or `rename_exe` at the file the link names instead.",
            path.display(),
            target_path.display()
        );
    }
    file::rename(path, target_path)
}

/// Helper function to rename executable inside a macOS .app bundle
fn rename_executable_in_app_bundle(
    macos_dir: &Path,
    target_path: &Path,
    tool_name: Option<&str>,
) -> jdx_err::Result<bool> {
    // Find the first executable in the Contents/MacOS directory
    for path in file::ls(macos_dir)? {
        if path.is_file() && is_executable(&path) {
            let file_name = path.file_name().unwrap().to_string_lossy();
            if should_skip_file(&file_name, false) {
                continue;
            }
            move_executable(&path, target_path)?;
            debug!(
                "Renamed .app bundle executable {} to {}",
                path.display(),
                target_path.display()
            );
            return Ok(true);
        }
    }

    // If no executable found, try matching by tool name
    if let Some(tool_name) = tool_name {
        for path in file::ls(macos_dir)? {
            if path.is_file() {
                let file_name = path.file_name().unwrap().to_string_lossy();
                if should_skip_file(&file_name, true) {
                    continue;
                }
                if file_name.to_lowercase().contains(&tool_name.to_lowercase()) {
                    file::make_executable(&path)?;
                    move_executable(&path, target_path)?;
                    debug!(
                        "Found and renamed .app bundle file {} to {} (added exec permissions)",
                        path.display(),
                        target_path.display()
                    );
                    return Ok(true);
                }
            }
        }
    }

    Ok(false)
}

/// Extensions Windows needs in order to launch a file directly.
const WINDOWS_REQUIRED_EXTENSIONS: &[&str] = &[".exe", ".cmd", ".bat"];

fn keep_required_extensions(
    dir: &Path,
    file_name: &str,
    new_name: &str,
    target_path: PathBuf,
) -> PathBuf {
    if unpacks_for_windows() {
        return keep_extensions(
            dir,
            file_name,
            new_name,
            target_path,
            WINDOWS_REQUIRED_EXTENSIONS,
        );
    }
    target_path
}

fn keep_extensions(
    dir: &Path,
    file_name: &str,
    new_name: &str,
    target_path: PathBuf,
    exts: &[&str],
) -> PathBuf {
    match name_with_kept_extension(file_name, new_name, exts) {
        Some(name) => dir.join(name),
        None => target_path,
    }
}

/// Appends the first of `exts` that `file_name` ends with, unless `new_name`
/// already ends with it. Returns `None` when nothing needs appending.
fn name_with_kept_extension(file_name: &str, new_name: &str, exts: &[&str]) -> Option<String> {
    exts.iter()
        .find(|ext| {
            file_name.to_lowercase().ends_with(*ext) && !new_name.to_lowercase().ends_with(*ext)
        })
        .map(|ext| format!("{new_name}{ext}"))
}

/// The filename to install a single downloaded binary under when `bin` names it.
/// On Windows, keeps the executable extension of the download so that
/// `bin = "tool"` for `tool-windows.exe` installs `tool.exe`, which Windows can run.
pub(crate) fn bin_name_for_download(source_name: &str, bin_name: &str) -> String {
    if unpacks_for_windows()
        && let Some(name) =
            name_with_kept_extension(source_name, bin_name, WINDOWS_REQUIRED_EXTENSIONS)
    {
        return name;
    }
    bin_name.to_string()
}

pub(crate) fn rename_binary_name(original_name: &str, new_name: &str) -> String {
    for ext in [".exe", ".cmd", ".bat", ".sh", ".ps1", ".AppImage"] {
        if original_name.to_lowercase().ends_with(&ext.to_lowercase())
            && !new_name.to_lowercase().ends_with(&ext.to_lowercase())
        {
            return format!("{new_name}{ext}");
        }
    }
    new_name.to_string()
}

/// Cleans a binary name by removing OS/arch suffixes and version numbers.
/// This is useful when downloading single binaries that have platform-specific names.
/// Executable extensions (.exe, .bat, .sh, etc.) are preserved.
///
/// # Parameters
/// - `name`: The binary name to clean
/// - `tool_name`: Optional hint for the expected tool name. When provided:
///   - Version removal is more aggressive, only keeping the result if it matches the tool name
///   - Helps ensure the cleaned name matches the expected tool
///     – When `None`, version removal is more conservative to avoid over-cleaning
///
/// # Examples
/// - "docker-compose-linux-x86_64" -> "docker-compose"
/// - "tool-darwin-arm64.exe" -> "tool.exe" (preserves extension)
/// - "mytool-v1.2.3-windows-amd64" -> "mytool"
/// - "app-2.0.0-linux-x64" -> "app" (with tool_name="app")
/// - "script-darwin-arm64.sh" -> "script.sh" (preserves .sh extension)
pub(crate) fn clean_binary_name(name: &str, tool_name: Option<&str>) -> String {
    // Extract extension if present (to preserve it)
    let (name_without_ext, extension) = if let Some(pos) = name.rfind('.') {
        let potential_ext = &name[pos + 1..];
        // Common executable extensions to preserve
        let executable_extensions = [
            "exe", "bat", "cmd", "sh", "ps1", "app", "AppImage", "run", "bin",
        ];
        if executable_extensions.contains(&potential_ext) {
            (&name[..pos], Some(&name[pos..]))
        } else {
            // Not an executable extension, treat it as part of the name
            (name, None)
        }
    } else {
        (name, None)
    };

    // Helper to add extension back to a cleaned name
    let with_ext = |s: String| -> String {
        match extension {
            Some(ext) => format!("{}{}", s, ext),
            None => s,
        }
    };

    // Try to find and remove platform suffixes
    let mut cleaned = name_without_ext.to_string();

    if let Some(stripped) = strip_platform_token_suffix(&cleaned) {
        cleaned = stripped;
        let result = clean_version_suffix(&cleaned, tool_name);
        return with_ext(result);
    }

    // First try combined OS-arch patterns
    for os in BINARY_OS_TOKENS {
        if !cleaned.contains(os) {
            continue;
        }
        for arch in BINARY_ARCH_TOKENS {
            if !cleaned.contains(arch) {
                continue;
            }
            // Try different separator combinations
            let patterns = [
                format!("-{os}-{arch}"),
                format!("-{os}_{arch}"),
                format!("_{os}-{arch}"),
                format!("_{os}_{arch}"),
                format!("-{arch}-{os}"), // Sometimes arch comes before OS
                format!("_{arch}_{os}"),
            ];

            for pattern in &patterns {
                if let Some(pos) = cleaned.rfind(pattern) {
                    cleaned = cleaned[..pos].to_string();
                    // Continue processing to also remove version numbers
                    let result = clean_version_suffix(&cleaned, tool_name);
                    return with_ext(result);
                }
            }
        }
    }

    // Try just OS suffix (sometimes arch is omitted)
    for os in BINARY_OS_TOKENS {
        let patterns = [format!("-{os}"), format!("_{os}")];
        for pattern in &patterns {
            if let Some(pos) = cleaned.rfind(pattern.as_str()) {
                // Only remove if it's at the end or followed by more platform info
                let after = &cleaned[pos + pattern.len()..];
                if after.is_empty() || after.starts_with('-') || after.starts_with('_') {
                    // Check if what comes before looks like a valid name
                    let before = &cleaned[..pos];
                    if !before.is_empty() {
                        cleaned = before.to_string();
                        let result = clean_version_suffix(&cleaned, tool_name);
                        // Add the extension back if we had one
                        return with_ext(result);
                    }
                }
            }
        }
    }

    // Try just arch suffix (sometimes OS is omitted)
    for arch in BINARY_ARCH_TOKENS {
        let patterns = [format!("-{arch}"), format!("_{arch}")];
        for pattern in &patterns {
            if let Some(pos) = cleaned.rfind(pattern.as_str()) {
                // Only remove if it's at the end or followed by more platform info
                let after = &cleaned[pos + pattern.len()..];
                if after.is_empty() || after.starts_with('-') || after.starts_with('_') {
                    // Check if what comes before looks like a valid name
                    let before = &cleaned[..pos];
                    if !before.is_empty() {
                        cleaned = before.to_string();
                        let result = clean_version_suffix(&cleaned, tool_name);
                        // Add the extension back if we had one
                        return with_ext(result);
                    }
                }
            }
        }
    }

    // Try to remove version suffixes as a final step
    let cleaned = clean_version_suffix(&cleaned, tool_name);

    // Add the extension back if we had one
    with_ext(cleaned)
}

fn strip_platform_token_suffix(name: &str) -> Option<String> {
    let mut separators = name
        .char_indices()
        .filter_map(|(idx, c)| matches!(c, '-' | '_').then_some(idx))
        .collect::<Vec<_>>();
    separators.sort_unstable_by(|a, b| b.cmp(a));

    for idx in separators {
        if separator_inside_platform_token(name, idx) {
            continue;
        }
        let suffix = &name[idx + 1..];
        let tokens = suffix
            .split(['-', '_'])
            .filter(|token| !token.is_empty())
            .collect::<Vec<_>>();
        if tokens.len() < 2 {
            continue;
        }
        if !tokens
            .iter()
            .all(|token| is_platform_or_version_token(token))
        {
            continue;
        }
        if !tokens.iter().any(|token| is_os_token(token)) {
            continue;
        }
        if !tokens.iter().any(|token| is_arch_token(token)) {
            continue;
        }

        let prefix = &name[..idx];
        if !prefix.is_empty() {
            return Some(prefix.to_string());
        }
    }

    None
}

fn separator_inside_platform_token(name: &str, idx: usize) -> bool {
    if !name[idx..].starts_with('_') {
        return false;
    }

    let token_start = name[..idx]
        .rfind(['-', '_'])
        .map(|pos| pos + 1)
        .unwrap_or(0);
    let token_end = name[idx + 1..]
        .find(['-', '_'])
        .map(|pos| idx + 1 + pos)
        .unwrap_or(name.len());
    let token = &name[token_start..token_end];

    is_platform_or_version_token(token)
}

/// Remove version suffixes from binary names.
///
/// When `tool_name` is provided, aggressively removes version patterns but only
/// if the result matches or relates to the tool name. This prevents accidentally
/// removing too much from the name.
///
/// When `tool_name` is None, only removes clear version patterns at the end
/// while ensuring we don't leave an empty or invalid result.
fn clean_version_suffix(name: &str, tool_name: Option<&str>) -> String {
    // Common version patterns to remove
    if let Some(tool) = tool_name {
        // If we have a tool name, only remove version if what remains matches the tool
        if let Some(m) = VERSION_PATTERN.find(name) {
            let without_version = &name[..m.start()];
            if without_version == tool
                || tool.contains(without_version)
                || without_version.contains(tool)
            {
                return without_version.to_string();
            }
        }
    } else {
        // No tool name hint, be more conservative
        // Only remove if it looks like a clear version pattern at the end
        if let Some(m) = VERSION_PATTERN.find(name) {
            let without_version = &name[..m.start()];
            // Make sure we're not left with nothing or just a dash/underscore
            if !without_version.is_empty()
                && !without_version.ends_with('-')
                && !without_version.ends_with('_')
            {
                return without_version.to_string();
            }
        }
    }

    name.to_string()
}

/// Request options every backend reads only to decide which versions are listed.
/// `prerelease = true` asks for prereleases in `ls-remote` and `latest`; the version that
/// gets installed is the same either way.
pub(crate) const LISTING_ONLY_OPT_KEYS: &[&str] = &["prerelease"];

/// What `Backend::install_identity_options` yields unless a backend overrides it: the
/// lockfile options, then every other option the request sets that is neither
/// ephemeral, listing-only ([`LISTING_ONLY_OPT_KEYS`]) nor listed by
/// `Backend::identity_ignored_options`.
///
/// A backend whose installs also depend on settings (an installer picked by a setting, a
/// build flag) calls this and inserts those inputs under stable keys. Only a value that
/// differs from the default belongs there, so that a setting added later does not move
/// an installation that never used it.
pub(crate) fn request_identity_options<B: crate::backend::Backend + ?Sized>(
    backend: &B,
    tv: &ToolVersion,
) -> std::collections::BTreeMap<String, String> {
    let mut options = backend
        .resolve_lockfile_options(&tv.request, &PlatformTarget::from_current())
        .unwrap_or_default();
    let ignored = backend.identity_ignored_options();
    let request_options = tv.request.options();
    for (key, value) in request_options.opts_as_strings() {
        if crate::toolset::EPHEMERAL_OPT_KEYS.contains(&key.as_str())
            || LISTING_ONLY_OPT_KEYS.contains(&key.as_str())
            || ignored.contains(&key.as_str())
            || is_platform_scoped_option(&key)
        {
            continue;
        }
        options.entry(key).or_insert(value);
    }
    // Per-platform values (`platforms.<os>-<arch>.url`, `platform_<os>_<arch>_url`)
    // describe other machines too. Only this platform's take part, so editing
    // another OS's entry (or reordering keys) does not move an installation here.
    for (key, value) in current_platform_options(&request_options) {
        options.entry(key).or_insert(value);
    }
    options
}

/// Whether `key` is a platform-scoped option: the `platforms` / `platform` tables or a
/// flat `platforms_<os>_<arch>_<name>` / `platform_<os>_<arch>_<name>` key.
fn is_platform_scoped_option(key: &str) -> bool {
    PLATFORM_PREFIXES.iter().any(|prefix| {
        key == *prefix
            || key
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('_'))
    })
}

/// Platform-scoped options that only choose what mise does with an install,
/// so setting them for one platform must not move it. Other ephemeral keys
/// already take part here, and leaving them out now would move the installs
/// that set them.
const PLATFORM_NON_IDENTITY_KEYS: &[&str] = &["skills"];

/// The spellings of the platform-scoped options, in the order the option lookups
/// ([`lookup_platform_value_for_aliases`]) prefer them.
const PLATFORM_PREFIXES: [&str; 2] = ["platforms", "platform"];

/// The platform-scoped options that apply to the current platform, under one stable
/// spelling (`platforms.current.<name>`) whichever of the accepted spellings (nested
/// tables or flat keys, `x64` or `amd64`) set them. The preferred platform alias wins
/// when several spellings set one value.
fn current_platform_options(opts: &ToolVersionOptions) -> Vec<(String, String)> {
    let aliases = platform_aliases();
    let text = |value: &toml::Value| match value {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let mut out: Vec<(String, String)> = vec![];
    let mut push = |name: &str, value: String| {
        if PLATFORM_NON_IDENTITY_KEYS.contains(&name) {
            return;
        }
        let key = format!("platforms.current.{name}");
        if !out.iter().any(|(k, _)| *k == key) {
            out.push((key, value));
        }
    };
    // The order the option lookups use: per platform alias, per spelling, the
    // nested table before the flat keys.
    for (os, arch) in &aliases {
        let platform = format!("{os}-{arch}");
        for prefix in PLATFORM_PREFIXES {
            if let Some(toml::Value::Table(table)) = opts.opts.get(prefix)
                && let Some(entry) = table.get(&platform)
            {
                match entry {
                    toml::Value::Table(inner) => {
                        for (name, value) in inner {
                            push(name, text(value));
                        }
                    }
                    other => push("", text(other)),
                }
            }
            let flat = format!("{prefix}_{os}_{arch}_");
            for (key, value) in &opts.opts {
                if let Some(name) = key.strip_prefix(&flat) {
                    push(name, text(value));
                }
            }
        }
    }
    out.sort();
    out
}

/// A path inside an identity-layout installation of `tool` of the installs root
/// `installs` (`installs/<name>-<hash>/…`, or the same under its install store),
/// spelled through the tool's version link (`installs/<tool>/<version>/…`).
///
/// What other tools record about an interpreter (a venv's `python`, a gem's shebang) has to
/// name it the way the runtime aliases do, so that a patch upgrade can retarget it. The
/// hashed directory is one specific build and will not be there to follow.
///
/// `None` when `path` is not inside such an installation, or the version link does not
/// name that installation, and the caller keeps `path`. A legacy path is never rewritten.
#[cfg(unix)]
pub(crate) fn tool_link_path(installs: &Path, path: &Path, tool: &str) -> Option<PathBuf> {
    // The installation is in the install store, which may be a directory of its own.
    let store = crate::install_layout::resolver::store_of(installs);
    let (base, rest) = match path.strip_prefix(&store) {
        Ok(rest) => (store.as_path(), rest),
        Err(_) => (installs, path.strip_prefix(installs).ok()?),
    };
    let mut components = rest.components();
    let install = base.join(components.next()?.as_os_str());
    let receipt = crate::install_layout::catalog::read_receipt(&install)?;
    let identity = &receipt.record.identity;
    if crate::backend::unalias_backend(&identity.backend) != tool {
        return None;
    }
    let link = installs
        .join(crate::backend::tool_directory_name(tool))
        .join(&identity.version);
    if link.canonicalize().ok()? != install.canonicalize().ok()? {
        return None;
    }
    Some(link.join(components.as_path()))
}

/// A tool version of `backend` at `version` whose request carries `options`, each a string
/// value.
#[cfg(test)]
pub(crate) fn test_tool_version(
    backend: &dyn crate::backend::Backend,
    version: &str,
    options: &[(&str, &str)],
) -> ToolVersion {
    let mut request_options = ToolVersionOptions::default();
    for (key, value) in options {
        request_options.opts.insert(
            (*key).to_string(),
            toml::Value::String((*value).to_string()),
        );
    }
    let request = crate::toolset::ToolRequest::new_with_options(
        backend.ba().clone(),
        version,
        request_options,
        crate::toolset::ToolSource::Argument,
    )
    .unwrap();
    ToolVersion::new(request, version.to_string())
}

/// The identity options of `backend` for a request of `version` carrying `options`,
/// each a string value.
#[cfg(test)]
pub(crate) fn test_identity_options(
    backend: &dyn crate::backend::Backend,
    version: &str,
    options: &[(&str, &str)],
) -> std::collections::BTreeMap<String, String> {
    backend.install_identity_options(&test_tool_version(backend, version, options))
}

/// An identity-layout installation of `backend` at `version` in the directory `dir` of
/// `installs`, receipt included. `test_link_install` adds the version link beside it.
#[cfg(all(test, unix))]
pub(crate) fn test_identity_install(
    installs: &Path,
    backend: &str,
    version: &str,
    dir: &str,
) -> PathBuf {
    use crate::install_layout::catalog::write_receipt;
    use crate::install_layout::identity::InstallIdentity;
    use crate::install_layout::record::{IdentityRecord, Receipt};

    let install = installs.join(dir);
    file::create_dir_all(install.join("bin")).unwrap();
    let identity = InstallIdentity {
        backend: backend.to_string(),
        version: version.to_string(),
        platform: "linux-x64".to_string(),
        ..Default::default()
    };
    write_receipt(
        &install,
        &Receipt {
            record: IdentityRecord::new(identity, dir.to_string()),
            requested_as: None,
            mise_version: None,
        },
    )
    .unwrap();
    install
}

/// The version link `installs/<tool>/<version> -> ../<dir>` of a `test_identity_install`.
#[cfg(all(test, unix))]
pub(crate) fn test_link_install(installs: &Path, tool: &str, version: &str, dir: &str) {
    let tool_dir = installs.join(tool);
    file::create_dir_all(&tool_dir).unwrap();
    file::make_symlink(&Path::new("..").join(dir), &tool_dir.join(version)).unwrap();
}

/// Whether the filesystem holding `dir` tells names apart by case, for tests
/// of what [`exists`] notices.
#[cfg(test)]
pub(crate) fn case_sensitive(dir: &Path) -> bool {
    let probe = dir.join("case-probe");
    std::fs::write(&probe, "").unwrap();
    let sensitive = !dir.join("CASE-PROBE").exists();
    std::fs::remove_file(probe).unwrap();
    sensitive
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toolset::ToolVersionOptions;
    use indexmap::IndexMap;

    /// A missing path is a case variant only when every component is there
    /// regardless of case, as Windows would find it.
    #[test]
    fn a_case_variant_must_be_there_all_the_way_down() {
        let dir = tempfile::tempdir().unwrap();
        if !case_sensitive(dir.path()) {
            // Windows and a default macOS volume find `bin` as `Bin`
            // themselves: nothing is missing, so there is no variant.
            return;
        }
        std::fs::create_dir_all(dir.path().join("Bin")).unwrap();
        std::fs::write(dir.path().join("Bin/Ä.exe"), "x").unwrap();
        assert!(has_case_variant(&dir.path().join("bin/ä.exe")));
        assert!(has_case_variant(&dir.path().join("BIN")));
        // `Bin` is there, but not the file: Windows misses it too.
        assert!(!has_case_variant(&dir.path().join("bin/tool.exe")));
        assert!(!has_case_variant(&dir.path().join("lib")));
    }

    /// `mise lock` picks a Windows install's programs by the default
    /// extensions, whatever this machine's setting says.
    #[test]
    fn a_windows_layout_counts_the_default_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, "x").unwrap();
            path
        };
        let (exe, ps1, sh, bare) = (file("t.EXE"), file("t.ps1"), file("t.sh"), file("t"));
        let windows = PlatformTarget::new(crate::platform::Platform::parse("windows-x64").unwrap());
        for_target(&windows, || {
            assert!(is_executable(&exe));
            assert!(is_executable(&ps1));
            assert!(!is_executable(&sh));
            assert!(!is_executable(&bare));
            assert!(unpack_read_contents(), "the bare file's shebang was read");
        });
        assert!(windows_extensions_are_default());
    }

    #[test]
    fn a_windows_bin_path_separates_with_backslashes_too() {
        let windows = PlatformTarget::new(crate::platform::Platform::parse("windows-x64").unwrap());
        let linux = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        let on_windows = for_target(&windows, || windows_separators(r"Bin\tools".into()));
        let elsewhere = for_target(&linux, || windows_separators(r"Bin\tools".into()));
        assert_eq!(
            on_windows,
            if cfg!(windows) {
                r"Bin\tools"
            } else {
                "Bin/tools"
            }
        );
        assert_eq!(elsewhere, r"Bin\tools");
    }

    /// A legacy `{version}` in a URL whose text the config-load render escaped still gets the
    /// version, and the escaped text renders back to the data it was.
    #[test]
    fn test_legacy_version_placeholder_renders_escaped_data_back() {
        let render =
            |template: &str| render_template(template, "1.0.0", crate::tera::get_tera(None));
        let data = crate::tera::escape_template_syntax("a{{b{%c{#d");
        assert_eq!(
            render(&format!("file:///srv/{data}/t-{{version}}")),
            "file:///srv/a{{b{%c{#d/t-1.0.0"
        );
        // a `{` of the data just before the placeholder stays a `{`
        let data = crate::tera::escape_template_syntax("a{{b{");
        assert_eq!(
            render(&format!("{data}{{version}}/{{{{ version }}}}")),
            "a{{b{1.0.0/1.0.0"
        );
        assert_eq!(render("x{{version}}"), "x1.0.0");
        assert_eq!(render("t-{version}.tgz"), "t-1.0.0.tgz");
        assert_eq!(render("{{ nope( }}-{version}"), "{{ nope( }}-1.0.0");
    }

    /// Only the text between tags gets the legacy placeholders rewritten: a `{version}` in a
    /// tag's string argument, a comment or a raw block is text Tera outputs as it is.
    #[test]
    fn test_legacy_placeholders_in_tags_are_left_alone() {
        let names = ["version"];
        assert_eq!(
            legacy_placeholders_as_tera(
                r#"https://e.com/{version}/{{ os(macos="t-{version}") }}"#,
                &names,
                false
            ),
            r#"https://e.com/{{ version }}/{{ os(macos="t-{version}") }}"#
        );
        assert_eq!(
            legacy_placeholders_as_tera(
                "{% if true %}{version}{% endif %}{# {version} #}{% raw %}{version}{% endraw %}{version}",
                &names,
                false
            ),
            "{% if true %}{{ version }}{% endif %}{# {version} #}{% raw %}{version}{% endraw %}{{ version }}"
        );
        // a closer inside the string does not end the tag
        assert_eq!(
            legacy_placeholders_as_tera(r#"{{ "}}{version}" }}-{version}"#, &names, false),
            r#"{{ "}}{version}" }}-{{ version }}"#
        );
        // a `{` before a placeholder is text, not a tag
        assert_eq!(
            legacy_placeholders_as_tera("a{{version}/{% if true %}b{% endif %}", &names, false),
            r#"a{{ "{" }}{{ version }}/{% if true %}b{% endif %}"#
        );
        let render =
            |template: &str| render_template(template, "1.0.0", crate::tera::get_tera(None));
        assert_eq!(
            render(r#"https://e.com/{version}/{{ "t-{version}" }}"#),
            "https://e.com/1.0.0/t-{version}"
        );
    }

    /// A raw block is text up to its `{% endraw %}`, whatever it holds and whichever `-`
    /// markers its tags have, so an unclosed `{{` in it does not hide the placeholders after it.
    #[test]
    fn test_legacy_placeholders_after_a_raw_block_are_rewritten() {
        let names = ["version"];
        for (open, close) in [
            ("{% raw %}", "{% endraw %}"),
            ("{%raw%}", "{%endraw%}"),
            ("{%- raw -%}", "{%- endraw -%}"),
            ("{%- raw %}", "{% endraw -%}"),
            ("{% raw -%}", "{%- endraw %}"),
        ] {
            assert_eq!(
                legacy_placeholders_as_tera(
                    &format!("{open}{{{{label {{version}} {{# x{close}-{{version}}"),
                    &names,
                    false
                ),
                format!("{open}{{{{label {{version}} {{# x{close}-{{{{ version }}}}"),
                "{open}"
            );
        }
        // an unclosed raw block runs to the end
        assert_eq!(
            legacy_placeholders_as_tera("{version}{% raw %}{{label {version}", &names, false),
            "{{ version }}{% raw %}{{label {version}"
        );
        let render =
            |template: &str| render_template(template, "1.0.0", crate::tera::get_tera(None));
        assert_eq!(
            render("{% raw %}{{label{% endraw %}-{version}"),
            "{{label-1.0.0"
        );
    }

    /// Tera 2 lets a `\` escape a quote in a string and Tera 1 does not, so a tag ends where
    /// the engine that renders the template ends it.
    #[test]
    fn test_legacy_placeholder_scan_reads_strings_as_the_engine_does() {
        let names = ["version"];
        let template = r#"{{ "a\" }}{version}" }}-{version}"#;
        assert_eq!(
            legacy_placeholders_as_tera(template, &names, false),
            r#"{{ "a\" }}{version}" }}-{{ version }}"#
        );
        assert_eq!(
            legacy_placeholders_as_tera(template, &names, true),
            r#"{{ "a\" }}{{ version }}" }}-{{ version }}"#
        );
    }

    #[test]
    fn test_platform_options_only_count_for_the_current_platform() {
        let backend = crate::backend::gem::GemBackend::from_arg("gem:rubocop".into());
        let (os, arch) = platform_aliases().remove(0);
        let current_flat = format!("platform_{os}_{arch}_url");
        let tv = test_tool_version(
            &backend,
            "1.0.0",
            &[
                (current_flat.as_str(), "https://example.com/here.tgz"),
                (
                    "platform_plan9_mips_url",
                    "https://example.com/elsewhere.tgz",
                ),
            ],
        );
        let options = request_identity_options(&backend, &tv);
        assert_eq!(
            options.get("platforms.current.url").map(String::as_str),
            Some("https://example.com/here.tgz")
        );
        assert!(
            options.keys().all(|k| !k.starts_with("platform_")),
            "{options:?}"
        );
        // Another platform's entry never changes this platform's identity.
        let other = test_tool_version(
            &backend,
            "1.0.0",
            &[
                (current_flat.as_str(), "https://example.com/here.tgz"),
                ("platform_plan9_mips_url", "https://example.com/changed.tgz"),
            ],
        );
        assert_eq!(options, request_identity_options(&backend, &other));
        // The plural flat spelling, which the option lookups accept too, is the same
        // option: it names the same identity, and another platform's is left out.
        let plural = test_tool_version(
            &backend,
            "1.0.0",
            &[
                (
                    format!("platforms_{os}_{arch}_url").as_str(),
                    "https://example.com/here.tgz",
                ),
                (
                    "platforms_plan9_mips_url",
                    "https://example.com/elsewhere.tgz",
                ),
            ],
        );
        assert_eq!(options, request_identity_options(&backend, &plural));
        // Where spellings disagree, the identity records the value the download
        // uses: `platforms_…` before `platform.…`, as the option lookups order them.
        let mut both = test_tool_version(
            &backend,
            "1.0.0",
            &[(
                format!("platforms_{os}_{arch}_url").as_str(),
                "https://example.com/plural.tgz",
            )],
        );
        let mut nested = toml::Table::new();
        nested.insert(
            format!("{os}-{arch}"),
            toml::Value::Table(toml::Table::from_iter([(
                "url".to_string(),
                toml::Value::String("https://example.com/singular.tgz".into()),
            )])),
        );
        let mut request_options = both.request.options();
        request_options
            .opts
            .insert("platform".into(), toml::Value::Table(nested));
        both.request = crate::toolset::ToolRequest::new_with_options(
            both.request.ba().clone(),
            "1.0.0",
            request_options,
            crate::toolset::ToolSource::Argument,
        )
        .unwrap();
        assert_eq!(
            request_identity_options(&backend, &both)
                .get("platforms.current.url")
                .map(String::as_str),
            Some("https://example.com/plural.tgz")
        );
    }

    #[test]
    fn test_request_identity_options_skip_ephemeral_and_listing_only_options() {
        let backend = crate::backend::gem::GemBackend::from_arg("gem:rubocop".into());
        let tv = test_tool_version(
            &backend,
            "1.0.0",
            &[
                ("source", "https://gems.example.com"),
                ("custom", "x"),
                ("prerelease", "true"),
                ("postinstall", "echo hi"),
                ("minimum_release_age", "7d"),
            ],
        );
        let options = request_identity_options(&backend, &tv);
        assert_eq!(
            options,
            std::collections::BTreeMap::from([
                ("source".to_string(), "https://gems.example.com".to_string()),
                ("custom".to_string(), "x".to_string()),
            ])
        );
    }

    #[test]
    fn test_request_identity_options_skip_a_platform_skills_option() {
        let backend = crate::backend::gem::GemBackend::from_arg("gem:rubocop".into());
        let platform = crate::backend::platform_target::PlatformTarget::from_current();
        let key = format!(
            "platforms_{}_{}_skills",
            platform.os_name(),
            platform.arch_name()
        );
        let with = test_tool_version(&backend, "1.0.0", &[(key.as_str(), "false")]);
        let without = test_tool_version(&backend, "1.0.0", &[]);
        assert!(!with.request.options().skills_enabled());
        assert_eq!(
            request_identity_options(&backend, &with),
            request_identity_options(&backend, &without)
        );
    }

    #[test]
    fn test_ensure_plain_asset_name() {
        for ok in ["tool-linux-x64", "tool-1.0.0.tar.gz", "my tool.zip"] {
            assert!(ensure_plain_asset_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            "../../.config/mise/conf.d/tool-linux-x64.toml",
            "/abs/tool-linux-x64",
            "sub/tool-linux-x64",
            "..\\tool-linux-x64",
        ] {
            let err = ensure_plain_asset_name(bad).unwrap_err();
            assert!(err.to_string().contains("plain file name"), "{bad}: {err}");
        }
    }

    #[test]
    fn test_get_filename_from_url() {
        for (url, expected) in [
            ("https://example.com/download/?file=muse", "download"),
            ("https://example.com/?file=muse", "download"),
            ("https://example.com", "download"),
            ("https://example.com/muse.tar.gz?token=value", "muse.tar.gz"),
            ("https://example.com/my%20tool.zip", "my tool.zip"),
            ("tool.tar.gz", "tool.tar.gz"),
            // Decoding that would leave the download directory keeps the
            // encoded segment, which is a single inert path component.
            (
                "https://example.com/tool%2F..%2Fpwned.tar.gz",
                "tool%2F..%2Fpwned.tar.gz",
            ),
            // A URL parser drops an encoded dot segment itself; a bare name does not.
            ("%2E%2E", "%2E%2E"),
            ("https://example.com/pkg%00x.tar.gz", "pkg%00x.tar.gz"),
            (
                "https://example.com/We%2DAre%2DThe%2DChampions.zip",
                "We-Are-The-Champions.zip",
            ),
        ] {
            assert_eq!(get_filename_from_url(url), expected, "{url}");
        }
        // A raw name that would itself leave the directory is not used.
        assert_eq!(get_filename_from_url(".."), "download");
        // `:` is path syntax only on Windows, where a literal one would name a
        // drive and discard the download directory when joined.
        for (url, windows, elsewhere) in [
            (
                "https://example.com/C%3Atool.zip",
                "C%3Atool.zip",
                "C:tool.zip",
            ),
            ("https://example.com/C:payload", "download", "C:payload"),
        ] {
            let expected = if cfg!(windows) { windows } else { elsewhere };
            assert_eq!(get_filename_from_url(url), expected, "{url}");
        }
    }

    const SHA256_LOWER: &str = "7fdd1f42e6b0855421ecf27bb406e2492ade1087c85e30ebf0deab6280ea743c";
    const SHA256_UPPER: &str = "7FDD1F42E6B0855421ECF27BB406E2492ADE1087C85E30EBF0DEAB6280EA743C";
    const SHA512_LOWER: &str = "78b83c1f3aa14cfa6c5a551a92d90c147b3c029304429d96bc86560e0f08fc9cf69c343c2dc52fec0d7c7bceee894bb5647d4f3e3359816b231dafaee8799363";

    #[test]
    fn test_parse_checksum_file_content_standard_format() {
        let content = format!("{SHA256_LOWER}  deno-x86_64-unknown-linux-gnu.zip\n");

        assert_eq!(
            parse_checksum_file_content(&content, "sha256"),
            Some(format!("sha256:{SHA256_LOWER}"))
        );
    }

    #[test]
    fn test_parse_checksum_file_content_powershell_get_file_hash_format() {
        let content = format!(
            "\
Algorithm : SHA256
Hash      : {SHA256_UPPER}
Path      : C:\\a\\deno\\deno\\target\\release\\deno-x86_64-pc-windows-msvc.zip
"
        );

        assert_eq!(
            parse_checksum_file_content(&content, "sha256"),
            Some(format!("sha256:{SHA256_LOWER}"))
        );
    }

    #[test]
    fn test_parse_checksum_file_content_rejects_non_hash_tokens() {
        let content = "Algorithm : SHA256\nPath      : deno.zip\n";

        assert_eq!(parse_checksum_file_content(content, "sha256"), None);
    }

    #[test]
    fn test_parse_checksum_file_content_rejects_unknown_algorithms() {
        assert_eq!(parse_checksum_file_content(SHA256_LOWER, "sha3-256"), None);
    }

    #[test]
    fn test_normalize_checksum_rejects_bare_hash() {
        // A bare hash with no `algo:` prefix is rejected; the expression must
        // qualify it (e.g. `"sha256:" + hash`).
        assert_eq!(normalize_checksum(SHA256_LOWER), None);
    }

    #[test]
    fn test_normalize_checksum_prefixed_hash_keeps_algo() {
        assert_eq!(
            normalize_checksum(&format!("sha256:{SHA256_UPPER}")),
            Some(format!("sha256:{SHA256_LOWER}"))
        );
    }

    #[test]
    fn test_normalize_checksum_rejects_non_hex() {
        assert_eq!(normalize_checksum("sha256:not-a-hash"), None);
    }

    #[test]
    fn test_normalize_checksum_accepts_uppercase_algo() {
        // Uppercase algorithm name in the prefix is normalized, not rejected.
        assert_eq!(
            normalize_checksum(&format!("SHA256:{SHA256_LOWER}")),
            Some(format!("sha256:{SHA256_LOWER}"))
        );
    }

    #[test]
    fn test_eval_checksum_expr_selects_entry_by_target() {
        // A julia-style manifest: pick the file matching os/arch and read sha256.
        let body = format!(
            r#"{{"files":[
                {{"os":"linux","arch":"x64","sha256":"{SHA256_LOWER}"}},
                {{"os":"macos","arch":"arm64","sha256":"{SHA256_UPPER}"}}
            ]}}"#
        );
        let expr = r#""sha256:" + filter(fromJSON(body).files, {#.os == os and #.arch == arch})[0].sha256"#;
        let vars = [("os", "macos"), ("arch", "arm64")];
        assert_eq!(
            eval_checksum_expr(expr, &body, &vars),
            Some(format!("sha256:{SHA256_LOWER}"))
        );
    }

    #[test]
    fn test_eval_checksum_expr_julia_shaped_version_keyed_manifest() {
        // julia versions.json shape: top-level keyed by version, files[] with url+sha256.
        let body = format!(
            r#"{{"1.10.0":{{"files":[
                {{"url":"https://x/julia-1.10.0-linux-x86_64.tar.gz","sha256":"{SHA256_LOWER}"}},
                {{"url":"https://x/julia-1.10.0-macaarch64.tar.gz","sha256":"{SHA256_UPPER}"}}
            ]}}}}"#
        );
        // expr-lang treats a bare identifier in `[]` as a literal key, so a
        // runtime version must be forced to evaluate via `version + ""`.
        let expr =
            r#""sha256:" + filter(fromJSON(body)[version + ""].files, { #.url == url })[0].sha256"#;
        let vars = [
            ("version", "1.10.0"),
            ("url", "https://x/julia-1.10.0-linux-x86_64.tar.gz"),
        ];
        assert_eq!(
            eval_checksum_expr(expr, &body, &vars),
            Some(format!("sha256:{SHA256_LOWER}"))
        );
    }

    #[test]
    fn test_eval_checksum_expr_bounds_json_nested_in_the_body() {
        // The checksum comes first, so only the bound on fromJSON stops it.
        let manifest = |zeros: usize| format!(r#"["{SHA256_LOWER}",{}0]"#, "0,".repeat(zeros));
        let body = |nested: String| serde_json::json!({ "payload": nested }).to_string();
        let expr = r#""sha256:" + fromJSON(fromJSON(body).payload)[0]"#;
        let vars: [(&str, &str); 0] = [];
        assert_eq!(
            eval_checksum_expr(expr, &body(manifest(10)), &vars),
            Some(format!("sha256:{SHA256_LOWER}"))
        );
        let oversized = body(manifest(mise_util::http::MAX_JSON_VALUES));
        assert_eq!(eval_checksum_expr(expr, &oversized, &vars), None);
    }

    #[test]
    fn test_eval_checksum_expr_returns_none_on_no_match() {
        let body = r#"{"files":[]}"#;
        let expr = r#"len(fromJSON(body).files) > 0 ? fromJSON(body).files[0].sha256 : """#;
        let vars: [(&str, &str); 0] = [];
        assert_eq!(eval_checksum_expr(expr, body, &vars), None);
    }

    #[test]
    fn test_eval_checksum_expr_rejects_bare_hash_result() {
        // A bare hash (no algo: prefix) is rejected rather than assumed sha256.
        let body = format!(r#"{{"files":[{{"os":"linux","sha256":"{SHA256_LOWER}"}}]}}"#);
        let expr = r#"filter(fromJSON(body).files, { #.os == os })[0].sha256"#;
        let vars = [("os", "linux")];
        assert_eq!(eval_checksum_expr(expr, &body, &vars), None);
    }

    #[test]
    fn test_eval_checksum_expr_honors_explicit_algo_prefix() {
        // When the algorithm varies, the expression builds the `algo:hash`
        // string itself; the prefix is used as-is rather than the default.
        let body = format!(
            r#"{{"files":[{{"os":"linux","algo":"sha512","checksum":"{SHA512_LOWER}"}}]}}"#
        );
        let expr =
            r#"let f = filter(fromJSON(body).files, { #.os == os })[0]; f.algo + ":" + f.checksum"#;
        let vars = [("os", "linux")];
        assert_eq!(
            eval_checksum_expr(expr, &body, &vars),
            Some(format!("sha512:{SHA512_LOWER}"))
        );
    }

    #[test]
    fn test_clean_binary_name() {
        // Test basic OS/arch removal
        assert_eq!(
            clean_binary_name("docker-compose-linux-x86_64", None),
            "docker-compose"
        );
        assert_eq!(
            clean_binary_name("docker-compose-linux-x86_64.exe", None),
            "docker-compose.exe"
        );
        assert_eq!(clean_binary_name("tool-darwin-arm64", None), "tool");
        assert_eq!(
            clean_binary_name("mytool-v1.2.3-windows-amd64", None),
            "mytool"
        );

        // Test different separators
        assert_eq!(clean_binary_name("app_linux_amd64", None), "app");
        assert_eq!(clean_binary_name("app-linux_x64", None), "app");
        assert_eq!(clean_binary_name("app_darwin-arm64", None), "app");

        // Test arch before OS
        assert_eq!(clean_binary_name("tool-x86_64-linux", None), "tool");
        assert_eq!(clean_binary_name("tool_amd64_windows", None), "tool");
        assert_eq!(
            clean_binary_name(
                "code2prompt-x86_64-pc-windows-msvc.exe",
                Some("mufeedvh/code2prompt")
            ),
            "code2prompt.exe"
        );

        // Test with tool name hint
        assert_eq!(
            clean_binary_name("docker-compose-linux-x86_64", Some("docker-compose")),
            "docker-compose"
        );
        assert_eq!(
            clean_binary_name("compose-linux-x86_64", Some("compose")),
            "compose"
        );

        // Test single OS or arch suffix
        assert_eq!(clean_binary_name("binary-linux", None), "binary");
        assert_eq!(clean_binary_name("binary-x86_64", None), "binary");
        assert_eq!(clean_binary_name("binary_arm64", None), "binary");

        // Test version removal
        assert_eq!(clean_binary_name("tool-v1.2.3", None), "tool");
        assert_eq!(clean_binary_name("app-2.0.0", None), "app");
        assert_eq!(clean_binary_name("binary_v3.2.1", None), "binary");
        assert_eq!(clean_binary_name("tool-1.0.0-alpha", None), "tool");
        assert_eq!(clean_binary_name("app-v2.0.0-rc1", None), "app");

        // Test version removal with tool name hint
        assert_eq!(
            clean_binary_name("docker-compose-v2.29.1", Some("docker-compose")),
            "docker-compose"
        );
        assert_eq!(
            clean_binary_name("compose-2.29.1", Some("compose")),
            "compose"
        );

        // Test no cleaning needed
        assert_eq!(clean_binary_name("simple-tool", None), "simple-tool");

        // Test that executable extensions are preserved
        assert_eq!(clean_binary_name("app-linux-x64.exe", None), "app.exe");
        assert_eq!(
            clean_binary_name("tool-v1.2.3-windows.bat", None),
            "tool.bat"
        );
        assert_eq!(
            clean_binary_name("script-darwin-arm64.sh", None),
            "script.sh"
        );
        assert_eq!(
            clean_binary_name("app-linux.AppImage", None),
            "app.AppImage"
        );
        assert_eq!(
            clean_binary_name("opengrep_osx_arm64", Some("opengrep/opengrep")),
            "opengrep"
        );
        assert_eq!(
            clean_binary_name("opengrep_manylinux_x86", Some("opengrep/opengrep")),
            "opengrep"
        );
        assert_eq!(
            clean_binary_name("opengrep_musllinux_x86", Some("opengrep/opengrep")),
            "opengrep"
        );

        // Test edge cases
        assert_eq!(clean_binary_name("linux", None), "linux"); // Just OS name
        assert_eq!(clean_binary_name("", None), "");
    }

    #[test]
    fn test_rename_binary_name_preserves_executable_extension() {
        assert_eq!(
            rename_binary_name("code2prompt-x86_64-pc-windows-msvc.exe", "code2prompt"),
            "code2prompt.exe"
        );
        assert_eq!(
            rename_binary_name("tool-linux-x64", "tool-renamed"),
            "tool-renamed"
        );
    }

    #[test]
    fn test_strip_platform_token_suffix_uses_nearest_valid_suffix() {
        assert_eq!(
            strip_platform_token_suffix("code2prompt-x86_64-pc-windows-msvc"),
            Some("code2prompt".to_string())
        );
        assert_eq!(
            strip_platform_token_suffix("tool-v1.2.3-linux-x86_64"),
            Some("tool-v1.2.3".to_string())
        );
    }

    #[test]
    fn test_keep_extensions() {
        let dir = Path::new("/tmp");
        let initial_target = dir.join("new_tool");

        // Does not append extension not in the list
        assert_eq!(
            keep_extensions(
                dir,
                "mytool.sh",
                "new_tool",
                initial_target.clone(),
                &[".exe"]
            ),
            initial_target
        );

        // Appends if in the list
        assert_eq!(
            keep_extensions(
                dir,
                "mytool.sh",
                "new_tool",
                initial_target.clone(),
                &[".sh"]
            ),
            dir.join("new_tool.sh")
        );

        // Case insensitivity handled
        assert_eq!(
            keep_extensions(
                dir,
                "mytool.SH",
                "new_tool",
                initial_target.clone(),
                &[".sh"]
            ),
            dir.join("new_tool.sh")
        );

        // New name already has extension - avoids double extension
        assert_eq!(
            keep_extensions(
                dir,
                "mytool.exe",
                "new_tool.exe",
                dir.join("new_tool.exe"),
                &[".exe"]
            ),
            dir.join("new_tool.exe")
        );
    }

    #[test]
    fn test_keep_required_extensions() {
        let dir = Path::new("/tmp");
        let initial_target = dir.join("new_tool");

        if cfg!(windows) {
            // Keeps Windows executable extensions
            assert_eq!(
                keep_required_extensions(dir, "mytool.exe", "new_tool", initial_target.clone()),
                dir.join("new_tool.exe")
            );
            assert_eq!(
                keep_required_extensions(dir, "mytool.cmd", "new_tool", initial_target.clone()),
                dir.join("new_tool.cmd")
            );
            assert_eq!(
                keep_required_extensions(dir, "MYTOOL.BAT", "new_tool", initial_target.clone()),
                dir.join("new_tool.bat")
            );
        } else {
            // Does not append on non-windows
            assert_eq!(
                keep_required_extensions(dir, "mytool.exe", "new_tool", initial_target.clone()),
                initial_target
            );
        }
    }

    #[test]
    fn test_bin_name_for_download() {
        // Nested bin paths and names that already carry the extension.
        for (source, bin, windows) in [
            ("tool-windows-x64.exe", "tool", "tool.exe"),
            ("tool.x64.EXE", "tool", "tool.exe"),
            ("tool-windows.cmd", "bin/tool", "bin/tool.cmd"),
            ("tool-windows-x64.exe", "tool.exe", "tool.exe"),
            ("tool-windows-x64.exe", "TOOL.EXE", "TOOL.EXE"),
            // Only the extensions Windows needs are kept.
            ("tool.sh", "tool", "tool"),
            ("tool-linux-x64", "tool", "tool"),
        ] {
            let expected = if cfg!(windows) { windows } else { bin };
            assert_eq!(
                bin_name_for_download(source, bin),
                expected,
                "{source} with bin={bin}"
            );
        }
    }

    /// `platforms = { "<name>" = { <key> = ... } }`, the shape a nested table takes.
    fn nested_platforms(entries: &[(&str, &str)], key_type: &str) -> ToolVersionOptions {
        let mut platforms = toml::value::Table::new();
        for (platform_key, value) in entries {
            let mut entry = toml::value::Table::new();
            entry.insert(key_type.to_string(), toml::Value::String(value.to_string()));
            platforms.insert(platform_key.to_string(), toml::Value::Table(entry));
        }
        let mut opts = IndexMap::new();
        opts.insert("platforms".to_string(), toml::Value::Table(platforms));
        ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        }
    }

    #[test]
    fn list_available_platforms_names_keys_mise_does_not_recognise() {
        // What the list is for: telling someone which platform keys their tool declares. Probing a
        // grid of known OS and arch tokens could only ever name the ones mise already knew, so a
        // typo came back as an empty list and the http backend told the author to provide a `url`
        // they had written. Measured before the change, host windows-x64:
        //
        //     platforms = { lnux-x64  = { url = ... } }  ->  Http backend requires 'url' option
        //     platforms = { linux-x64 = { url = ... } }  ->  ... Available: linux-x64.
        let opts = nested_platforms(
            &[
                ("lnux-x64", "https://example.invalid/a.tar.gz"),
                ("linux_x64", "https://example.invalid/b.tar.gz"),
                ("plan9-mips", "https://example.invalid/c.tar.gz"),
            ],
            "url",
        );

        let platforms = list_available_platforms_with_key(&opts, "url");

        assert!(platforms.iter().any(|i| i == "lnux-x64"), "{platforms:?}");
        assert!(platforms.iter().any(|i| i == "linux_x64"), "{platforms:?}");
        assert!(platforms.iter().any(|i| i == "plan9-mips"), "{platforms:?}");
    }

    #[test]
    fn list_available_platforms_still_names_the_keys_the_grid_used_to_find() {
        // The control for removing the token grid: everything it could see is still seen.
        let opts = nested_platforms(
            &[
                ("linux-x64", "https://example.invalid/linux.tar.gz"),
                ("macos-arm64", "https://example.invalid/macos.tar.gz"),
                ("windows-x64", "https://example.invalid/windows.zip"),
            ],
            "url",
        );

        let platforms = list_available_platforms_with_key(&opts, "url");

        for expected in ["linux-x64", "macos-arm64", "windows-x64"] {
            assert!(platforms.iter().any(|i| i == expected), "{platforms:?}");
        }
    }

    #[test]
    fn list_available_platforms_is_about_one_key_not_every_platform() {
        // The second control, and the one that stops this from becoming "list every platform
        // mentioned anywhere": a platform that declares a checksum but no url must not be offered
        // as somewhere a url could be found.
        let opts = nested_platforms(&[("linux-x64", "sha256:abc")], "checksum");

        assert!(list_available_platforms_with_key(&opts, "url").is_empty());
        assert_eq!(
            list_available_platforms_with_key(&opts, "checksum"),
            vec!["linux-x64".to_string()]
        );
    }

    #[test]
    fn list_available_platforms_skips_a_value_the_lookup_would_reject() {
        // Existence is not enough. The nested lookup converts scalars and returns nothing for a
        // table or an array, so a `url` written as either resolves to no URL -- and offering its
        // platform as available sends the reader looking for a key that is already there. The
        // token grid this replaced had the same hole, since `contains_key` only asks whether
        // something is at the path.
        let mut platforms = toml::value::Table::new();

        let mut as_table = toml::value::Table::new();
        as_table.insert(
            "url".to_string(),
            toml::Value::Table({
                let mut inner = toml::value::Table::new();
                inner.insert("href".to_string(), toml::Value::String("x".to_string()));
                inner
            }),
        );
        platforms.insert("linux-x64".to_string(), toml::Value::Table(as_table));

        let mut as_array = toml::value::Table::new();
        as_array.insert(
            "url".to_string(),
            toml::Value::Array(vec![toml::Value::String("x".to_string())]),
        );
        platforms.insert("macos-arm64".to_string(), toml::Value::Table(as_array));

        let mut as_string = toml::value::Table::new();
        as_string.insert(
            "url".to_string(),
            toml::Value::String("https://example.invalid/w.zip".to_string()),
        );
        platforms.insert("windows-x64".to_string(), toml::Value::Table(as_string));

        let mut opts = IndexMap::new();
        opts.insert("platforms".to_string(), toml::Value::Table(platforms));
        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        let platforms = list_available_platforms_with_key(&tool_opts, "url");

        // The control is the third entry: a well-formed neighbour still shows up, so this is a
        // value check rather than the list quietly emptying itself.
        assert_eq!(platforms, vec!["windows-x64".to_string()]);
    }

    #[test]
    fn list_available_platforms_reads_a_literal_dotted_key() {
        // The other shape `ToolVersionOptions::contains_key` resolves, and the other half of what
        // the grid was covering: the whole path written as one top-level key.
        let mut opts = IndexMap::new();
        opts.insert(
            "platforms.lnux-x64.url".to_string(),
            toml::Value::String("https://example.invalid/a.tar.gz".to_string()),
        );
        opts.insert(
            "platform.macos-arm64.url".to_string(),
            toml::Value::String("https://example.invalid/b.tar.gz".to_string()),
        );
        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        let platforms = list_available_platforms_with_key(&tool_opts, "url");

        assert!(platforms.iter().any(|i| i == "lnux-x64"), "{platforms:?}");
        assert!(
            platforms.iter().any(|i| i == "macos-arm64"),
            "{platforms:?}"
        );
    }

    #[test]
    fn test_list_available_platforms_with_key_flat_preserves_arch_underscore() {
        let mut opts = IndexMap::new();
        // Flat keys with os_arch_keytype naming
        opts.insert(
            "platforms_macos_x86_64_url".to_string(),
            toml::Value::String("https://example.com/macos-x86_64.tar.gz".to_string()),
        );
        opts.insert(
            "platforms_linux_x64_url".to_string(),
            toml::Value::String("https://example.com/linux-x64.tar.gz".to_string()),
        );
        // Different prefix variant also supported
        opts.insert(
            "platform_windows_arm64_url".to_string(),
            toml::Value::String("https://example.com/windows-arm64.zip".to_string()),
        );

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        let platforms = list_available_platforms_with_key(&tool_opts, "url");

        // Should convert only the OS/arch separator underscore to dash
        assert!(platforms.iter().any(|i| i == "macos-x86_64"));
        assert!(!platforms.iter().any(|i| i == "macos-x86-64"));

        assert!(platforms.iter().any(|i| i == "linux-x64"));
        assert!(platforms.iter().any(|i| i == "windows-arm64"));
    }

    #[test]
    fn test_verify_artifact_platform_specific() {
        let mut opts = IndexMap::new();
        opts.insert(
            "platforms".to_string(),
            toml::Value::String(
                r#"
[macos-x64]
checksum = "blake3:abc123"
size = "1024"

[macos-arm64]
checksum = "blake3:jkl012"
size = "4096"

[linux-x64]
checksum = "blake3:def456"
size = "2048"

[linux-arm64]
checksum = "blake3:mno345"
size = "5120"

[windows-x64]
checksum = "blake3:ghi789"
size = "3072"

[windows-arm64]
checksum = "blake3:mno345"
size = "5120"
"#
                .to_string(),
            ),
        );

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        // Test that platform-specific checksum and size are found
        // This test verifies that lookup_platform_key is being used correctly
        // The actual verification would require a real file, but we can test the lookup logic
        let checksum = lookup_platform_key(&tool_opts, "checksum");
        let size = lookup_platform_key(&tool_opts, "size");

        // Skip the test if the current platform isn't supported in the test data
        if checksum.is_none() || size.is_none() {
            eprintln!(
                "Skipping test_verify_artifact_platform_specific: current platform not supported in test data"
            );
            return;
        }

        // The exact values depend on the current platform, but we should get some value
        // If we're not on a supported platform, the test should still pass
        // since the function should handle missing platform-specific values gracefully
        assert!(checksum.is_some());
        assert!(size.is_some());
    }

    #[test]
    fn test_verify_artifact_checks_size_without_a_checksum() {
        let backend = crate::backend::gem::GemBackend::from_arg("gem:rubocop".into());
        let tv = test_tool_version(&backend, "1.0.0", &[]);
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("tool.tar.gz");
        std::fs::write(&file_path, b"12345").unwrap();
        let size_opts = |size: &str| {
            let mut opts = ToolVersionOptions::default();
            opts.opts
                .insert("size".to_string(), toml::Value::String(size.to_string()));
            opts
        };

        let err = verify_artifact(&tv, &file_path, &size_opts("4"), None)
            .expect_err("a size mismatch must fail even without a checksum");
        assert!(
            err.to_string().contains("Size mismatch"),
            "unexpected error: {err}"
        );

        let err = verify_artifact(&tv, &file_path, &size_opts("big"), None)
            .expect_err("a non-numeric size must fail");
        assert!(
            err.to_string().contains("invalid size option: big"),
            "unexpected error: {err}"
        );

        verify_artifact(&tv, &file_path, &size_opts("5"), None).unwrap();
    }

    #[test]
    fn test_verify_artifact_fallback_to_generic() {
        let mut opts = IndexMap::new();
        opts.insert(
            "checksum".to_string(),
            toml::Value::String("blake3:generic123".to_string()),
        );
        opts.insert("size".to_string(), toml::Value::String("512".to_string()));

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        // Test that generic fallback works when no platform-specific values exist
        let checksum = lookup_with_fallback(&tool_opts, "checksum");
        let size = lookup_with_fallback(&tool_opts, "size");

        assert_eq!(checksum, Some("blake3:generic123".to_string()));
        assert_eq!(size, Some("512".to_string()));
    }

    #[test]
    fn test_lookup_platform_key_bin_path() {
        let mut opts = IndexMap::new();
        opts.insert(
            "platform".to_string(),
            toml::Value::String(
                r#"
[macos-arm64]
bin_path = "CMake.app/Contents/bin"

[linux-x64]
bin_path = "bin"

[windows-x64]
bin_path = "."
"#
                .to_string(),
            ),
        );

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        // Test that platform-specific bin_path is found
        let bin_path = lookup_platform_key(&tool_opts, "bin_path");

        // The exact value depends on the current platform
        if let Some(bp) = bin_path {
            // Should be one of the platform-specific values
            assert!(
                bp == "CMake.app/Contents/bin" || bp == "bin" || bp == ".",
                "Expected platform-specific bin_path, got: {}",
                bp
            );
        }
    }

    #[test]
    fn test_lookup_platform_key_bin() {
        let mut opts = IndexMap::new();
        opts.insert(
            "platforms".to_string(),
            toml::Value::String(
                r#"
[macos-arm64]
bin = "xmake"

[linux-x64]
bin = "xmake"

[windows-x64]
bin = "xmake.exe"
"#
                .to_string(),
            ),
        );

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        // Test that platform-specific bin is found
        let bin = lookup_platform_key(&tool_opts, "bin");

        // The exact value depends on the current platform
        if let Some(b) = bin {
            // Should be one of the platform-specific values
            assert!(
                b == "xmake" || b == "xmake.exe",
                "Expected platform-specific bin, got: {}",
                b
            );
        }
    }

    #[test]
    fn test_lookup_platform_key_bin_with_fallback() {
        let mut opts = IndexMap::new();
        opts.insert(
            "bin".to_string(),
            toml::Value::String("generic-tool".to_string()),
        );
        opts.insert(
            "platforms".to_string(),
            toml::Value::String(
                r#"
[windows-x64]
bin = "tool.exe"
"#
                .to_string(),
            ),
        );

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        // Test that platform-specific bin takes precedence, or falls back to generic
        let bin = lookup_with_fallback(&tool_opts, "bin");

        assert!(bin.is_some());
        let bin_value = bin.unwrap();
        // On Windows x64, should get "tool.exe", otherwise "generic-tool"
        assert!(
            bin_value == "tool.exe" || bin_value == "generic-tool",
            "Expected platform-specific or generic bin, got: {}",
            bin_value
        );
    }

    #[test]
    fn test_lookup_with_fallback_coerces_scalar_values() {
        let mut opts = IndexMap::new();
        opts.insert("strip_components".to_string(), toml::Value::Integer(1));
        opts.insert("symlink_bins".to_string(), toml::Value::Boolean(true));

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        assert_eq!(
            lookup_with_fallback(&tool_opts, "strip_components"),
            Some("1".to_string())
        );
        assert_eq!(
            lookup_with_fallback(&tool_opts, "symlink_bins"),
            Some("true".to_string())
        );
    }

    #[test]
    fn test_lookup_platform_key_inline_format() {
        let mut opts = IndexMap::new();
        opts.insert(
            "platforms_windows_x64_bin".to_string(),
            toml::Value::String("xmake.exe".to_string()),
        );
        opts.insert(
            "platforms_linux_x64_bin".to_string(),
            toml::Value::String("xmake".to_string()),
        );
        opts.insert(
            "platforms_macos_arm64_bin".to_string(),
            toml::Value::String("xmake".to_string()),
        );

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        // Test that flat platform format works
        let bin = lookup_platform_key(&tool_opts, "bin");

        if let Some(b) = bin {
            assert!(
                b == "xmake" || b == "xmake.exe",
                "Expected platform-specific bin from flat format, got: {}",
                b
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_make_configured_bin_executable_marks_only_exact_bin() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let binary = tmp.path().join("selene");
        let readme = tmp.path().join("README.md");
        let config = tmp.path().join("selene.toml");
        let unrelated = tmp.path().join("counselene");
        std::fs::write(&binary, b"not-a-binary").unwrap();
        std::fs::write(&readme, b"not-a-binary").unwrap();
        std::fs::write(&config, b"not-a-binary").unwrap();
        std::fs::write(&unrelated, b"not-a-binary").unwrap();

        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&readme, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&unrelated, std::fs::Permissions::from_mode(0o644)).unwrap();

        make_configured_bin_executable(tmp.path(), "selene").unwrap();
        make_configured_bin_executable(tmp.path(), "missing").unwrap();

        assert!(file::is_executable(&binary));
        assert!(!file::is_executable(&readme));
        assert!(!file::is_executable(&config));
        assert!(!file::is_executable(&unrelated));
    }

    #[cfg(unix)]
    #[test]
    fn test_apply_rename_exe_table_renames_multiple_binaries_by_glob() {
        // An archive that ships several binaries with platform-suffixed names.
        // The table form should clean up all of them, not just one.
        let tmp = tempfile::tempdir().unwrap();
        let ols = tmp.path().join("ols-x86_64-unknown-linux-gnu");
        let odinfmt = tmp.path().join("odinfmt-x86_64-unknown-linux-gnu");
        std::fs::write(&ols, b"bin").unwrap();
        std::fs::write(&odinfmt, b"bin").unwrap();

        let value = toml::Value::Table({
            let mut t = toml::value::Table::new();
            t.insert("ols-*".to_string(), toml::Value::String("ols".to_string()));
            t.insert(
                "odinfmt-*".to_string(),
                toml::Value::String("odinfmt".to_string()),
            );
            t
        });

        apply_rename_exe(tmp.path(), &value, Some("ols")).unwrap();

        let ols_renamed = tmp.path().join("ols");
        let odinfmt_renamed = tmp.path().join("odinfmt");
        assert!(ols_renamed.is_file(), "ols should be renamed");
        assert!(odinfmt_renamed.is_file(), "odinfmt should be renamed");
        assert!(!ols.exists(), "original ols-* should be gone");
        assert!(!odinfmt.exists(), "original odinfmt-* should be gone");
        // ZIP archives drop the exec bit; rename should restore it.
        assert!(file::is_executable(&ols_renamed));
        assert!(file::is_executable(&odinfmt_renamed));
    }

    #[cfg(unix)]
    #[test]
    fn test_apply_rename_exe_table_exact_match() {
        let tmp = tempfile::tempdir().unwrap();
        let please = tmp.path().join("please");
        let other = tmp.path().join("please_sandbox");
        std::fs::write(&please, b"bin").unwrap();
        std::fs::write(&other, b"bin").unwrap();

        let value = toml::Value::Table({
            let mut t = toml::value::Table::new();
            t.insert("please".to_string(), toml::Value::String("plz".to_string()));
            t
        });

        apply_rename_exe(tmp.path(), &value, Some("please")).unwrap();

        assert!(tmp.path().join("plz").is_file());
        assert!(!please.exists());
        // Untargeted binaries are left untouched.
        assert!(other.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn test_apply_rename_exe_string_delegates_to_single_rename() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("please");
        std::fs::write(&bin, b"bin").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let value = toml::Value::String("plz".to_string());
        apply_rename_exe(tmp.path(), &value, Some("please")).unwrap();

        assert!(tmp.path().join("plz").is_file());
        assert!(!bin.exists());
    }

    #[test]
    fn test_apply_rename_exe_table_missing_source_is_noop() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("keep"), b"bin").unwrap();

        let value = toml::Value::Table({
            let mut t = toml::value::Table::new();
            t.insert(
                "nonexistent-*".to_string(),
                toml::Value::String("whatever".to_string()),
            );
            t
        });

        // No matching file: warns and leaves the directory untouched.
        apply_rename_exe(tmp.path(), &value, None).unwrap();
        assert!(tmp.path().join("keep").is_file());
        assert!(!tmp.path().join("whatever").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_apply_rename_exe_table_does_not_rename_its_own_output() {
        // `tool-*` -> `tool` then `tool` -> `renamed` must not chain: the file
        // produced by the first mapping must not be consumed by the second.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("tool-linux-x64"), b"bin").unwrap();

        let value = toml::Value::Table({
            let mut t = toml::value::Table::new();
            t.insert(
                "tool-*".to_string(),
                toml::Value::String("tool".to_string()),
            );
            t.insert(
                "tool".to_string(),
                toml::Value::String("renamed".to_string()),
            );
            t
        });

        apply_rename_exe(tmp.path(), &value, None).unwrap();

        // The `tool-*` mapping wins; the `tool` mapping finds nothing (its only
        // candidate was the freshly-created output, which is not re-matched).
        assert!(tmp.path().join("tool").is_file());
        assert!(!tmp.path().join("renamed").exists());
        assert!(!tmp.path().join("tool-linux-x64").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_apply_rename_exe_table_errors_on_shared_target() {
        // Two sources mapped to the same target is unsatisfiable: the install
        // must fail loudly rather than silently drop one binary and report success.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a-bin"), b"aaa").unwrap();
        std::fs::write(tmp.path().join("b-bin"), b"bbb").unwrap();

        let value = toml::Value::Table({
            let mut t = toml::value::Table::new();
            t.insert(
                "a-bin".to_string(),
                toml::Value::String("common".to_string()),
            );
            t.insert(
                "b-bin".to_string(),
                toml::Value::String("common".to_string()),
            );
            t
        });

        let err = apply_rename_exe(tmp.path(), &value, None).unwrap_err();
        assert!(
            err.to_string().contains("target already exists"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_apply_rename_exe_rejects_path_traversal_targets() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("tool"), b"bin").unwrap();

        // Table form: a target escaping the directory fails before any rename.
        for target in ["../tool", "/abs/tool", "sub/tool"] {
            let value = toml::Value::Table({
                let mut t = toml::value::Table::new();
                t.insert("tool".to_string(), toml::Value::String(target.to_string()));
                t
            });
            let err = apply_rename_exe(tmp.path(), &value, None).unwrap_err();
            assert!(
                err.to_string().contains("plain file name"),
                "unexpected error for {target:?}: {err}"
            );
            assert!(tmp.path().join("tool").is_file(), "nothing may be renamed");
        }

        // String form takes the same validation path.
        let value = toml::Value::String("../evil".to_string());
        let err = apply_rename_exe(tmp.path(), &value, Some("tool")).unwrap_err();
        assert!(err.to_string().contains("plain file name"), "{err}");
        assert!(!tmp.path().join("..").join("evil").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_apply_rename_exe_table_glob_skips_collateral_files() {
        // A glob must pick the real binary, not a lexicographically-earlier
        // collateral file like a license that also matches the pattern.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("ols-license.txt"), b"MIT").unwrap();
        std::fs::write(tmp.path().join("ols-x86_64-unknown-linux-gnu"), b"bin").unwrap();

        let value = toml::Value::Table({
            let mut t = toml::value::Table::new();
            t.insert("ols-*".to_string(), toml::Value::String("ols".to_string()));
            t
        });

        apply_rename_exe(tmp.path(), &value, None).unwrap();

        // The binary is renamed; the license is untouched.
        assert_eq!(std::fs::read(tmp.path().join("ols")).unwrap(), b"bin");
        assert!(tmp.path().join("ols-license.txt").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn test_apply_rename_exe_table_sets_exec_bit_when_already_named() {
        use std::os::unix::fs::PermissionsExt;

        // A ZIP-extracted file already carrying the target name must still be made
        // executable, matching the behavior of renames that move a file.
        let tmp = tempfile::tempdir().unwrap();
        let tool = tmp.path().join("tool");
        std::fs::write(&tool, b"bin").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!file::is_executable(&tool));

        let value = toml::Value::Table({
            let mut t = toml::value::Table::new();
            t.insert("tool".to_string(), toml::Value::String("tool".to_string()));
            t
        });

        apply_rename_exe(tmp.path(), &value, None).unwrap();

        assert!(tool.is_file());
        assert!(file::is_executable(&tool));
    }

    #[cfg(unix)]
    #[test]
    fn test_apply_rename_exe_table_ignores_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::fs::set_permissions(outside.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = tmp.path().join("tool-linux-x64");
        symlink(outside.path(), &link).unwrap();

        let value = toml::Value::Table({
            let mut t = toml::value::Table::new();
            t.insert(
                "tool-*".to_string(),
                toml::Value::String("tool".to_string()),
            );
            t
        });

        apply_rename_exe(tmp.path(), &value, None).unwrap();

        assert!(
            link.is_symlink(),
            "the archive symlink must remain untouched"
        );
        assert!(!tmp.path().join("tool").exists());
        assert_eq!(
            outside.path().metadata().unwrap().permissions().mode() & 0o777,
            0o600,
            "the external target's permissions must not change"
        );
    }

    #[test]
    fn a_declared_layout_keeps_the_name_the_manifest_gave() {
        let bare = ToolVersionOptions::default();
        assert!(
            may_clean_archive_binary(ArchiveLayout::Guessed, &bare),
            "with nothing describing the archive, a lone suffixed binary is tidied"
        );
        assert!(
            !may_clean_archive_binary(ArchiveLayout::Declared, &bare),
            "a signed manifest names each executable by path, and renaming one \
             would move it out from under that path"
        );
        let mut opts = IndexMap::new();
        opts.insert(
            "bin".to_string(),
            toml::Value::String("tool-linux-x86_64".to_string()),
        );
        let named = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };
        assert!(!may_clean_archive_binary(ArchiveLayout::Guessed, &named));
    }

    #[test]
    fn test_auto_clean_single_archive_binary_strips_platform_suffix() {
        // A single-file archive whose inner binary carries a platform suffix that
        // doesn't match the host (linux archive shipping a macos-named binary)
        // should still be renamed to the clean tool name. See discussion #6532.
        let tmp = tempfile::tempdir().unwrap();
        let extracted = tmp.path().join("gdscript-formatter-macos-aarch64");
        std::fs::write(&extracted, b"not-a-binary").unwrap();

        auto_clean_single_archive_binary(tmp.path(), "GDScript-formatter").unwrap();

        let cleaned = tmp.path().join("gdscript-formatter");
        assert!(cleaned.is_file(), "binary should be renamed to clean name");
        // make_executable is a no-op on Windows (executability is inferred from
        // the file extension there), so only assert it on Unix.
        #[cfg(unix)]
        assert!(file::is_executable(&cleaned));
        assert!(!extracted.exists(), "suffixed name should no longer exist");
    }

    #[test]
    fn test_auto_clean_single_archive_binary_leaves_multi_file_archive() {
        // With more than one relevant file we cannot tell which is the binary,
        // so nothing should be renamed.
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("tool-linux-x86_64");
        let b = tmp.path().join("helper-linux-x86_64");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();

        auto_clean_single_archive_binary(tmp.path(), "tool").unwrap();

        assert!(a.is_file());
        assert!(b.is_file());
        assert!(!tmp.path().join("tool").exists());
        assert!(!tmp.path().join("helper").exists());
    }

    #[test]
    fn test_auto_clean_single_archive_binary_leaves_already_clean_name() {
        // A single file without a platform suffix must be left untouched.
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("tool");
        std::fs::write(&bin, b"x").unwrap();

        auto_clean_single_archive_binary(tmp.path(), "tool").unwrap();

        assert!(bin.is_file());
        assert_eq!(file::ls(tmp.path()).unwrap().len(), 1);
    }

    #[test]
    fn test_auto_clean_single_archive_binary_leaves_nonexec_companion() {
        // A clean-named companion extracted without an exec bit (e.g. from a zip
        // that stored no permissions) still makes the archive multi-file, so the
        // suffixed binary must NOT be renamed — the outcome must not depend on
        // executable permissions. Regression for the permission-dependent
        // multi-binary guard. See discussion #6532.
        let tmp = tempfile::tempdir().unwrap();
        let suffixed = tmp.path().join("tool-linux-x86_64");
        let companion = tmp.path().join("helper");
        std::fs::write(&suffixed, b"x").unwrap();
        std::fs::write(&companion, b"x").unwrap();
        // Intentionally not marked executable.

        auto_clean_single_archive_binary(tmp.path(), "tool").unwrap();

        assert!(suffixed.is_file(), "suffixed binary must be left untouched");
        assert!(companion.is_file(), "companion must be left untouched");
        assert!(!tmp.path().join("tool").exists());
    }

    #[test]
    fn test_auto_clean_single_archive_binary_ignores_license_readme_siblings() {
        // LICENSE/README are dropped by should_skip_file, so the common
        // "binary + LICENSE + README" layout is still treated as single-binary
        // and the suffix is cleaned. See discussion #6532.
        let tmp = tempfile::tempdir().unwrap();
        let extracted = tmp.path().join("tool-linux-x86_64");
        std::fs::write(&extracted, b"x").unwrap();
        std::fs::write(tmp.path().join("LICENSE"), b"lic").unwrap();
        std::fs::write(tmp.path().join("README.md"), b"readme").unwrap();

        auto_clean_single_archive_binary(tmp.path(), "tool").unwrap();

        assert!(
            tmp.path().join("tool").is_file(),
            "binary should be cleaned"
        );
        assert!(!extracted.exists());
    }

    #[test]
    fn test_archive_bin_search_dir_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let install = tmp.path();

        // No explicit bin_path and no bin/ dir -> install root.
        assert_eq!(archive_bin_search_dir(install, None), install.to_path_buf());

        // Implicit bin/ dir present -> bin/.
        let bin_dir = install.join("bin");
        std::fs::create_dir(&bin_dir).unwrap();
        assert_eq!(archive_bin_search_dir(install, None), bin_dir);

        // Explicit bin_path always wins.
        let explicit = install.join("custom");
        assert_eq!(
            archive_bin_search_dir(install, Some(explicit.as_path())),
            explicit
        );
    }

    #[test]
    fn test_auto_clean_single_archive_binary_in_implicit_bin_dir() {
        // An archive whose sole platform-suffixed binary lives under bin/ should
        // still be cleaned, since archive_bin_search_dir points there. See #6532.
        let tmp = tempfile::tempdir().unwrap();
        let install = tmp.path();
        let bin_dir = install.join("bin");
        std::fs::create_dir(&bin_dir).unwrap();
        let extracted = bin_dir.join("tool-linux-x86_64");
        std::fs::write(&extracted, b"x").unwrap();

        let search_dir = archive_bin_search_dir(install, None);
        assert_eq!(search_dir, bin_dir);
        auto_clean_single_archive_binary(&search_dir, "tool").unwrap();

        let cleaned = bin_dir.join("tool");
        assert!(cleaned.is_file());
        // make_executable is a no-op on Windows; only assert executability on Unix.
        #[cfg(unix)]
        assert!(file::is_executable(&cleaned));
        assert!(!extracted.exists());
    }

    #[test]
    fn test_rename_executable_in_dir_is_case_insensitive() {
        // The tool_name (repo short name) can differ in case from the extracted
        // file, e.g. `GDScript-formatter` vs `gdscript-formatter-macos-aarch64`.
        // The substring match must be case-insensitive so `bin=`/`rename_exe=`
        // can locate the file. See discussion #6532.
        let tmp = tempfile::tempdir().unwrap();
        let extracted = tmp.path().join("gdscript-formatter-macos-aarch64");
        std::fs::write(&extracted, b"x").unwrap();
        file::make_executable(&extracted).unwrap();

        rename_executable_in_dir(tmp.path(), "gdscript-formatter", Some("GDScript-formatter"))
            .unwrap();

        assert!(tmp.path().join("gdscript-formatter").is_file());
        assert!(!extracted.exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_rename_executable_in_dir_does_not_move_a_symlink_to_another_directory() {
        use std::os::unix::fs::symlink;

        // The archive's links are checked where the archive put them. Moved out
        // of a `.app` bundle, or into the directory a nested `bin` names, the
        // same relative target names another path, which can be outside the
        // install directory.
        let tmp = tempfile::tempdir().unwrap();
        let payload = tmp.path().join("payload");
        std::fs::write(&payload, b"x").unwrap();
        file::make_executable(&payload).unwrap();

        let bundle = tmp.path().join("bundle");
        let macos = bundle.join("Tool.app").join("Contents").join("MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        symlink("../../../../payload", macos.join("tool")).unwrap();
        let err = rename_executable_in_dir(&bundle, "mytool", Some("tool")).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert!(macos.join("tool").is_symlink());
        assert!(bundle.join("mytool").symlink_metadata().is_err());

        let nested = tmp.path().join("nested");
        std::fs::create_dir_all(nested.join("bin")).unwrap();
        symlink("../payload", nested.join("tool")).unwrap();
        let err = rename_executable_in_dir(&nested, "bin/tool", Some("tool")).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert!(nested.join("bin").join("tool").symlink_metadata().is_err());

        // Renamed within its directory, the link still names the same file.
        rename_executable_in_dir(&nested, "mytool", Some("tool")).unwrap();
        assert_eq!(
            std::fs::read_link(nested.join("mytool")).unwrap(),
            Path::new("../payload")
        );

        // A bundle that ships its executable as a file is renamed as before.
        let app = tmp.path().join("app");
        let macos = app.join("Tool.app").join("Contents").join("MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(macos.join("tool"), b"x").unwrap();
        file::make_executable(macos.join("tool")).unwrap();
        rename_executable_in_dir(&app, "mytool", Some("tool")).unwrap();
        assert!(app.join("mytool").is_file());
    }

    /// With mise-versions failing, GitHub's 404 for one spelling of a tag
    /// must still let the next spelling be tried.
    #[tokio::test]
    async fn test_github_404_after_mirror_failure_tries_the_next_tag() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/missing")
            .with_status(404)
            .create_async()
            .await;
        let url = format!("{}/missing", server.url());

        let tag = try_release_tags("0.3.2", None, None, None, None, async |tag| {
            if tag != "v0.3.2" {
                return Ok(tag);
            }
            let github = reqwest::get(&url).await?.error_for_status().unwrap_err();
            let mirror = jdx_err::err!("HTTP status server error (502 Bad Gateway)");
            Err(jdx_err::Report::from(
                mise_util::versions_host::GithubRetryFailed::new(
                    "GitHub release o/r@v0.3.2",
                    &mirror,
                    github.into(),
                ),
            ))
        })
        .await
        .unwrap();
        assert_eq!(tag, "0.3.2");
    }

    #[test]
    fn test_tag_candidates_reconstructs_a_tag_that_repeats_the_version_prefix() {
        // Tag `a-a-1.2.3` with `version_prefix = "a-"` is listed as `a-1.2.3`,
        // so the listed version still starts with the prefix. Prefixing it again
        // is the only candidate that names the tag it came from.
        let candidates = tag_candidates("a-1.2.3", Some("a-"), Some("test/repo"));
        assert_eq!(candidates.first().map(String::as_str), Some("a-a-1.2.3"));
        assert!(candidates.iter().any(|i| i == "a-1.2.3"));
    }

    #[test]
    fn test_tag_candidates_strips_the_version_prefix_one_copy_at_a_time() {
        // Stripping every prefix at once would skip the tag one level up, which
        // is the tag a repeated-prefix version was listed from. The fully
        // stripped version stays reachable, just last: it is what a request
        // written with the prefix repeated used to fall back to.
        let candidates = tag_candidates("a-a-1.2.3", Some("a-"), None);
        assert_eq!(
            candidates,
            vec![
                "a-a-a-1.2.3".to_string(),
                "a-a-1.2.3".to_string(),
                "a-1.2.3".to_string(),
                "1.2.3".to_string(),
            ],
        );
    }

    #[test]
    fn test_tag_candidates_prefixes_an_unprefixed_version() {
        assert_eq!(
            tag_candidates("1.2.3", Some("release-"), Some("test/repo")),
            vec!["release-1.2.3".to_string(), "1.2.3".to_string()],
        );
    }

    #[test]
    fn test_tag_candidates_never_repeats_a_tag() {
        // An empty version_prefix makes every branch produce the same tag.
        assert_eq!(
            tag_candidates("1.2.3", Some(""), None),
            vec!["1.2.3".to_string()],
        );
    }

    #[test]
    fn test_tag_candidates_without_a_version_prefix() {
        assert_eq!(
            tag_candidates("1.2.3", None, Some("test/repo")),
            vec![
                "v1.2.3".to_string(),
                "1.2.3".to_string(),
                "repo@1.2.3".to_string(),
                "test/repo@1.2.3".to_string(),
            ],
        );
        assert_eq!(
            tag_candidates("latest", None, Some("test/repo")),
            vec!["latest".to_string()]
        );
    }

    #[test]
    fn test_tag_candidates_try_a_decorated_version_as_written_first() {
        // `cli-2.6.0` and `kustomize/v5.8.1` already are their tags; a `v` in
        // front of them is a guess that 404s twice before the real tag is tried.
        assert_eq!(
            tag_candidates("cli-2.6.0", None, Some("mobile-dev-inc/maestro")),
            vec![
                "cli-2.6.0".to_string(),
                "vcli-2.6.0".to_string(),
                "maestro@cli-2.6.0".to_string(),
                "mobile-dev-inc/maestro@cli-2.6.0".to_string(),
            ],
        );
        assert_eq!(
            tag_candidates("kustomize/v5.8.1", None, None),
            vec![
                "kustomize/v5.8.1".to_string(),
                "vkustomize/v5.8.1".to_string()
            ],
        );
    }

    const GITHUB_API: &str = "https://api.github.com";

    async fn resolve_tags(
        version: &str,
        repo: &str,
        known_tag: Option<&str>,
        real_tag: &str,
    ) -> (String, Vec<String>) {
        resolve_tags_on(GITHUB_API, version, repo, known_tag, real_tag).await
    }

    async fn resolve_tags_on(
        api_url: &str,
        version: &str,
        repo: &str,
        known_tag: Option<&str>,
        real_tag: &str,
    ) -> (String, Vec<String>) {
        let tried = std::sync::Mutex::new(vec![]);
        let resolved = try_release_tags(
            version,
            None,
            Some(repo),
            Some(api_url),
            known_tag,
            |candidate| {
                tried.lock().unwrap().push(candidate.clone());
                let found = candidate == real_tag;
                async move {
                    if found {
                        Ok(candidate)
                    } else {
                        Err(jdx_err::err!("404 Not Found"))
                    }
                }
            },
        )
        .await
        .unwrap();
        (resolved, tried.into_inner().unwrap())
    }

    #[tokio::test]
    async fn test_try_release_tags_tries_the_listed_tag_before_guessing() {
        let (resolved, tried) =
            resolve_tags("4.210.0", "test/listed-tag", Some("4.210.0"), "4.210.0").await;
        assert_eq!(resolved, "4.210.0");
        assert_eq!(tried, vec!["4.210.0".to_string()]);
    }

    #[tokio::test]
    async fn test_try_release_tags_remembers_the_tag_that_resolved() {
        // The first lookup has to guess its way past `v6.6.2`; later lookups of
        // the same release in this process go straight to the tag that worked.
        let (_, tried) = resolve_tags("6.6.2", "test/remembered-tag", None, "6.6.2").await;
        assert_eq!(tried, vec!["v6.6.2".to_string(), "6.6.2".to_string()]);
        let (resolved, tried) = resolve_tags("6.6.2", "Test/Remembered-Tag", None, "6.6.2").await;
        assert_eq!(resolved, "6.6.2");
        assert_eq!(tried, vec!["6.6.2".to_string()]);
    }

    /// A resolver whose `1.2.3` release exists but lacks the wanted asset.
    async fn resolve_without_asset_on_listed_tag(
        repo: &str,
        working_tag: Option<&str>,
    ) -> (Result<String>, Vec<String>) {
        let tried = std::sync::Mutex::new(vec![]);
        let resolved = try_release_tags(
            "1.2.3",
            None,
            Some(repo),
            Some(GITHUB_API),
            Some("1.2.3"),
            |candidate| {
                tried.lock().unwrap().push(candidate.clone());
                let result = if candidate == "1.2.3" {
                    Err(jdx_err::err!("no asset found for linux-x64"))
                } else if Some(candidate.as_str()) == working_tag {
                    Ok(candidate)
                } else {
                    Err(jdx_err::err!("404 Not Found"))
                };
                async move { result }
            },
        )
        .await;
        (resolved, tried.into_inner().unwrap())
    }

    #[tokio::test]
    async fn test_try_release_tags_moves_past_a_listed_tag_without_the_asset() {
        // The listed tag's release exists but is the wrong one for this
        // lookup; the generated `v1.2.3` must still get its turn.
        let (resolved, tried) =
            resolve_without_asset_on_listed_tag("test/listed-no-asset", Some("v1.2.3")).await;
        assert_eq!(resolved.unwrap(), "v1.2.3");
        assert_eq!(tried, vec!["1.2.3".to_string(), "v1.2.3".to_string()]);
    }

    #[tokio::test]
    async fn test_try_release_tags_reports_the_listed_tags_error_when_nothing_resolves() {
        // Every generated spelling 404s, so the useful error is the listed
        // tag's, not the last 404.
        let (resolved, _) =
            resolve_without_asset_on_listed_tag("test/listed-no-asset-only", None).await;
        assert!(
            resolved.unwrap_err().to_string().contains("no asset found"),
            "the listed tag's error should be reported"
        );
    }

    #[tokio::test]
    async fn test_try_release_tags_keeps_enterprise_hosts_apart() {
        // The same owner/repo on github.com and on an enterprise host are
        // different repositories; a tag one resolved says nothing about the other.
        let (_, tried) = resolve_tags("1.0.0", "test/same-name", None, "1.0.0").await;
        assert_eq!(tried, vec!["v1.0.0".to_string(), "1.0.0".to_string()]);
        let (resolved, tried) = resolve_tags_on(
            "https://ghe.example.com/api/v3",
            "1.0.0",
            "test/same-name",
            None,
            "v1.0.0",
        )
        .await;
        assert_eq!(resolved, "v1.0.0");
        assert_eq!(tried, vec!["v1.0.0".to_string()]);
    }

    #[tokio::test]
    async fn test_try_release_tags_finds_a_tag_that_repeats_the_version_prefix() {
        // End to end through the resolver: only the real tag resolves, and the
        // version under test is exactly what `mise ls-remote` prints for it.
        let tried = std::sync::Mutex::new(vec![]);
        let resolved = try_release_tags(
            "a-1.2.3",
            Some("a-"),
            Some("test/repo"),
            None,
            None,
            |candidate: String| {
                tried.lock().unwrap().push(candidate.clone());
                async move {
                    if candidate == "a-a-1.2.3" {
                        Ok(candidate)
                    } else {
                        Err(jdx_err::err!("404 Not Found"))
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(resolved, "a-a-1.2.3");
        assert!(
            tried.lock().unwrap().contains(&"a-a-1.2.3".to_string()),
            "tried: {:?}",
            tried.lock().unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_tool_link_path_names_a_hashed_install_through_its_version_link() {
        let tmp = tempfile::tempdir().unwrap();
        let installs = tmp.path().join("installs");
        test_identity_install(&installs, "core:python", "3.12.1", "python-aaaaaaaa");
        test_link_install(&installs, "python", "3.12.1", "python-aaaaaaaa");

        let python = installs.join("python-aaaaaaaa/bin/python3");
        assert_eq!(
            tool_link_path(&installs, &python, "python"),
            Some(installs.join("python/3.12.1/bin/python3"))
        );
        // The installation itself.
        assert_eq!(
            tool_link_path(&installs, &installs.join("python-aaaaaaaa"), "python"),
            Some(installs.join("python/3.12.1"))
        );
        // Another tool's files are not rewritten as python's.
        assert_eq!(tool_link_path(&installs, &python, "ruby"), None);
    }

    #[test]
    fn test_ensure_safe_relative_bin_dir() {
        for ok in ["bin", "a/bin", "bin/", ".", "./", "./bin", ".\\bin", ""] {
            assert!(
                ensure_safe_relative_bin_dir("bin_path", ok).is_ok(),
                "should accept {ok:?}"
            );
        }
        for bad in [
            "/abs/dir",
            "/proc/self/cwd/evil",
            "..",
            "../evil",
            "bin/../../evil",
            "./../evil",
            ".//abs/dir",
            "..\\evil",
            "\\abs\\dir",
            "C:\\evil",
            "C:evil",
        ] {
            let err = ensure_safe_relative_bin_dir("bin_path", bad).unwrap_err();
            assert!(
                err.to_string().contains("inside the install directory"),
                "unexpected error for {bad:?}: {err}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_tool_link_path_keeps_paths_it_cannot_vouch_for() {
        let tmp = tempfile::tempdir().unwrap();
        let installs = tmp.path().join("installs");
        test_identity_install(&installs, "core:python", "3.12.1", "python-aaaaaaaa");
        test_identity_install(&installs, "core:python", "3.12.1", "python-bbbbbbbb");
        // The version link names the other variant, so it says nothing about this one.
        test_link_install(&installs, "python", "3.12.1", "python-bbbbbbbb");
        assert_eq!(
            tool_link_path(
                &installs,
                &installs.join("python-aaaaaaaa/bin/python3"),
                "python"
            ),
            None
        );
        assert_eq!(
            tool_link_path(
                &installs,
                &installs.join("python-bbbbbbbb/bin/python3"),
                "python"
            ),
            Some(installs.join("python/3.12.1/bin/python3"))
        );

        // A legacy path, a path elsewhere and a directory with no receipt are left alone.
        file::create_dir_all(installs.join("python/3.11.2/bin")).unwrap();
        file::create_dir_all(installs.join("plain-dir/bin")).unwrap();
        for path in [
            installs.join("python/3.11.2/bin/python3"),
            installs.join("plain-dir/bin/python3"),
            PathBuf::from("/usr/bin/python3"),
        ] {
            assert_eq!(tool_link_path(&installs, &path, "python"), None, "{path:?}");
        }
    }
}
