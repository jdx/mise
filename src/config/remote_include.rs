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

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, WrapErr, bail};

use crate::config::config_file::ConfigFile;
use crate::config::config_file::mise_toml::MiseToml;
use crate::config::tasks::trust::record_safe_mode_skip;
use crate::config::{Settings, SettingsExt, is_global_config};
use crate::file;
use crate::remote_source::RemoteSource;
use crate::task::task_file_providers::{
    OCI_INCLUDE_PREFIX, TaskFileProvidersBuilder, ZIP_INCLUDE_PREFIX,
};
use crate::{dirs, hash};

const FRAGMENT_FILE: &str = "mise.toml";
const DEFAULT_TTL: Duration = Duration::from_secs(60 * 60);

/// `cf` with everything it includes merged in, or `cf` itself when it includes
/// nothing. A fragment never becomes a config file of its own: it is part of
/// the file that includes it, so trust, paths and the lockfile are that file's.
/// `cwd` is the directory whose config `cf` is loaded for, `None` for the current one.
pub async fn apply(cf: Arc<dyn ConfigFile>, cwd: Option<&Path>) -> Result<Arc<dyn ConfigFile>> {
    // Safe mode loads untrusted project config without a trust prompt, and
    // fetching a URL is not something such a config gets to do. Checked before
    // the references are rendered, since a template is code an untrusted
    // config must not get to run either.
    if Settings::safe_mode() && !is_global_config(cf.get_path()) {
        // What the fragment declares is unknown, so `mise lock` and `mise prune` must not
        // remove a tool for being undeclared.
        if let Some(include) = cf.unrendered_includes().first() {
            record_safe_mode_skip(|| {
                format!(
                    "the config include `{include}` of {}",
                    file::display_path(cf.get_path())
                )
            });
        }
        return Ok(cf);
    }
    let references = cf.remote_includes(cwd)?;
    if references.is_empty() {
        return Ok(cf);
    }
    let mut fragments = Vec::with_capacity(references.len());
    for reference in references {
        let fragment = load(cf.get_path(), &reference)
            .await
            .wrap_err_with(|| format!("failed to load config include {reference}"))?;
        fragments.push(fragment);
    }
    cf.with_remote_fragments(fragments)
        .wrap_err("invalid config include")
        .map(|merged| merged.unwrap_or(cf))
}

/// The cached copy of a fragment, refreshed first when it is due.
async fn load(parent: &Path, reference: &str) -> Result<(PathBuf, String)> {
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
    // per including file, so each one has a file of its own to be keyed by
    let key = hash::hash_sha256_to_str(&format!("{}\n{reference}", parent.display()));
    let cache = dirs::CACHE
        .join("config-includes")
        .join(format!("{key}.toml"));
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
    let fetched = match fetch(reference).await {
        Ok(body) => MiseToml::parse_remote_fragment(&body, parent, None)
            .map(|_| body)
            .wrap_err_with(|| format!("invalid config include {reference}")),
        Err(err) => Err(err),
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
    MiseToml::parse_remote_fragment(&body, parent, None)
        .wrap_err_with(|| format!("invalid config include {reference}"))?;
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

async fn fetch(reference: &str) -> Result<String> {
    // The providers' own cache is bypassed: it is keyed by reference and never
    // refreshed. The artifact is temporary and removed when it is dropped.
    let providers = TaskFileProvidersBuilder::new().with_cache(false).build();
    let Some(provider) = providers.get_provider(reference) else {
        bail!("unsupported config include: {reference}");
    };
    let artifact = provider.get_local_artifact(reference).await?;
    let path =
        if reference.starts_with(OCI_INCLUDE_PREFIX) || reference.starts_with(ZIP_INCLUDE_PREFIX) {
            artifact.path.join(FRAGMENT_FILE)
        } else {
            artifact.path.clone()
        };
    read_fragment(&path)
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
