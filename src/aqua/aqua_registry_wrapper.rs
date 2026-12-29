use crate::config::{Settings, SettingsExt};
use crate::http::{Client, ClientKind, HTTP};
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::{dirs, duration};
use aqua_registry::{AquaRegistryError, CompiledRegistry, ParsedRegistry, RegistryCache};
use jdx_err::Result;
use mise_util::network;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock as Lazy};
use std::time::Duration;
use tokio::sync::{Mutex, OnceCell};
use url::Url;

static AQUA_REGISTRY_PATH: Lazy<PathBuf> = Lazy::new(|| dirs::CACHE.join("aqua-registry"));
static AQUA_DEFAULT_REGISTRY_URL: &str = "https://github.com/aquaproj/aqua-registry";
pub(crate) const DEFAULT_AQUA_REGISTRY_CACHE_TTL: duration::Duration = duration::WEEKLY;

pub(crate) static AQUA_REGISTRY: Lazy<AquaRegistry> = Lazy::new(AquaRegistry::from_settings);

#[derive(Debug)]
pub(crate) struct AquaRegistry {
    registries: Vec<RegistrySource>,
}

impl AquaRegistry {
    fn from_settings() -> Self {
        let path = AQUA_REGISTRY_PATH.clone();
        let settings = Settings::get();
        let registry_urls = configured_registry_urls(&settings);

        Self::new(
            path,
            registry_urls,
            settings.aqua.baked_registry,
            settings.prefer_offline(),
            settings.aqua_registry_cache_ttl(),
            settings.registry_floating,
        )
    }

    fn new(
        cache_dir: PathBuf,
        registry_urls: Vec<String>,
        use_baked_registry: bool,
        prefer_offline: bool,
        source_cache_ttl: duration::Duration,
        fallback_official_registry_errors: bool,
    ) -> Self {
        let cache = RegistryCache::new(cache_dir);
        let mut registries = registry_urls
            .into_iter()
            .map(|registry_url| {
                let fallback_on_error =
                    fallback_official_registry_errors && is_official_aqua_registry(&registry_url);
                RegistrySource::Downloaded(DownloadedRegistry::new(
                    registry_url,
                    cache.clone(),
                    prefer_offline,
                    source_cache_ttl,
                    fallback_on_error,
                ))
            })
            .collect::<Vec<_>>();
        if use_baked_registry {
            registries.push(RegistrySource::Baked);
        }
        Self { registries }
    }
}

#[derive(Debug)]
enum RegistrySource {
    Downloaded(DownloadedRegistry),
    Baked,
}

impl RegistrySource {
    async fn package(&self, package_id: &str) -> aqua_registry::Result<Option<AquaPackage>> {
        match self {
            Self::Downloaded(registry) => match registry.package(package_id).await {
                Ok(package) => Ok(Some(package)),
                Err(AquaRegistryError::PackageNotFound(_)) => Ok(None),
                Err(err) if registry.fallback_on_error => {
                    warn_once!(
                        "failed to load floating aqua registry {}, using baked-in fallback: {err}",
                        shown(&registry.registry_url)
                    );
                    Ok(None)
                }
                Err(err) => Err(err),
            },
            Self::Baked => super::standard_registry::package(package_id).transpose(),
        }
    }

    fn description(&self) -> String {
        match self {
            Self::Downloaded(registry) => shown(&registry.registry_url),
            Self::Baked => "baked-in aqua registry".to_string(),
        }
    }
}

fn configured_registry_urls(settings: &Settings) -> Vec<String> {
    let mut registries = if let Some(registries) = settings.aqua.registries.clone() {
        registries
    } else if settings.aqua.baked_registry {
        Vec::new()
    } else {
        vec![AQUA_DEFAULT_REGISTRY_URL.into()]
    };
    if settings.registry_floating
        && !registries
            .iter()
            .any(|registry| is_official_aqua_registry(registry))
    {
        registries.push(AQUA_DEFAULT_REGISTRY_URL.into());
    }
    registries
}

/// Whether mise searches the official aqua registry, built in or downloaded,
/// and no other. A custom registry is searched first and may define a package
/// ID differently: another repository, or other version filters. With no
/// registry at all, no package resolves.
pub(crate) fn searches_only_official_registries(settings: &Settings) -> bool {
    let registries = configured_registry_urls(settings);
    (settings.aqua.baked_registry || !registries.is_empty())
        && registries
            .iter()
            .all(|registry| is_official_aqua_registry(registry))
}

fn is_official_aqua_registry(registry_url: &str) -> bool {
    github_repo_slug(registry_url)
        .is_some_and(|(owner, repo)| owner == "aquaproj" && repo == "aqua-registry")
}

#[derive(Debug)]
struct DownloadedRegistry {
    registry_url: String,
    prefer_offline: bool,
    source_cache_ttl: duration::Duration,
    fallback_on_error: bool,
    cache: RegistryCache,
    registry: OnceCell<std::result::Result<Arc<ActiveRegistry>, String>>,
}

