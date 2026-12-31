//! Remote config fragments (`include = [...]` in `mise.toml`).
//!
//! A fragment is a whole config file that another config pulls in, ranking just
//! below it. It is read on every config load, so it is fetched once and served
//! from a cache of its own. A reference that names immutable content (a git
//! commit sha or an OCI digest) is cached forever; a branch, tag or OCI tag is
//! refreshed once the cache is older than `fetch_remote_versions_cache`, and
//! the cached copy keeps working when a refresh fails or returns something
//! that does not load.
//!
//! Trust is the including file's. Outside paranoid mode a trusted config already
//! runs whatever its repository holds after the next `git pull`, so a fragment
//! that moves is no different. Paranoid mode binds trust to content, so there
//! an include must be pinned: the including file's hash then covers it.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jdx_err::{Result, WrapErr, bail, err};

use crate::config::config_file::ConfigFile;
use crate::config::config_file::mise_toml::MiseToml;
use crate::config::tasks::trust::record_safe_mode_skip;
use crate::config::windows_share::{leads_to_network_share, note_off_share};
use crate::config::{ConfigMap, Settings, SettingsExt, is_global_config, resolve_in_safe_mode};
use crate::file;
use crate::http::BodyTooLarge;
use crate::remote_source::{RemoteGitSource, RemoteSource};
use crate::task::task_file_providers::{
    OCI_INCLUDE_PREFIX, TaskFileArtifact, TaskFileProvidersBuilder, ZIP_INCLUDE_PREFIX,
    read_cached_git_file, validate_remote_git_path,
};
use crate::tera::contains_template_syntax;
use crate::{dirs, hash};

/// Under the cache directory.
const CACHE_DIR: &str = "config-includes";
const FRAGMENT_FILE: &str = "mise.toml";
const DEFAULT_TTL: Duration = Duration::from_secs(60 * 60);
/// The most text the includes of one project config may hold together in safe mode, where
/// nobody has reviewed how many there are. It is what one config file may hold.
const SAFE_MODE_TOTAL_LIMIT: u64 = file::CONFIG_FILE_LIMIT;

/// `cf` with everything it includes merged in, or `cf` itself when it includes
/// nothing. A fragment never becomes a config file of its own: it is part of
/// the file that includes it, so trust, paths and the lockfile are that file's.
/// `cwd` is the directory whose config `cf` is loaded for, `None` for the current one.
pub async fn apply(cf: Arc<dyn ConfigFile>, cwd: Option<&Path>) -> Result<Arc<dyn ConfigFile>> {
    // Checked before the references are rendered, since safe mode loads project
    // config without trust and a template is code.
    if Settings::safe_mode() && !is_global_config(cf.get_path()) {
        return Box::pin(apply_in_safe_mode(cf)).await;
    }
    let references = cf.remote_includes(cwd)?;
    if references.is_empty() {
        return Ok(cf);
    }
    let mut fragments = Vec::with_capacity(references.len());
    let mut checkouts = Checkouts::default();
    for reference in references {
        let fragment = load(cf.get_path(), &reference, Source::Providers(&mut checkouts))
            .await
            .wrap_err_with(|| format!("failed to load config include {reference}"))?;
        fragments.push(fragment);
    }
    merge(cf, fragments)
}

fn merge(
    cf: Arc<dyn ConfigFile>,
    fragments: Vec<(PathBuf, String)>,
) -> Result<Arc<dyn ConfigFile>> {
    cf.with_remote_fragments(fragments)
        .wrap_err("invalid config include")
        .map(|merged| merged.unwrap_or(cf))
}

