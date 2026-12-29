use crate::backend::VersionInfo;
use crate::config::{Settings, SettingsExt};
use crate::http;
use crate::http::HTTP_FETCH;
use crate::plugins::core::CORE_PLUGINS;
use crate::registry::REGISTRY;
pub(crate) use mise_util::versions_host::*;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Mutex;
/// Tools that use the versions host for listing versions
/// (excludes java/python due to complex version schemes). The versions host
/// does publish python's list, but it is python-build's definitions, which is
/// only python's listing when it may compile; see
/// [`list_python_build_definitions`].
static PLUGINS_USE_VERSION_HOST: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    CORE_PLUGINS
        .keys()
        .map(|name| name.as_str())
        .chain(REGISTRY.keys())
        .filter(|name| !matches!(*name, "java" | "python"))
        .collect()
});
/// Whether the versions host publishes a version list for `tool`.
pub(crate) fn lists_versions_for(tool: &str) -> bool {
    PLUGINS_USE_VERSION_HOST.contains(tool)
}
/// Response format from the versions host TOML endpoint
#[derive(serde::Deserialize)]
struct VersionsResponse {
    versions: indexmap::IndexMap<String, VersionEntry>,
}
const VERSION_LIST_RETRIES: i64 = 1;
#[derive(serde::Deserialize)]
struct VersionEntry {
    created_at: toml::value::Datetime,
    #[serde(default)]
    release_url: Option<String>,
    /// Whether this name is a moving release channel. The versions host keeps
    /// this platform-independent signal, while platform-specific checksums are
    /// fetched directly from the backend when needed.
    #[serde(default)]
    rolling: bool,
    /// Pre-release flag, when the producing source can distinguish it. Absent
    /// in old host data — and for entries from sources that don't track
    /// prereleases — which maps to `None` ("unknown") without any schema
    /// upgrade. Old mise clients that don't know about this field ignore it
    /// (toml-rs accepts unknown fields by default), so populating it in
    /// mise-versions is forward-compatible.
    #[serde(default)]
    prerelease: Option<bool>,
}
/// List versions from the versions host (mise-versions.jdx.dev).
/// Returns Vec<VersionInfo> with created_at timestamps from the TOML endpoint.
pub(crate) async fn list_versions(tool: &str) -> jdx_err::Result<Option<Vec<VersionInfo>>> {
    if !lists_versions_for(tool) {
        log_versions_host_trace(
            VersionsHostLogContext::version_list(tool),
            "disabled",
            "fallback=true",
        );
        return Ok(None);
    }
    fetch_version_list(tool).await
}
/// The definitions `python-build --definitions` prints, with the date each was
/// added, so listing python does not need a pyenv clone. Not the list python
/// shows when it only installs precompiled builds, which is why `python` stays
/// out of [`lists_versions_for`].
pub(crate) async fn list_python_build_definitions() -> jdx_err::Result<Option<Vec<VersionInfo>>> {
    fetch_version_list("python").await
}
async fn fetch_version_list(tool: &str) -> jdx_err::Result<Option<Vec<VersionInfo>>> {
    let ctx = VersionsHostLogContext::version_list(tool);
    let settings = Settings::get();
    if settings.prefer_offline() || !settings.use_versions_host {
        log_versions_host_trace(ctx, "disabled", "fallback=true");
        return Ok(None);
    }

    static CACHE: LazyLock<Mutex<HashMap<String, Vec<VersionInfo>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    static RATE_LIMITED: AtomicBool = AtomicBool::new(false);

    if let Some(versions) = CACHE.lock().await.get(tool) {
        log_versions_host_trace(ctx, "cache_hit", &format!("versions={}", versions.len()));
        return Ok(Some(versions.clone()));
    }
    if RATE_LIMITED.load(Ordering::Relaxed) {
        log_versions_host_warn(ctx, "skipped_rate_limited", "fallback=true");
        return Ok(None);
    }

    // Use the static TOML asset which includes created_at timestamps.
    let url = version_list_url(tool);
    let versions: Vec<VersionInfo> = match HTTP_FETCH
        .get_text_request(&url)
        .headers(&VERSIONS_HOST_HEADERS)
        .retries(VERSION_LIST_RETRIES)
        .send()
        .await
    {
        Ok(body) => parse_version_list(&body)?,
        Err(err) => match http::error_code(&err).unwrap_or(0) {
            404 => {
                log_versions_host_trace(ctx, "not_found", "status=404 fallback=true");
                return Ok(None);
            }
            429 => {
                RATE_LIMITED.store(true, Ordering::Relaxed);
                log_versions_host_warn(ctx, "rate_limited", "status=429 fallback=true");
                return Ok(None);
            }
            status => {
                // fallback=true: every caller logs this error at debug and then
                // lists versions from the upstream source anyway (python lists
                // python-build from a pyenv clone), so a failure here is not the
                // end of the road.
                log_versions_host_warn(
                    ctx,
                    "failed",
                    &format!(
                        "status={status} fallback=true error={}",
                        log_value(&err.to_string())
                    ),
                );
                return Err(err);
            }
        },
    };

    if versions.is_empty() {
        log_versions_host_trace(ctx, "empty", "fallback=true");
        return Ok(None);
    }

    log_versions_host_trace(ctx, "success", &format!("versions={}", versions.len()));

    CACHE
        .lock()
        .await
        .insert(tool.to_string(), versions.clone());
    Ok(Some(versions))
}
/// A `data/<tool>.toml` body as the version list it describes, in file order.
pub(crate) fn parse_version_list(body: &str) -> jdx_err::Result<Vec<VersionInfo>> {
    let response: VersionsResponse = toml::from_str(body)?;
    Ok(response
        .versions
        .into_iter()
        .map(|(version, entry)| VersionInfo {
            version,
            created_at: Some(entry.created_at.to_string()),
            release_url: entry.release_url,
            rolling: entry.rolling,
            prerelease: entry.prerelease,
            ..Default::default()
        })
        .collect())
}
/// Fetch and unpack a gzipped python-build-standalone index
/// (`python-precompiled-<arch>-<os>.gz`).
pub(crate) async fn python_precompiled(file: &str) -> jdx_err::Result<String> {
    let gz = HTTP_FETCH
        .get_bytes_with_headers(python_precompiled_url(file), VERSIONS_HOST_HEADERS.clone())
        .await?;
    gunzip_text(gz.as_ref(), http::MAX_BODY_BYTES)
}