impl DownloadedRegistry {
    fn new(
        registry_url: String,
        cache: RegistryCache,
        prefer_offline: bool,
        source_cache_ttl: duration::Duration,
        fallback_on_error: bool,
    ) -> Self {
        Self {
            registry_url,
            prefer_offline,
            source_cache_ttl,
            fallback_on_error,
            cache,
            registry: OnceCell::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum SourceOrigin {
    /// A `file://` registry, which is read in place.
    File,
    Cache,
    /// Not cached yet.
    Download,
}

#[derive(Debug)]
enum ActiveRegistry {
    Compiled(CompiledRegistry),
    Parsed(Arc<ParsedRegistry>),
}

impl ActiveRegistry {
    fn package(&self, package_id: &str) -> aqua_registry::Result<AquaPackage> {
        match self {
            Self::Compiled(registry) => registry.package(package_id),
            Self::Parsed(registry) => registry.package(package_id),
        }
    }
}

impl AquaRegistry {
    pub(crate) async fn package(&self, id: &str) -> Result<AquaPackage> {
        static CACHE: Lazy<Mutex<HashMap<String, AquaPackage>>> =
            Lazy::new(|| Mutex::new(HashMap::new()));

        if let Some(pkg) = CACHE.lock().await.get(id) {
            return Ok(pkg.clone());
        }

        let mut pkg = self.fetch_package(id).await?;
        pkg.setup_version_filter()?;
        CACHE.lock().await.insert(id.to_string(), pkg.clone());
        Ok(pkg)
    }

    async fn fetch_package(&self, package_id: &str) -> aqua_registry::Result<AquaPackage> {
        for registry in &self.registries {
            if let Some(package) = registry.package(package_id).await? {
                log::trace!(
                    "reading aqua package for {package_id} from {}",
                    registry.description()
                );
                return Ok(package);
            }
        }

        Err(AquaRegistryError::RegistryNotAvailable(format!(
            "no aqua-registry found for {package_id}"
        )))
    }
}

impl DownloadedRegistry {
    async fn package(&self, package_id: &str) -> aqua_registry::Result<AquaPackage> {
        let registry = self.registry().await?;
        registry.package(package_id)
    }

    async fn registry(&self) -> aqua_registry::Result<Arc<ActiveRegistry>> {
        let registry = self
            .registry
            .get_or_init(|| async { self.load_registry().await.map_err(|err| err.to_string()) })
            .await;
        registry
            .clone()
            .map_err(AquaRegistryError::RegistryNotAvailable)
    }

    async fn load_registry(&self) -> aqua_registry::Result<Arc<ActiveRegistry>> {
        let registry_url = self.registry_url.as_str();
        let (source, origin) = self.registry_source(registry_url).await?;
        let downloaded = origin == SourceOrigin::Download;
        match self.activate(source, downloaded).await {
            // A broken copy that an earlier mise cached would otherwise be read
            // for good under prefer-offline. Download over it: deleting it could
            // take away a good copy another process has just written.
            Err(err) if origin == SourceOrigin::Cache => match self.download(registry_url).await {
                Ok(source) => self.activate(source, true).await,
                Err(download_err) => {
                    log::debug!("{download_err}");
                    Err(err)
                }
            },
            result => result,
        }
    }

    /// Compiles or parses `source`, and caches it if it was just downloaded.
    async fn activate(
        &self,
        source: String,
        downloaded: bool,
    ) -> aqua_registry::Result<Arc<ActiveRegistry>> {
        let registry_url = self.registry_url.as_str();
        let source_hash = RegistryCache::source_hash(&source);

        if let Some(registry) = self
            .load_compiled_registry(registry_url, &source_hash)
            .await
        {
            if downloaded {
                self.cache.write_source(registry_url, &source)?;
            }
            spawn_stale_compiled_prune(
                self.cache.clone(),
                registry_url.to_string(),
                source_hash.clone(),
            );
            return Ok(Arc::new(ActiveRegistry::Compiled(registry)));
        }

        // Cache a download only once it has parsed: prefer-offline would go on
        // reading a broken copy.
        let unsaved = downloaded.then(|| source.clone());
        let registry = parse_registry_source(registry_url.to_string(), source).await?;
        if let Some(source) = unsaved {
            self.cache.write_source(registry_url, &source)?;
        }
        spawn_compiled_registry_cache_writer(
            registry_url.to_string(),
            self.cache.clone(),
            source_hash,
            Arc::clone(&registry),
        );
        Ok(Arc::new(ActiveRegistry::Parsed(registry)))
    }

    async fn load_compiled_registry(
        &self,
        registry_url: &str,
        source_hash: &str,
    ) -> Option<CompiledRegistry> {
        let cache = self.cache.clone();
        let registry_url = registry_url.to_string();
        let cache_registry_url = registry_url.clone();
        let cache_source_hash = source_hash.to_string();
        match tokio::task::spawn_blocking(move || {
            cache.load_compiled(&cache_registry_url, &cache_source_hash)
        })
        .await
        {
            Ok(Ok(registry)) => Some(registry),
            Ok(Err(err)) => {
                log::debug!(
                    "compiled aqua registry cache miss for {}: {err}",
                    shown(&registry_url)
                );
                None
            }
            Err(err) => {
                warn!(
                    "failed to load compiled aqua registry cache for {}: {err}",
                    shown(&registry_url)
                );
                None
            }
        }
    }

    /// The registry's YAML and where it came from.
    async fn registry_source(
        &self,
        registry_url: &str,
    ) -> aqua_registry::Result<(String, SourceOrigin)> {
        if Url::parse(registry_url).is_ok_and(|url| url.scheme() == "file") {
            let source = download_registry_source(registry_url, &HTTP).await?;
            return Ok((source, SourceOrigin::File));
        }

        if let Some(source) = self
            .cache
            .read_fresh_source(registry_url, self.source_cache_ttl)?
        {
            return Ok((source, SourceOrigin::Cache));
        }

        // prefer-offline takes a cached copy however old it is. With none there is
        // nothing to prefer, and an install may depend on it (`mise exec` runs in
        // this mode). The HTTP client is what refuses the download under `offline`.
        if self.prefer_offline
            && let Some(source) = self.cache.read_source(registry_url)?
        {
            trace!("using cached aqua registry source due to prefer-offline mode");
            return Ok((source, SourceOrigin::Cache));
        }

        let source = self.download(registry_url).await?;
        Ok((source, SourceOrigin::Download))
    }

    async fn download(&self, registry_url: &str) -> aqua_registry::Result<String> {
        // A prefer-offline command gives up after a few seconds on a server that
        // is not answering, but lets a slow download that is still arriving
        // finish: the limit is on each wait, not on the whole transfer.
        let settings = Settings::get();
        let short;
        let client: &Client =
            if self.prefer_offline && network::bound_remote_version_lookups(&settings) {
                let timeout = network::http_timeout(&settings).min(Duration::from_secs(3));
                short = Client::new(timeout, ClientKind::Http)
                    .map_err(|err| AquaRegistryError::RegistryNotAvailable(format!("{err:#}")))?;
                &short
            } else {
                &HTTP
            };
        let pr = MultiProgressReport::get().add("aqua registry");
        let source = download_registry_source(registry_url, client).await;
        match &source {
            Ok(_) => pr.finish(),
            Err(_) => pr.abandon(),
        }
        source
    }
}

async fn download_registry_source(
    registry_url: &str,
    client: &Client,
) -> aqua_registry::Result<String> {
    let mut errors = Vec::new();
    // A server that did not answer one request is not asked for the next.
    let mut unanswered = false;

    for url in registry_source_urls(registry_url)? {
        match download_registry_url(&url, client, &mut unanswered).await {
            Ok(source) => return Ok(source),
            Err(err) => errors.push(err.to_string()),
        }
        if unanswered {
            break;
        }
    }

    Err(AquaRegistryError::RegistryNotAvailable(format!(
        "failed to download aqua registry from {}: {}",
        shown(registry_url),
        errors.join("; ")
    )))
}

async fn download_registry_url(
    url: &str,
    client: &Client,
    unanswered: &mut bool,
) -> aqua_registry::Result<String> {
    let parsed = Url::parse(url).map_err(|err| {
        AquaRegistryError::RegistryNotAvailable(format!(
            "invalid aqua registry URL {}: {err}",
            shown(url)
        ))
    })?;

    if parsed.scheme() == "file" {
        let path = parsed.to_file_path().map_err(|_| {
            AquaRegistryError::RegistryNotAvailable(format!(
                "invalid aqua registry URL {}",
                shown(url)
            ))
        })?;
        let path_display = path.display().to_string();
        return tokio::task::spawn_blocking(move || {
            // A registry file a project config names needs trust of its own in
            // paranoid mode: the hash of that config does not cover it.
            if Settings::try_get().is_ok_and(|settings| settings.paranoid.config())
                && crate::config::settings::local_aqua_registry_needs_trust(&path)
                && path.is_file()
            {
                crate::config::config_file::trust_check(&path).map_err(|err| {
                    AquaRegistryError::RegistryNotAvailable(format!(
                        "aqua registry source {path_display} is not trusted, run `mise trust {path_display}`: {err}"
                    ))
                })?;
            }
            std::fs::read_to_string(&path).map_err(|err| {
                AquaRegistryError::RegistryNotAvailable(format!(
                    "failed to read aqua registry source {path_display}: {err}"
                ))
            })
        })
        .await
        .map_err(|err| {
            AquaRegistryError::RegistryNotAvailable(format!(
                "failed to read aqua registry source on blocking worker: {err}"
            ))
        })?;
    }

    client.get_text(parsed).await.map_err(|err| {
        *unanswered = crate::http::is_unreachable(&err);
        AquaRegistryError::RegistryNotAvailable(format!(
            "failed to download aqua registry source {}: {err}",
            shown(url)
        ))
    })
}

/// A GitHub-hosted registry's file on its default branch, from
/// raw.githubusercontent.com rather than the contents API: that API allows 60
/// requests an hour without a token. A private repository's file is served
/// there too, with the user's token, which mise sends to this host.
fn github_registry_file_url(owner: &str, repo: &str, file_name: &str) -> String {
    format!("https://raw.githubusercontent.com/{owner}/{repo}/HEAD/{file_name}")
}

/// The URLs that may hold the registry's YAML, in the order to try them.
fn registry_source_urls(registry_url: &str) -> aqua_registry::Result<Vec<String>> {
    const FILE_NAMES: [&str; 2] = ["registry.yaml", "registry.yml"];
    if let Some((owner, repo)) = github_repo_slug(registry_url) {
        return Ok(FILE_NAMES
            .map(|file_name| github_registry_file_url(&owner, &repo, file_name))
            .to_vec());
    }

    let mut urls = Vec::new();
    for file_name in FILE_NAMES {
        urls.push(registry_file_url(registry_url, file_name)?.to_string());
    }
    // A URL that names a YAML file comes first, so that a request below it that
    // gets no answer cannot keep it from being tried.
    let names_a_file = Url::parse(registry_url)
        .is_ok_and(|url| url.path().ends_with(".yaml") || url.path().ends_with(".yml"));
    let direct = if names_a_file { 0 } else { urls.len() };
    urls.insert(direct, registry_url.to_string());
    Ok(urls)
}

fn registry_file_url(registry_url: &str, file_name: &str) -> aqua_registry::Result<Url> {
    let mut url = Url::parse(registry_url).map_err(|err| {
        AquaRegistryError::RegistryNotAvailable(format!(
            "invalid aqua registry URL {}: {err}",
            shown(registry_url)
        ))
    })?;
    let path = url.path().trim_end_matches('/');
    url.set_path(&format!("{path}/{file_name}"));
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

async fn parse_registry_source(
    registry_url: String,
    source: String,
) -> aqua_registry::Result<Arc<ParsedRegistry>> {
    tokio::task::spawn_blocking(move || {
        info!("parsing aqua registry from {}", shown(&registry_url));
        measure!("aqua_registry::parse_yaml", {
            ParsedRegistry::parse_yaml(&source).map(Arc::new)
        })
    })
    .await
    .map_err(|err| {
        AquaRegistryError::RegistryNotAvailable(format!(
            "failed to parse aqua registry on blocking worker: {err}"
        ))
    })?
}

fn spawn_stale_compiled_prune(cache: RegistryCache, registry_url: String, source_hash: String) {
    tokio::task::spawn_blocking(move || {
        cache.prune_stale_compiled(&registry_url, &source_hash);
    });
}

fn spawn_compiled_registry_cache_writer(
    registry_url: String,
    cache: RegistryCache,
    source_hash: String,
    registry: Arc<ParsedRegistry>,
) {
    tokio::task::spawn_blocking(move || {
        if cache.load_compiled(&registry_url, &source_hash).is_ok() {
            cache.prune_stale_compiled(&registry_url, &source_hash);
            return;
        }

        info!(
            "writing compiled aqua registry cache for {}",
            shown(&registry_url)
        );
        if let Err(err) = measure!("aqua_registry::write_compiled_cache", {
            cache
                .write_compiled(&registry_url, &source_hash, registry.as_ref())
                .map(|_| ())
        }) {
            warn!(
                "failed to write compiled aqua registry cache for {}: {err}",
                shown(&registry_url)
            );
        }
    });
}

/// A registry URL as log lines and error messages show it. A private registry
/// can authenticate with userinfo or a query token (`?token=`), and these
/// messages reach the final error report as well as the log, so the userinfo is
/// removed and the query replaced by a digest that still tells two registries
/// apart. The URL itself is kept for requests and cache keys.
fn shown(registry_url: &str) -> String {
    crate::install_layout::resolver::redact_credentials(registry_url)
}

fn github_repo_slug(registry_url: &str) -> Option<(String, String)> {
    let url = Url::parse(registry_url).ok()?;
    if url.scheme() != "https"
        || url.host_str()? != "github.com"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }

    let mut segments = url.path_segments()?;
    let owner = segments.next()?;
    let repo = segments.next()?.trim_end_matches(".git");
    if owner.is_empty() || repo.is_empty() || segments.any(|segment| !segment.is_empty()) {
        return None;
    }

    Some((owner.to_string(), repo.to_string()))
}

struct AquaSuggestionsCache {
    name_to_entries: HashMap<&'static str, Vec<AquaSearchEntry>>,
    names: Vec<&'static str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AquaSearchEntry {
    pub id: &'static str,
    backend_override: Option<&'static str>,
}

impl AquaSearchEntry {
    pub fn name(&self) -> &'static str {
        self.id.rsplit_once('/').map_or(self.id, |(_, name)| name)
    }

    pub fn backend(&self) -> String {
        self.backend_override
            .map(str::to_string)
            .unwrap_or_else(|| format!("aqua:{}", self.id))
    }

    pub fn backend_matches(&self, query: &str) -> bool {
        query.strip_prefix("aqua:") == Some(self.id)
            || self.backend_override.is_some_and(|b| b == query)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct AquaSuggestion {
    pub name: String,
    pub backend: String,
}

pub fn aqua_search_entries() -> impl Iterator<Item = AquaSearchEntry> {
    super::standard_registry::search_entries().map(|(id, backend_override)| AquaSearchEntry {
        id,
        backend_override,
    })
}

static AQUA_SUGGESTIONS_CACHE: Lazy<AquaSuggestionsCache> = Lazy::new(|| {
    let mut name_to_entries: HashMap<&'static str, Vec<AquaSearchEntry>> = HashMap::new();
    for entry in aqua_search_entries() {
        name_to_entries.entry(entry.name()).or_default().push(entry);
    }
    let names = name_to_entries.keys().copied().collect();
    AquaSuggestionsCache {
        name_to_entries,
        names,
    }
});

/// Search Aqua packages by tool name, returning runnable mise backend suggestions.
pub(crate) fn aqua_suggest(query: &str) -> Vec<AquaSuggestion> {
    let cache = &*AQUA_SUGGESTIONS_CACHE;

    // Use a higher threshold (0.8) to avoid noisy suggestions
    let similar_names = xx::suggest::similar_n_with_threshold(query, &cache.names, 5, 0.8);

    let mut results = Vec::new();
    for matched_name in &similar_names {
        if let Some(entries) = cache.name_to_entries.get(matched_name.as_str()) {
            for entry in entries {
                let backend = entry.backend();
                // Distinct aqua packages can translate to the same backend
                // (e.g. crates.io/eza and eza-community/eza both to cargo:eza)
                if results
                    .iter()
                    .any(|suggestion: &AquaSuggestion| suggestion.backend == backend)
                {
                    continue;
                }
                results.push(AquaSuggestion {
                    name: matched_name.clone(),
                    backend,
                });
                if results.len() >= 5 {
                    return results;
                }
            }
        }
    }
    results
}

// Re-export types and static for compatibility
pub(crate) use aqua_registry::{
    AquaChecksum, AquaChecksumType, AquaCosign, AquaGithubArtifactAttestations, AquaMinisign,
    AquaMinisignType, AquaPackage, AquaPackageType,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    /// A private registry's credentials, in its userinfo or its query, stay
    /// out of the messages that name it.
    #[tokio::test]
    async fn registry_download_error_hides_credentials() {
        let url = "http://user:pa55word@127.0.0.1:1/registry.yaml?token=s3cret";
        let err = download_registry_source(url, &HTTP)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("127.0.0.1:1/registry.yaml"), "{err}");
        assert!(!err.contains("pa55word"), "{err}");
        assert!(!err.contains("s3cret"), "{err}");
        assert!(!shown(url).contains("s3cret"));
    }

    #[test]
    fn github_slug_only_handles_https_repo_urls() {
        assert_eq!(
            github_repo_slug("https://github.com/aquaproj/aqua-registry"),
            Some(("aquaproj".to_string(), "aqua-registry".to_string()))
        );
        assert_eq!(
            github_repo_slug("https://github.com/aquaproj/aqua-registry.git"),
            Some(("aquaproj".to_string(), "aqua-registry".to_string()))
        );
        assert_eq!(
            github_repo_slug("https://github.com/aquaproj/aqua-registry/"),
            Some(("aquaproj".to_string(), "aqua-registry".to_string()))
        );
        assert_eq!(
            github_repo_slug("http://github.com/aqua/aqua-registry"),
            None
        );
        assert_eq!(
            github_repo_slug("https://api.github.com/repos/aquaproj/aqua-registry"),
            None
        );
        assert_eq!(
            github_repo_slug("git@github.com:aquaproj/aqua-registry.git"),
            None
        );
        assert_eq!(
            github_repo_slug("https://github.com/aquaproj/aqua-registry?ref=main"),
            None
        );
    }

    #[test]
    fn github_registry_files_come_from_raw_githubusercontent() {
        assert_eq!(
            github_registry_file_url("aquaproj", "aqua-registry", "registry.yaml"),
            "https://raw.githubusercontent.com/aquaproj/aqua-registry/HEAD/registry.yaml"
        );
    }

    #[test]
    fn registry_file_url_appends_registry_file_name() {
        assert_eq!(
            registry_file_url("https://example.com/aqua-registry/", "registry.yml")
                .unwrap()
                .as_str(),
            "https://example.com/aqua-registry/registry.yml"
        );
        assert_eq!(
            registry_file_url(
                "https://example.com/aqua-registry?ref=main",
                "registry.yaml"
            )
            .unwrap()
            .as_str(),
            "https://example.com/aqua-registry/registry.yaml"
        );
    }

    #[test]
    fn compiled_registry_cache_is_scoped_by_registry_url() {
        let cache = RegistryCache::new("/cache");
        let first = cache.compiled_dir("https://example.com/one", "source");
        let second = cache.compiled_dir("https://example.com/two", "source");

        assert_ne!(first.parent(), second.parent());
        assert_eq!(
            first.file_name().and_then(|name| name.to_str()),
            Some("source")
        );
    }

    #[test]
    fn registries_setting_becomes_registry_urls() {
        let mut settings = Settings::default();
        settings.aqua.baked_registry = true;
        settings.aqua.registries = Some(vec![
            "https://example.com/first".to_string(),
            "https://example.com/second".to_string(),
        ]);

        assert_eq!(
            configured_registry_urls(&settings),
            vec![
                "https://example.com/first".to_string(),
                "https://example.com/second".to_string()
            ]
        );
    }

    #[test]
    fn only_official_registries_unless_a_custom_one_is_configured() {
        let mut settings = Settings::default();
        assert!(searches_only_official_registries(&settings));
        settings.aqua.baked_registry = false;
        assert!(searches_only_official_registries(&settings));
        settings.registry_floating = true;
        assert!(searches_only_official_registries(&settings));
        settings.aqua.registries = Some(vec!["https://example.com/custom".into()]);
        assert!(!searches_only_official_registries(&settings));

        let mut settings = Settings::default();
        settings.aqua.baked_registry = false;
        settings.aqua.registries = Some(Vec::new());
        assert!(!searches_only_official_registries(&settings));
    }

    #[test]
    fn baked_registry_disabled_without_config_uses_downloaded_official_registry() {
        let mut settings = Settings::default();
        settings.aqua.baked_registry = false;

        assert_eq!(
            configured_registry_urls(&settings),
            vec![AQUA_DEFAULT_REGISTRY_URL.to_string()]
        );
    }

    #[test]
    fn explicit_empty_registries_override_default_registry() {
        let mut settings = Settings::default();
        settings.aqua.baked_registry = false;
        settings.aqua.registries = Some(Vec::new());

        assert_eq!(configured_registry_urls(&settings), Vec::<String>::new());
    }

    #[test]
    fn floating_registry_adds_downloaded_official_registry_before_baked_fallback() {
        let mut settings = Settings::default();
        settings.aqua.baked_registry = true;
        settings.registry_floating = true;

        assert_eq!(
            configured_registry_urls(&settings),
            vec![AQUA_DEFAULT_REGISTRY_URL.to_string()]
        );
    }

    #[test]
    fn floating_registry_keeps_custom_registries_ahead_of_official_registry() {
        let mut settings = Settings::default();
        settings.aqua.registries = Some(vec!["https://example.com/custom".into()]);
        settings.registry_floating = true;

        assert_eq!(
            configured_registry_urls(&settings),
            vec![
                "https://example.com/custom".to_string(),
                AQUA_DEFAULT_REGISTRY_URL.to_string()
            ]
        );
    }

    #[tokio::test]
    async fn registry_load_failure_does_not_check_later_registries() {
        let temp = tempfile::tempdir().unwrap();
        let missing_registry = temp.path().join("missing-registry");
        let err = test_registry(
            temp.path().to_path_buf(),
            vec![file_registry_url(&missing_registry)],
            true,
        )
        .fetch_package("01mf02/jaq")
        .await
        .unwrap_err();

        assert!(matches!(err, AquaRegistryError::RegistryNotAvailable(_)));
    }

    #[tokio::test]
    async fn unavailable_floating_official_registry_uses_baked_fallback() {
        let temp = tempfile::tempdir().unwrap();
        // A registry that is not there stands in for the official one, which this
        // test must not download.
        let missing = DownloadedRegistry::new(
            file_registry_url(&temp.path().join("missing-registry")),
            RegistryCache::new(temp.path().to_path_buf()),
            false,
            DEFAULT_AQUA_REGISTRY_CACHE_TTL,
            true,
        );
        let registry = AquaRegistry {
            registries: vec![RegistrySource::Downloaded(missing), RegistrySource::Baked],
        };

        let package = registry.fetch_package("01mf02/jaq").await.unwrap();
        assert_eq!(package.repo_name, "jaq");
    }

    #[tokio::test]
    async fn baked_registry_handles_downloaded_registry_package_miss() {
        let temp = tempfile::tempdir().unwrap();
        let registry_dir = temp.path().join("custom-registry");
        std::fs::create_dir(&registry_dir).unwrap();
        std::fs::write(
            registry_dir.join("registry.yml"),
            "packages:\n  - name: example/custom\n    repo_owner: example\n    repo_name: custom\n",
        )
        .unwrap();

        let package = test_registry(
            temp.path().to_path_buf(),
            vec![file_registry_url(&registry_dir)],
            true,
        )
        .fetch_package("01mf02/jaq")
        .await
        .unwrap();

        assert_eq!(package.repo_owner, "01mf02");
        assert_eq!(package.repo_name, "jaq");
    }

    #[tokio::test]
    async fn downloaded_registry_miss_fails_when_baked_registry_disabled() {
        let temp = tempfile::tempdir().unwrap();
        let missing_registry = temp.path().join("missing-registry");

        let err = test_registry(
            temp.path().to_path_buf(),
            vec![file_registry_url(&missing_registry)],
            false,
        )
        .fetch_package("01mf02/jaq")
        .await
        .unwrap_err();

        assert!(matches!(err, AquaRegistryError::RegistryNotAvailable(_)));
    }

    #[tokio::test]
    async fn parses_bundled_registry_from_local_source() {
        let temp = tempfile::tempdir().unwrap();
        let registry_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor/aqua-registry");
        let fetcher = test_registry(
            temp.path().to_path_buf(),
            vec![file_registry_url(&registry_dir)],
            false,
        );

        let registry = first_downloaded_registry(&fetcher)
            .load_registry()
            .await
            .unwrap();
        let package = registry.package("01mf02/jaq").unwrap();

        assert_eq!(package.repo_owner, "01mf02");
        assert_eq!(package.repo_name, "jaq");
    }

    #[tokio::test]
    async fn same_source_hash_uses_existing_compiled_cache() {
        let temp = tempfile::tempdir().unwrap();
        let registry_dir = temp.path().join("custom-registry");
        std::fs::create_dir(&registry_dir).unwrap();
        let source = "packages:\n  - name: example/custom\n    url: https://example.com/custom\n";
        std::fs::write(registry_dir.join("registry.yml"), source).unwrap();
        let registry_url = file_registry_url(&registry_dir);
        let source_hash = RegistryCache::source_hash(source);
        let cache = RegistryCache::new(temp.path());
        let parsed = ParsedRegistry::parse_yaml(source).unwrap();
        cache
            .write_compiled(&registry_url, &source_hash, &parsed)
            .unwrap();

        let fetcher = test_registry(temp.path().to_path_buf(), vec![registry_url], false);
        let registry = first_downloaded_registry(&fetcher)
            .load_registry()
            .await
            .unwrap();

        assert!(matches!(registry.as_ref(), ActiveRegistry::Compiled(_)));
    }

    #[tokio::test]
    async fn local_registry_source_bypasses_download_cache() {
        let temp = tempfile::tempdir().unwrap();
        let registry_dir = temp.path().join("custom-registry");
        std::fs::create_dir(&registry_dir).unwrap();
        let registry_path = registry_dir.join("registry.yaml");
        std::fs::write(
            &registry_path,
            "packages:\n  - name: example/first\n    url: https://example.com/first\n",
        )
        .unwrap();

        let fetcher = test_registry(
            temp.path().join("cache"),
            vec![format!("file://{}", registry_dir.display())],
            false,
        );
        let registry = first_downloaded_registry(&fetcher);
        let first = registry
            .registry_source(registry.registry_url.as_str())
            .await
            .unwrap()
            .0;

        std::fs::write(
            registry_path,
            "packages:\n  - name: example/second\n    url: https://example.com/second\n",
        )
        .unwrap();
        let second = registry
            .registry_source(registry.registry_url.as_str())
            .await
            .unwrap()
            .0;

        assert!(first.contains("example/first"));
        assert!(second.contains("example/second"));
    }

    #[tokio::test]
    async fn direct_file_registry_source_is_allowed() {
        let temp = tempfile::tempdir().unwrap();
        let registry_path = temp.path().join("registry.yaml");
        std::fs::write(
            &registry_path,
            "packages:\n  - name: example/direct\n    url: https://example.com/direct\n",
        )
        .unwrap();

        let fetcher = test_registry(
            temp.path().join("cache"),
            vec![file_registry_url(&registry_path)],
            false,
        );
        let registry = first_downloaded_registry(&fetcher);
        let source = registry
            .registry_source(registry.registry_url.as_str())
            .await
            .unwrap()
            .0;

        assert!(source.contains("example/direct"));
    }

    #[tokio::test]
    async fn prefer_offline_downloads_a_source_only_when_none_is_cached() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/registry.yaml")
            .with_body("packages:\n  - name: example/tool\n    url: https://example.com/tool\n")
            .expect(1)
            .create_async()
            .await;
        let temp = tempfile::tempdir().unwrap();
        let registry_url = server.url();
        let fetcher = AquaRegistry::new(
            temp.path().to_path_buf(),
            vec![registry_url.clone()],
            false,
            true,
            // Expire the cached copy at once: prefer-offline still reads it.
            std::time::Duration::ZERO,
            false,
        );
        let registry = first_downloaded_registry(&fetcher);

        for _ in 0..2 {
            registry.load_registry().await.unwrap();
        }

        mock.assert_async().await;
    }

    #[tokio::test]
    async fn a_source_that_does_not_parse_is_not_kept() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/registry.yaml")
            .with_body("packages: [\n")
            .create_async()
            .await;
        let temp = tempfile::tempdir().unwrap();
        let registry_url = server.url();
        let fetcher = test_registry(temp.path().to_path_buf(), vec![registry_url.clone()], false);
        let registry = first_downloaded_registry(&fetcher);

        assert!(registry.load_registry().await.is_err());

        mock.assert_async().await;
        assert!(!registry.cache.source_path(&registry_url).exists());
    }

    #[tokio::test]
    async fn a_cached_source_that_does_not_parse_is_downloaded_again() {
        let mut server = mockito::Server::new_async().await;
        let body = "packages:\n  - name: example/tool\n    url: https://example.com/tool\n";
        let mock = server
            .mock("GET", "/registry.yaml")
            .with_body(body)
            .expect(1)
            .create_async()
            .await;
        let temp = tempfile::tempdir().unwrap();
        let registry_url = server.url();
        let fetcher = test_registry(temp.path().to_path_buf(), vec![registry_url.clone()], false);
        let registry = first_downloaded_registry(&fetcher);
        registry
            .cache
            .write_source(&registry_url, "packages: [\n")
            .unwrap();

        registry.load_registry().await.unwrap();

        mock.assert_async().await;
        let cached = registry.cache.read_source(&registry_url).unwrap();
        assert_eq!(cached.as_deref(), Some(body));
    }

    #[test]
    fn a_url_that_names_a_yaml_file_is_tried_first() {
        let direct = "https://example.com/custom.yml";
        assert_eq!(registry_source_urls(direct).unwrap()[0], direct);

        let directory = "https://example.com/registry";
        assert_eq!(
            registry_source_urls(directory).unwrap(),
            [
                "https://example.com/registry/registry.yaml",
                "https://example.com/registry/registry.yml",
                directory,
            ]
        );
    }

    #[tokio::test]
    async fn registries_are_checked_in_order() {
        let temp = tempfile::tempdir().unwrap();
        let first_registry = write_registry(
            temp.path(),
            "first-registry",
            "packages:\n  - name: example/shared\n    repo_owner: example\n    repo_name: first\n",
        );
        let second_registry = write_registry(
            temp.path(),
            "second-registry",
            "packages:\n  - name: example/shared\n    repo_owner: example\n    repo_name: second\n",
        );

        let package = test_registry(
            temp.path().join("cache"),
            vec![
                file_registry_url(&first_registry),
                file_registry_url(&second_registry),
            ],
            false,
        )
        .fetch_package("example/shared")
        .await
        .unwrap();

        assert_eq!(package.repo_name, "first");
    }

    #[tokio::test]
    async fn registry_miss_checks_next_registry() {
        let temp = tempfile::tempdir().unwrap();
        let first_registry = write_registry(
            temp.path(),
            "first-registry",
            "packages:\n  - name: example/first\n    repo_owner: example\n    repo_name: first\n",
        );
        let second_registry = write_registry(
            temp.path(),
            "second-registry",
            "packages:\n  - name: example/second\n    repo_owner: example\n    repo_name: second\n",
        );

        let package = test_registry(
            temp.path().join("cache"),
            vec![
                file_registry_url(&first_registry),
                file_registry_url(&second_registry),
            ],
            false,
        )
        .fetch_package("example/second")
        .await
        .unwrap();

        assert_eq!(package.repo_name, "second");
    }

    #[tokio::test]
    async fn registry_aliases_are_registry_local() {
        let temp = tempfile::tempdir().unwrap();
        let first_registry = write_registry(
            temp.path(),
            "first-registry",
            r#"
packages:
  - name: example/canonical
    repo_owner: example
    repo_name: first
    aliases:
      - name: example/shared
"#,
        );
        let second_registry = write_registry(
            temp.path(),
            "second-registry",
            "packages:\n  - name: example/shared\n    repo_owner: example\n    repo_name: second\n",
        );

        let package = test_registry(
            temp.path().join("cache"),
            vec![
                file_registry_url(&first_registry),
                file_registry_url(&second_registry),
            ],
            true,
        )
        .fetch_package("example/shared")
        .await
        .unwrap();

        assert_eq!(package.name.as_deref(), Some("example/canonical"));
        assert_eq!(package.repo_name, "first");
    }

    fn test_registry(
        cache_dir: PathBuf,
        registry_urls: Vec<String>,
        use_baked_registry: bool,
    ) -> AquaRegistry {
        AquaRegistry::new(
            cache_dir,
            registry_urls,
            use_baked_registry,
            false,
            DEFAULT_AQUA_REGISTRY_CACHE_TTL,
            false,
        )
    }

    fn first_downloaded_registry(fetcher: &AquaRegistry) -> &DownloadedRegistry {
        match fetcher.registries.first().unwrap() {
            RegistrySource::Downloaded(registry) => registry,
            RegistrySource::Baked => panic!("expected downloaded registry"),
        }
    }

    fn write_registry(root: &Path, name: &str, source: &str) -> PathBuf {
        let registry_dir = root.join(name);
        std::fs::create_dir(&registry_dir).unwrap();
        std::fs::write(registry_dir.join("registry.yml"), source).unwrap();
        registry_dir
    }

    fn file_registry_url(path: &Path) -> String {
        format!("file://{}", path.display())
    }
}