/// [`apply`] for project config in safe mode, which nobody has trusted. It reads the
/// includes [`SafeInclude`] names and skips the others. A fragment is merged into the
/// project's file, so the restrictions safe mode puts on that file hold for it too.
///
/// What a skipped fragment declares is unknown, so each one is recorded: `mise lock` and
/// `mise prune` must not remove a tool for being undeclared.
///
/// The deferred cleanup runs inside an unrelated command and reads every tracked project. An
/// include that fails there counts as skipped, so that it keeps every tool but does not hold
/// up what needs no answer from it.
async fn apply_in_safe_mode(cf: Arc<dyn ConfigFile>) -> Result<Arc<dyn ConfigFile>> {
    match merge_safe_includes(cf.clone()).await {
        Err(err) if mise_util::network::is_suspended() => {
            let path = file::display_path(cf.get_path());
            debug!("safe mode skips the config includes of {path}: {err:#}");
            record_safe_mode_skip(|| format!("the config includes of {path}"));
            Ok(cf)
        }
        result => result,
    }
}

async fn merge_safe_includes(cf: Arc<dyn ConfigFile>) -> Result<Arc<dyn ConfigFile>> {
    let parent = cf.get_path();
    let mut fragments = vec![];
    let allowance = AtomicU64::new(SAFE_MODE_TOTAL_LIMIT);
    for reference in cf.unrendered_includes() {
        let loaded = match SafeInclude::of(parent, reference) {
            Some(include) => include.load(parent, reference, &allowance).await?,
            None => {
                debug!("safe mode skips the config include {reference}");
                None
            }
        };
        match loaded {
            Some(fragment) => fragments.push(fragment),
            None => record_safe_mode_skip(|| {
                format!(
                    "the config include `{reference}` of {}",
                    file::display_path(parent)
                )
            }),
        }
    }
    if fragments.is_empty() {
        return Ok(cf);
    }
    merge(cf, fragments)
}

/// The local includes that safe mode skipped, whose files may still appear.
static SKIPPED_FILES: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// Records an include for [`skipped_files`] when it is skipped. Looking for these later would
/// miss one whose file appeared after the config loaded.
fn record_skipped_file(path: PathBuf) {
    SKIPPED_FILES
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .insert(path);
}

/// The local includes that safe mode skipped in this process because they are missing, cannot
/// be read or lead to a network share, for `hook-env` to try at each prompt.
pub(crate) fn skipped_files() -> Vec<PathBuf> {
    SKIPPED_FILES
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .iter()
        .cloned()
        .collect()
}

fn opens(path: &Path) -> bool {
    path.is_file() && file::open_regular_file(path).is_ok()
}

/// Whether an include of [`skipped_files`] can be read now. Its links are followed only after they
/// are known to lead to no network share, since one may have changed since the config loaded.
pub(crate) fn is_readable_now(path: &Path) -> bool {
    !leads_to_network_share(path) && opens(path)
}

/// Takes the size of `body` from the bytes that the includes of `parent` may still hold.
fn charge(allowance: &AtomicU64, body: &str, parent: &Path) -> Result<()> {
    let left = allowance
        .load(Ordering::Relaxed)
        .checked_sub(body.len() as u64)
        .ok_or_else(|| includes_too_large(parent))?;
    allowance.store(left, Ordering::Relaxed);
    Ok(())
}

/// Fails the command, where another problem with a fetch only skips the include.
#[derive(Debug, thiserror::Error)]
#[error(
    "the config includes of {parent} are larger than {} MiB together, the most mise reads in safe \
     mode",
    SAFE_MODE_TOTAL_LIMIT / 1024 / 1024
)]
struct IncludesTooLarge {
    parent: String,
}

fn includes_too_large(parent: &Path) -> jdx_err::Report {
    let parent = file::display_path(parent);
    IncludesTooLarge { parent }.into()
}

/// An include that safe mode reads for project config. Reading it runs no code, takes no
/// file from outside the project, and sends no credential but the GitHub token a `github:`
/// tool of the project gets.
#[derive(Debug, PartialEq, Eq)]
enum SafeInclude {
    /// A path that resolves inside the project.
    Local { path: PathBuf, resolved: PathBuf },
    /// A `.toml` file of a github.com repository at a full commit sha.
    GitHub(GitHubFile),
}