/// Unpacks gzipped text held in memory, failing once it passes `limit` bytes:
/// a few kilobytes of gzip can unpack to gigabytes.
fn gunzip_text(gz: &[u8], limit: usize) -> jdx_err::Result<String> {
    use std::io::Read;

    let mut raw = String::new();
    flate2::read::GzDecoder::new(gz)
        .take(limit as u64 + 1)
        .read_to_string(&mut raw)?;
    jdx_err::ensure!(
        raw.len() <= limit,
        "unpacked index is larger than {limit} bytes"
    );
    Ok(raw)
}
/// The download hosts of the vendored aqua registry, sorted (`build.rs`).
static ARCHIVE_LIST_HOSTS: &[&str] = include!(concat!(env!("OUT_DIR"), "/archive_list_hosts.rs"));

/// Whether mise may ask mise-versions to list the artifact at `url`: one on
/// GitHub, on a default GitLab or Forgejo download host, or on a host the aqua
/// registry downloads from, over https, with no login, port, query or fragment,
/// and not from a repository in `versions_host_exclude`. Others may be private,
/// and their URLs are never sent: a query is how a signed URL carries its
/// credential.
pub(crate) fn may_list_artifact(url: &str) -> bool {
    !url.contains(['?', '#'])
        && mise_archive_list::allowed_url(url, ARCHIVE_LIST_HOSTS)
        && !github_url_excluded(url)
}

/// Whether `url` is a github.com download of a repository that
/// `versions_host_exclude` keeps away from mise-versions.
fn github_url_excluded(url: &str) -> bool {
    let Some(path) = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
        .filter(|(host, _)| host.eq_ignore_ascii_case("github.com"))
        .map(|(_, path)| path)
    else {
        return false;
    };
    let mut parts = path.split('/');
    match (parts.next(), parts.next()) {
        (Some(owner), Some(repo)) => backend_excluded(&format!("github:{owner}/{repo}")),
        _ => false,
    }
}