#[derive(Debug, PartialEq, Eq)]
struct GitHubFile {
    /// `owner/repo`.
    repo: String,
    commit: String,
    path: String,
}

impl SafeInclude {
    /// `None` for an include that safe mode skips. That covers every template, also one that
    /// would render: `env` is empty in safe mode, so it could name another file than it
    /// otherwise does, and the tools of the real one would pass for undeclared.
    fn of(parent: &Path, reference: &str) -> Option<Self> {
        if contains_template_syntax(reference) {
            return None;
        }
        if !is_local(reference) {
            return GitHubFile::parse(reference).map(Self::GitHub);
        }
        let path = file::replace_path(reference);
        let path = resolve_local(parent, path).ok()?;
        if leads_to_network_share(&path) {
            record_skipped_file(path);
            return None;
        }
        note_off_share(&path);
        // No other config is loaded yet, so a monorepo counts only through its git checkout.
        let resolved = resolve_in_safe_mode(&path, parent, &ConfigMap::default())?;
        Some(Self::Local { path, resolved })
    }

    /// The fragment, or `None` when it cannot be had here, such as a private repository
    /// without a token or a file the checkout lacks. Safe mode goes on without it then, as
    /// without one it does not read. `allowance` is how many bytes may still be read or fetched,
    /// and goes down by what this took, also for a fetched file that is no valid include.
    async fn load(
        self,
        parent: &Path,
        reference: &str,
        allowance: &AtomicU64,
    ) -> Result<Option<(PathBuf, String)>> {
        match self {
            Self::Local { path, resolved } => {
                if !resolved.is_file() {
                    warn_once!(
                        "skipping the config include {reference} of {}: {} is not a file",
                        file::display_path(parent),
                        file::display_path(&path)
                    );
                    record_skipped_file(path);
                    return Ok(None);
                }
                // The path that was checked is the one read.
                let body = match file::read_config_to_string(&resolved) {
                    Ok(body) => body,
                    // Such as a file this user may not read. One that is too large or is not
                    // text is broken, and fails like one with a syntax error.
                    Err(err)
                        if err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|err| err.kind() != std::io::ErrorKind::InvalidData) =>
                    {
                        warn_once!(
                            "skipping the config include {reference} of {}: {err:#}",
                            file::display_path(parent)
                        );
                        record_skipped_file(path);
                        return Ok(None);
                    }
                    Err(err) => return Err(err),
                };
                charge(allowance, &body, parent)?;
                // Not the parser's message: it quotes the file, which may hold a secret the
                // job wrote into the checkout, and the project's author may see this output.
                if check_fragment(&body, parent, reference).is_err() {
                    bail!(
                        "invalid config include {reference} of {}; run mise without safe mode to \
                         see why",
                        file::display_path(parent)
                    );
                }
                Ok(Some((path, body)))
            }
            Self::GitHub(source) => {
                let before = allowance.load(Ordering::Relaxed);
                match load(parent, reference, Source::GitHub(&source, allowance)).await {
                    Ok(fragment) => {
                        // A cached copy was not fetched, so nothing has counted it yet.
                        if allowance.load(Ordering::Relaxed) == before {
                            charge(allowance, &fragment.1, parent)?;
                        }
                        Ok(Some(fragment))
                    }
                    Err(err) if err.is::<IncludesTooLarge>() => Err(err),
                    // The deferred cleanup may not fetch, which is nothing to warn about.
                    Err(err) if mise_util::network::is_suspended() => {
                        debug!("safe mode skips the config include {reference}: {err:#}");
                        Ok(None)
                    }
                    Err(err) => {
                        warn_once!(
                            "skipping the config include {reference} of {}: {err:#}",
                            file::display_path(parent)
                        );
                        Ok(None)
                    }
                }
            }
        }
    }
}

impl GitHubFile {
    fn parse(reference: &str) -> Option<Self> {
        if classify(reference).ok()? != Pin::Immutable {
            return None;
        }
        let git = RemoteSource::parse_git_https(reference)?;
        Some(Self {
            repo: github_repo(&git.url)?.to_string(),
            commit: git.git_ref?,
            path: git.path,
        })
    }

    /// Fetched over HTTPS and not with git, which would use the operator's SSH agent,
    /// credential helpers and git config. A project chose the URL, so no netrc login goes
    /// with it, as for a project's `github:` tool.
    ///
    /// Boxed, as every config load holds the future of [`load`], which would otherwise be
    /// too large for the stack.
    ///
    /// Fails with [`IncludesTooLarge`] once the file is larger than `allowance`, which goes
    /// down by its size otherwise.
    fn fetch<'a>(
        &'a self,
        allowance: &'a AtomicU64,
        parent: &'a Path,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async move {
            let limit = allowance.load(Ordering::Relaxed);
            let body = mise_util::untrusted_hosts::with_untrusted_url_scope(
                crate::packslip::fetch_github_config(&self.repo, &self.commit, &self.path, limit),
            )
            .await
            .map_err(|err| match BodyTooLarge::is_cause_of(&err) {
                true => includes_too_large(parent),
                false => err,
            })?;
            // The download was limited before it was decoded, which makes bytes that are not
            // UTF-8 longer.
            charge(allowance, &body, parent)?;
            Ok(body)
        })
    }
}