/// What mise-versions knows of the artifact at `url` whose sha256 is `sha256`
/// (hex), read as `format`: the list of its entries
/// ([`mise_archive_list::ArchiveList`]), or `None` when it has none. One it has
/// not listed yet is queued there, for the next request. Any failure is `None`
/// too: the caller then unpacks the artifact itself.
pub(crate) async fn archive_list(
    sha256: &str,
    format: mise_archive_list::Format,
    url: &str,
) -> Option<mise_archive_list::ArchiveList> {
    let ctx = VersionsHostLogContext::archive_list(sha256);
    let settings = Settings::get();
    if settings.prefer_offline() || !settings.use_versions_host {
        log_versions_host_trace(ctx, "disabled", "fallback=true");
        return None;
    }
    if !may_list_artifact(url) {
        log_versions_host_trace(ctx, "not_allowed", "fallback=true");
        return None;
    }

    static CACHE: LazyLock<Mutex<ListCache>> = LazyLock::new(Default::default);
    let key = format!("{sha256}:{}", format.name());
    if let Some(found) = CACHE.lock().await.lists.get(&key) {
        return found.clone();
    }
    let found = match HTTP_FETCH
        .get_text_request(archive_list_url(sha256, format, url))
        .headers(&VERSIONS_HOST_HEADERS)
        .retries(VERSION_LIST_RETRIES)
        .send()
        .await
    {
        Ok(body) => match parse_archive_list(&body, sha256, format) {
            Ok(list) => {
                log_versions_host_trace(ctx, "success", &format!("entries={}", list.entries.len()));
                Some(list)
            }
            // A 202 (queued) answers with a status, not a list.
            Err(err) => {
                log_versions_host_trace(
                    ctx,
                    "not_listed",
                    &format!("fallback=true error={}", log_value(&err.to_string())),
                );
                None
            }
        },
        Err(err) => {
            let status = http::error_code(&err).unwrap_or(0);
            log_versions_host_trace(ctx, "failed", &format!("status={status} fallback=true"));
            None
        }
    };
    CACHE.lock().await.keep(key, &found);
    found
}

/// Answers [`archive_list`] already had in this process. Lists are kept up to
/// [`ListCache::MAX_ENTRIES`] entries in all, as much as one list may hold; a
/// list past that is not kept, and asked for again if it is needed again.
#[derive(Default)]
struct ListCache {
    lists: HashMap<String, Option<mise_archive_list::ArchiveList>>,
    entries: usize,
}

impl ListCache {
    const MAX_ENTRIES: usize = 200_000;

    fn keep(&mut self, key: String, found: &Option<mise_archive_list::ArchiveList>) {
        let entries = found.as_ref().map_or(0, |list| list.entries.len());
        // Two lookups of one artifact may both have missed: count it once.
        if self.lists.contains_key(&key) || self.entries + entries > Self::MAX_ENTRIES {
            return;
        }
        self.entries += entries;
        self.lists.insert(key, found.clone());
    }
}

/// The list in `body`, checked to be of the artifact asked for, read as asked,
/// in the list format this mise reads.
fn parse_archive_list(
    body: &str,
    sha256: &str,
    format: mise_archive_list::Format,
) -> jdx_err::Result<mise_archive_list::ArchiveList> {
    let list: mise_archive_list::ArchiveList = serde_json::from_str(body)?;
    list.check_limits()?;
    jdx_err::ensure!(
        list.v == mise_archive_list::VERSION,
        "list format v{}",
        list.v
    );
    jdx_err::ensure!(
        list.sha256.eq_ignore_ascii_case(sha256),
        "list of another artifact"
    );
    jdx_err::ensure!(list.format == format.name(), "list read as {}", list.format);
    Ok(list)
}

fn archive_list_url(sha256: &str, format: mise_archive_list::Format, url: &str) -> String {
    let mut endpoint = reqwest::Url::parse(&format!(
        "https://mise-versions.jdx.dev/api/archive-list/v{}/sha256/{}",
        mise_archive_list::VERSION,
        sha256.to_ascii_lowercase()
    ))
    .expect("a valid URL");
    endpoint
        .query_pairs_mut()
        .append_pair("format", format.name())
        .append_pair("url", url);
    endpoint.to_string()
}

fn python_precompiled_url(file: &str) -> String {
    format!("https://mise-versions.jdx.dev/data/{file}")
}
fn version_list_url(tool: &str) -> String {
    format!("https://mise-versions.jdx.dev/data/{}.toml", tool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_artifact_urls_are_sent_for_listing() {
        assert!(may_list_artifact(
            "https://github.com/jdx/mise/releases/download/v1/mise.tar.gz"
        ));
        assert!(may_list_artifact(
            "https://dl.k8s.io/release/v1.30.0/bin/linux/amd64/kubectl"
        ));
        assert!(may_list_artifact(
            "https://gitlab.com/gitlab-org/cli/-/releases/v1.50.0/downloads/glab_1.50.0_linux_amd64.tar.gz"
        ));
        assert!(may_list_artifact(
            "https://codeberg.org/mergiraf/mergiraf/releases/download/v0.20.0/mergiraf_x86_64-unknown-linux-gnu.tar.gz"
        ));
        assert!(may_list_artifact(
            "https://code.forgejo.org/forgejo/runner/releases/download/v12.13.3/forgejo-runner-12.13.3-linux-amd64"
        ));
        assert!(!may_list_artifact(
            "https://internal.example.com/tool.tar.gz"
        ));
        assert!(!may_list_artifact(
            "https://gitlab.example.com/o/r/-/releases/v1/downloads/tool.tar.gz"
        ));
        assert!(!may_list_artifact(
            "https://ci:token@github.com/o/r/releases/download/v1/x.tar.gz"
        ));
        assert!(!may_list_artifact(
            "http://github.com/o/r/releases/download/v1/x.tar.gz"
        ));
        // A signed URL carries its credential in the query.
        assert!(!may_list_artifact(
            "https://github.com/o/r/releases/download/v1/x.tar.gz?token=secret"
        ));
        assert!(!may_list_artifact(
            "https://dl.k8s.io/release/v1.30.0/bin/linux/amd64/kubectl#frag"
        ));
    }

    #[test]
    fn the_list_cache_keeps_one_lists_worth_of_entries() {
        let list = |entries: usize| {
            Some(mise_archive_list::ArchiveList {
                v: mise_archive_list::VERSION,
                format: "tar".into(),
                sha256: String::new(),
                entries: vec![
                    mise_archive_list::Entry {
                        path: "d/".into(),
                        kind: mise_archive_list::Kind::Dir,
                        mode: None,
                        target: None,
                        sha256: None,
                        appledouble: false,
                    };
                    entries
                ],
            })
        };
        let mut cache = ListCache::default();
        cache.keep("a".into(), &list(ListCache::MAX_ENTRIES - 1));
        cache.keep("b".into(), &list(2));
        cache.keep("c".into(), &None);
        cache.keep("d".into(), &list(1));
        // The same answer again is not counted again, with room to spare too.
        let mut roomy = ListCache::default();
        roomy.keep("x".into(), &list(1));
        roomy.keep("x".into(), &list(1));
        assert_eq!(roomy.entries, 1);
        cache.keep("c".into(), &list(1));
        cache.keep("d".into(), &list(1));
        assert!(cache.lists["c"].is_none());
        assert!(cache.lists.contains_key("a"));
        assert!(!cache.lists.contains_key("b"));
        assert!(cache.lists.contains_key("c"));
        assert!(cache.lists.contains_key("d"));
        assert_eq!(cache.entries, ListCache::MAX_ENTRIES);
    }

    #[test]
    fn the_aqua_hosts_are_built_in() {
        assert!(ARCHIVE_LIST_HOSTS.len() > 20);
        assert!(ARCHIVE_LIST_HOSTS.is_sorted());
    }

    #[test]
    fn a_list_must_be_of_the_artifact_asked_for() {
        let list = mise_archive_list::list(mise_archive_list::Format::Raw, b"bin").unwrap();
        let body = serde_json::to_string(&list).unwrap();
        let format = mise_archive_list::Format::Raw;
        assert!(parse_archive_list(&body, &list.sha256, format).is_ok());
        assert!(parse_archive_list(&body, &list.sha256.to_uppercase(), format).is_ok());
        assert!(parse_archive_list(&body, &"0".repeat(64), format).is_err());
        assert!(parse_archive_list(&body, &list.sha256, mise_archive_list::Format::Gz).is_err());
        assert!(parse_archive_list(r#"{"status":"queued"}"#, &list.sha256, format).is_err());
        let newer = body.replacen("\"v\":1", "\"v\":2", 1);
        assert!(parse_archive_list(&newer, &list.sha256, format).is_err());
        // No larger than a list mise would make itself.
        let huge = body.replacen(
            "\"path\":\"\"",
            &format!("\"path\":\"{}\"", "a".repeat(17 << 20)),
            1,
        );
        assert!(huge.len() > 17 << 20);
        assert!(parse_archive_list(&huge, &list.sha256, format).is_err());
    }

    #[test]
    fn the_listing_url_names_the_artifact() {
        let url = archive_list_url(
            "ABCD",
            mise_archive_list::Format::TarGz,
            "https://github.com/o/r/releases/download/v1/x y.tar.gz",
        );
        assert_eq!(
            url,
            "https://mise-versions.jdx.dev/api/archive-list/v1/sha256/abcd?format=tar.gz&url=https%3A%2F%2Fgithub.com%2Fo%2Fr%2Freleases%2Fdownload%2Fv1%2Fx+y.tar.gz"
        );
    }

    #[test]
    fn test_python_is_left_to_its_own_listing() {
        // The shared listing would show python-build's definitions even when python only installs
        // precompiled builds; python asks for them itself when it may compile.
        assert!(!lists_versions_for("python"));
        assert!(lists_versions_for("node"));
    }
    #[tokio::test]
    async fn test_python_build_definitions_respect_use_versions_host() {
        use crate::config::settings::SettingsPartial;
        use confique::Layer;

        let _guard = crate::test::SettingsGuard::lock();
        let mut partial = SettingsPartial::empty();
        partial.use_versions_host = Some(false);
        Settings::reset(Some(partial));
        assert!(list_python_build_definitions().await.unwrap().is_none());
    }
    #[tokio::test]
    async fn test_python_build_definitions_respect_prefer_offline() {
        use crate::config::settings::SettingsPartial;
        use confique::Layer;

        let _guard = crate::test::SettingsGuard::lock();
        let mut partial = SettingsPartial::empty();
        partial.prefer_offline = Some(true);
        Settings::reset(Some(partial));
        assert!(list_python_build_definitions().await.unwrap().is_none());
    }

    #[test]
    fn test_gunzip_text_stops_at_its_limit() {
        use std::io::Write;

        let gzip = |text: &[u8]| {
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gz.write_all(text).unwrap();
            gz.finish().unwrap()
        };
        assert_eq!(gunzip_text(&gzip(b"3.12.0"), 6).unwrap(), "3.12.0");
        assert!(gunzip_text(&gzip(b"3.12.0\n"), 6).is_err());
    }
    #[test]
    fn test_python_precompiled_url_uses_static_data_path() {
        assert_eq!(
            python_precompiled_url("python-precompiled-aarch64-apple-darwin.gz"),
            "https://mise-versions.jdx.dev/data/python-precompiled-aarch64-apple-darwin.gz"
        );
    }
    #[test]
    fn test_version_list_url_uses_static_asset_path() {
        assert_eq!(
            version_list_url("node"),
            "https://mise-versions.jdx.dev/data/node.toml"
        );
    }
    #[test]
    fn test_version_entry_deserializes_rolling_metadata() {
        let response: VersionsResponse = toml::from_str(
            r#"
[versions]
"1.0.0" = { created_at = 2026-01-01T00:00:00Z }
"nightly" = { created_at = 2026-01-02T00:00:00Z, rolling = true }
"#,
        )
        .unwrap();

        assert!(!response.versions["1.0.0"].rolling);
        assert!(response.versions["nightly"].rolling);
    }
}