/// `owner/repo` of a github.com repository's HTTPS clone URL.
pub(super) fn github_repo(url: &str) -> Option<&str> {
    let repo = url
        .strip_prefix("https://github.com/")?
        .strip_suffix(".git")?;
    let (owner, name) = repo.split_once('/')?;
    let is_name = |s: &str| {
        !matches!(s, "" | "." | "..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (is_name(owner) && is_name(name)).then_some(repo)
}

/// Names the fragment at `include`, one of the [`ConfigFile::included_paths`] of `config`, in a
/// message. The cached copy of a remote one is no file to send a user to.
pub fn describe(include: &Path, config: &Path) -> String {
    let config = file::display_path(config);
    if include.starts_with(dirs::CACHE.join(CACHE_DIR)) {
        return format!("a remote `include` of {config}");
    }
    format!("{}, an `include` of {config}", file::display_path(include))
}

fn check_fragment(body: &str, parent: &Path, reference: &str) -> Result<()> {
    MiseToml::parse_remote_fragment(body, parent, None)
        .map(|_| ())
        .wrap_err_with(|| format!("invalid config include {reference}"))
}

/// Where [`load`] fetches a fragment from when it is due.
enum Source<'a> {
    /// What the reference names, with the checkouts to share between the includes of one file.
    Providers(&'a mut Checkouts),
    /// Safe mode: the file the reference names, and how many bytes may be fetched.
    GitHub(&'a GitHubFile, &'a AtomicU64),
}

/// The cached copy of a fragment, refreshed first from `source` when it is due.
async fn load(parent: &Path, reference: &str, source: Source<'_>) -> Result<(PathBuf, String)> {
    if is_local(reference) {
        return load_local(parent, reference);
    }
    let pin = classify(reference)?;
    if pin == Pin::Mutable
        && reference.starts_with(ZIP_INCLUDE_PREFIX)
        && Settings::try_get().is_ok_and(|s| s.paranoid.config())
    {
        bail!(
            "paranoid mode binds trust to content, and a zip:: include cannot be pinned, so it \
             is not allowed: {reference}. Use a git:: include pinned to a commit sha or an oci:: \
             include pinned to a digest instead"
        );
    }
    if pin == Pin::Mutable && Settings::try_get().is_ok_and(|s| s.paranoid.config()) {
        bail!(
            "paranoid mode binds trust to content, so a config include must be pinned to a \
             commit sha or an OCI digest: {reference}"
        );
    }
    // Per including file, so each one has a file of its own to be keyed by. Safe mode has
    // copies of its own: one that git fetched may come from a repository that only the
    // operator's git credentials can read.
    let fetched_by = match source {
        Source::GitHub(..) => "\nsafe mode",
        Source::Providers(_) => "",
    };
    let key = hash::hash_sha256_to_str(&format!("{}\n{reference}{fetched_by}", parent.display()));
    let cache = dirs::CACHE.join(CACHE_DIR).join(format!("{key}.toml"));
    let age = file::modified_duration(&cache).ok();
    let ttl = ttl();
    debug!("config include {reference}: {pin:?}, cached {age:?} ago, ttl {ttl:?}");
    if !is_due(pin, age, ttl) {
        return Ok((cache.clone(), file::read_to_string(&cache)?));
    }
    // Offline mode makes no network requests: it keeps the cached copy, and
    // a fragment never fetched has none to fall back on.
    if Settings::try_get().is_ok_and(|s| s.offline()) {
        if age.is_none() {
            bail!("config include {reference} is not cached, and mise is offline");
        }
        return Ok((cache.clone(), file::read_to_string(&cache)?));
    }
    file::create_dir_all(cache.parent().unwrap())?;
    // A body is only cached once it is known to load, so a bad edit upstream
    // can never replace a copy that works.
    let fetched = match source {
        Source::GitHub(file, allowance) => match file.fetch(allowance, parent).await {
            // Not the parser's message: it quotes the file, which only the operator's
            // token may be able to read, and the project's author may see this output.
            Ok(body) if check_fragment(&body, parent, reference).is_err() => Err(err!(
                "it is not a valid config include; run mise without safe mode to see why"
            )),
            other => other,
        },
        Source::Providers(checkouts) => Box::pin(fetch(reference, pin, checkouts))
            .await
            .and_then(|body| check_fragment(&body, parent, reference).map(|()| body)),
    };
    let body = match fetched {
        Ok(body) => {
            file::write_atomic(&cache, &body)?;
            body
        }
        // An unreachable or broken remote must not break every prompt: keep
        // the copy that works, and rewrite it so the next attempt waits a
        // full ttl.
        Err(err) if age.is_some() => {
            crate::config::tracked_warn!("using the cached config include {reference}: {err:#}");
            let body = file::read_to_string(&cache)?;
            file::write_atomic(&cache, &body)?;
            body
        }
        Err(err) => return Err(err),
    };
    Ok((cache, body))
}

/// A local include is read from disk on every load: there is nothing to fetch,
/// pin or cache, and an edit takes effect immediately.
fn load_local(parent: &Path, reference: &str) -> Result<(PathBuf, String)> {
    // Paranoid mode binds trust to the including file's hash, which does not
    // cover a file that can change without it.
    if Settings::try_get().is_ok_and(|s| s.paranoid.config()) {
        bail!(
            "paranoid mode binds trust to content, so a local config include is not \
             allowed: {reference}"
        );
    }
    let path = file::replace_path(reference);
    let path = resolve_local(parent, path)?;
    if !path.is_file() {
        bail!("a config include must be a file: {}", path.display());
    }
    let body = file::read_to_string(&path)?;
    check_fragment(&body, parent, reference)?;
    Ok((path, body))
}

/// An absolute path as is, a relative one against the including file's directory.
/// A Windows drive-relative (`C:tools.toml`) or rooted-without-drive (`\\tools.toml`)
/// path counts as relative but makes `join` drop the directory, so it is refused.
fn resolve_local(parent: &Path, path: PathBuf) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path);
    }
    let rooted = path.has_root()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::Prefix(_)));
    if rooted {
        bail!(
            "a local config include must be a relative path or a full absolute path: {}",
            path.display()
        );
    }
    Ok(match parent.parent() {
        Some(dir) => dir.join(path),
        None => path,
    })
}

fn is_local(reference: &str) -> bool {
    !reference.starts_with("git::")
        && !reference.starts_with(OCI_INCLUDE_PREFIX)
        && !reference.starts_with(ZIP_INCLUDE_PREFIX)
}

/// `None` is offline mode, where a cached fragment is always used.
fn ttl() -> Option<Duration> {
    match Settings::try_get() {
        Ok(settings) => settings.fetch_remote_versions_cache(),
        Err(_) => Some(DEFAULT_TTL),
    }
}

fn is_due(pin: Pin, age: Option<Duration>, ttl: Option<Duration>) -> bool {
    match (age, pin, ttl) {
        (None, _, _) => true,
        (Some(_), Pin::Immutable, _) | (Some(_), Pin::Mutable, None) => false,
        (Some(age), Pin::Mutable, Some(ttl)) => age >= ttl,
    }
}

/// The fresh clones of branches and tags that the includes of one config file share, by
/// repository URL and ref. Each is removed when this is dropped.
type Checkouts = HashMap<(String, Option<String>), TaskFileArtifact>;

async fn fetch(reference: &str, pin: Pin, checkouts: &mut Checkouts) -> Result<String> {
    let git = RemoteSource::parse_git(reference);
    // A commit never changes, so every file at one commit, and the task includes from it,
    // share the cached clone that task includes use.
    if pin == Pin::Immutable
        && let Some(git) = git
    {
        return read_cached_git_file(git);
    }
    // The providers' own cache is bypassed for the rest: it is keyed by reference and never
    // refreshed. The artifact is temporary and removed when it is dropped.
    if let Some(git) = &git
        && let Some(checkout) = checkouts.get(&checkout_key(git))
    {
        let path = checkout.path.join(&git.path);
        validate_remote_git_path(&checkout.path, &path)?;
        return read_fragment(&path);
    }
    let providers = TaskFileProvidersBuilder::new().with_cache(false).build();
    let Some(provider) = providers.get_provider(reference) else {
        bail!("unsupported config include: {reference}");
    };
    let artifact = provider.get_local_artifact(reference).await?;
    let Some(git) = git else {
        // An oci:: or zip:: include is a directory that holds the fragment.
        return read_fragment(&artifact.path.join(FRAGMENT_FILE));
    };
    if let Some(root) = artifact.cleanup_path() {
        checkouts.insert(checkout_key(&git), artifact.with_path(root.to_path_buf()));
    }
    read_fragment(&artifact.path)
}

fn checkout_key(git: &RemoteGitSource) -> (String, Option<String>) {
    (git.url.clone(), git.git_ref.clone())
}

fn read_fragment(path: &Path) -> Result<String> {
    if path.symlink_metadata()?.file_type().is_symlink() {
        bail!(
            "a config include must be a regular file: {}",
            path.display()
        );
    }
    file::read_to_string(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pin {
    /// A commit sha or digest: the content can never change.
    Immutable,
    /// A branch, tag or default branch: the content can move.
    Mutable,
}

fn classify(reference: &str) -> Result<Pin> {
    let pin = if is_pinned(reference) {
        Pin::Immutable
    } else {
        Pin::Mutable
    };
    if reference.starts_with(OCI_INCLUDE_PREFIX) || reference.starts_with(ZIP_INCLUDE_PREFIX) {
        return Ok(pin);
    }
    if let Some(git) = RemoteSource::parse_git(reference) {
        if !git.path.ends_with(".toml") {
            bail!("a git:: config include must point at a .toml file: {reference}");
        }
        return Ok(pin);
    }
    bail!("a config include must be a git:: URL, an oci:: reference or a zip:: URL: {reference}")
}

/// Whether a remote reference names content that never changes: a `git::` URL with a full
/// commit sha or an `oci::` reference with a digest. Paranoid mode holds config includes and
/// the remote task files and task includes of project config to this one rule.
pub(crate) fn is_pinned(reference: &str) -> bool {
    if let Some(oci) = reference.strip_prefix(OCI_INCLUDE_PREFIX) {
        return oci
            .rsplit_once("@sha256:")
            .is_some_and(|(_, digest)| is_hex(digest, &[64]));
    }
    // any other URL, a zip:: one included, names no content: only what serves it pins it
    RemoteSource::parse_git(reference)
        .and_then(|git| git.git_ref)
        .is_some_and(|r| is_hex(&r, &[40, 64]))
}

fn is_hex(s: &str, lens: &[usize]) -> bool {
    lens.contains(&s.len()) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn safe_mode_fetches_a_pinned_github_file_only() {
        let parse = |url: &str| GitHubFile::parse(url);
        // a repository names its commits with SHA-1 or with SHA-256
        for commit in [SHA, DIGEST] {
            assert_eq!(
                parse(&format!(
                    "git::https://github.com/org/repo.git//base/mise.toml?ref={commit}"
                )),
                Some(GitHubFile {
                    repo: "org/repo".into(),
                    commit: commit.into(),
                    path: "base/mise.toml".into(),
                })
            );
        }
        for reference in [
            "git::https://github.com/org/repo.git//mise.toml".to_string(),
            "git::https://github.com/org/repo.git//mise.toml?ref=main".to_string(),
            "git::https://github.com/org/repo.git//mise.toml?ref=0123abc".to_string(),
            // the length of neither
            format!("git::https://github.com/org/repo.git//mise.toml?ref={SHA}01234567"),
            format!("git::https://github.com/org/repo.git//tasks?ref={SHA}"),
            format!("git::ssh://git@github.com/org/repo.git//mise.toml?ref={SHA}"),
            format!("git::http://github.com/org/repo.git//mise.toml?ref={SHA}"),
            format!("git::https://user:pw@github.com/org/repo.git//mise.toml?ref={SHA}"),
            format!("git::https://github.com:8443/org/repo.git//mise.toml?ref={SHA}"),
            format!("git::https://github.com.example.com/org/repo.git//mise.toml?ref={SHA}"),
            format!("git::https://gitlab.com/org/repo.git//mise.toml?ref={SHA}"),
            format!("git::https://github.com/org/sub/repo.git//mise.toml?ref={SHA}"),
            format!("git::https://github.com/org/...git//mise.toml?ref={SHA}"),
            format!("git::https://github.com/org/a%2fb.git//mise.toml?ref={SHA}"),
            format!("oci::ghcr.io/org/base@sha256:{DIGEST}"),
            "zip::https://github.com/org/repo/base.zip".to_string(),
        ] {
            assert_eq!(parse(&reference), None, "{reference}");
        }
    }

    #[test]
    fn safe_mode_never_reads_a_templated_include() {
        let parent = std::env::temp_dir().join("mise.toml");
        for reference in [
            "{{ config_root }}/shared.toml",
            "{{ env.SHARED | default(value='shared.toml') }}",
            "shared{% if true %}.toml{% endif %}",
            "shared.toml{# comment #}",
        ] {
            assert_eq!(SafeInclude::of(&parent, reference), None, "{reference}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_local_include_on_a_network_share_is_skipped() {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // no such server: following one of these links would fail, and take seconds
        let share = r"\\mise-test.invalid\share";
        if symlink_file(format!(r"{share}\a.toml"), root.join("file.toml")).is_err() {
            return; // this account may not create symlinks
        }
        symlink_dir(share, root.join("dir")).unwrap();
        for path in [
            "file.toml",
            "dir/a.toml",
            "//mise-test.invalid/share/a.toml",
        ] {
            assert_eq!(
                SafeInclude::of(&root.join("mise.toml"), path),
                None,
                "{path}"
            );
        }
        // `hook-env` tries a skipped one again, and reads it once it is a file of the project
        let link = root.join("file.toml");
        assert!(skipped_files().contains(&link));
        assert!(!is_readable_now(&link));
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, "").unwrap();
        assert!(is_readable_now(&link));
    }

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn a_sha_or_digest_is_immutable() {
        let git = format!("git::https://github.com/org/repo.git//base/mise.toml?ref={SHA}");
        assert_eq!(classify(&git).unwrap(), Pin::Immutable);
        let ssh = format!("git::ssh://git@github.com/org/repo.git//mise.toml?ref={SHA}");
        assert_eq!(classify(&ssh).unwrap(), Pin::Immutable);
        let oci = format!("oci::ghcr.io/org/base@sha256:{DIGEST}");
        assert_eq!(classify(&oci).unwrap(), Pin::Immutable);
        let tagged = format!("oci::ghcr.io/org/base:1.0@sha256:{DIGEST}");
        assert_eq!(classify(&tagged).unwrap(), Pin::Immutable);
    }

    #[test]
    fn a_branch_tag_or_missing_ref_is_mutable() {
        for reference in [
            "git::https://github.com/org/repo.git//mise.toml?ref=main".to_string(),
            "git::https://github.com/org/repo.git//mise.toml?ref=v1.0.0".to_string(),
            "git::https://github.com/org/repo.git//mise.toml".to_string(),
            // an abbreviated sha can become ambiguous, so it is not a pin
            "git::https://github.com/org/repo.git//mise.toml?ref=0123abc".to_string(),
            "oci::ghcr.io/org/base:1.0".to_string(),
            "oci::ghcr.io/org/base".to_string(),
            "oci::ghcr.io/org/base@sha256:abc".to_string(),
        ] {
            assert_eq!(classify(&reference).unwrap(), Pin::Mutable, "{reference}");
        }
    }

    #[test]
    fn a_task_source_is_pinned_by_a_sha_or_digest_only() {
        // unlike a config include, a task source need not be a .toml file
        let git = format!("git::https://github.com/org/repo.git//tasks?ref={SHA}");
        assert!(is_pinned(&git));
        let oci = format!("oci::ghcr.io/org/tasks@sha256:{DIGEST}");
        assert!(is_pinned(&oci));
        for source in [
            "git::https://github.com/org/repo.git//tasks?ref=main",
            "git::https://github.com/org/repo.git//tasks",
            "oci::ghcr.io/org/tasks:1.0",
            "zip::https://example.com/tasks.zip",
            "https://example.com/build.sh",
        ] {
            assert!(!is_pinned(source), "{source}");
        }
    }

    #[test]
    fn rejects_other_sources_and_directories() {
        assert!(classify("https://example.com/mise.toml").is_err());
        assert!(classify("./local.toml").is_err());
        assert!(is_local("./local.toml"));
        assert!(!is_local("git::https://github.com/org/repo.git//mise.toml"));
        let dir = format!("git::https://github.com/org/repo.git//base?ref={SHA}");
        assert!(classify(&dir).is_err());
    }

    #[test]
    fn a_local_include_resolves_against_the_including_file() {
        // absolute on every platform, unlike a bare `/work`
        let dir = std::env::temp_dir();
        let parent = dir.join("mise.toml");
        assert_eq!(
            resolve_local(&parent, "shared/a.toml".into()).unwrap(),
            dir.join("shared/a.toml")
        );
        let absolute = dir.join("etc").join("a.toml");
        assert_eq!(resolve_local(&parent, absolute.clone()).unwrap(), absolute);
    }

    #[test]
    fn refresh_policy() {
        let hour = Some(Duration::from_secs(3600));
        let young = Some(Duration::from_secs(10));
        let old = Some(Duration::from_secs(7200));
        // nothing cached yet
        assert!(is_due(Pin::Immutable, None, hour));
        assert!(is_due(Pin::Mutable, None, None));
        // a pin is never refreshed
        assert!(!is_due(Pin::Immutable, old, hour));
        // a mutable reference is refreshed once older than the ttl
        assert!(!is_due(Pin::Mutable, young, hour));
        assert!(is_due(Pin::Mutable, old, hour));
        // offline mode keeps whatever is cached
        assert!(!is_due(Pin::Mutable, old, None));
    }
}
