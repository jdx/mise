use crate::args::BackendArg;
use crate::backend::Backend;
use crate::backend::VersionInfo;
use crate::backend::backend_type::BackendType;
use crate::backend::options::{BackendOptions, VersionOrder};
use crate::backend::platform_target::PlatformTarget;
use crate::backend::static_helpers::{
    apply_rename_exe, bin_name_for_download, clean_binary_name, ensure_plain_bin_name,
    ensure_safe_relative_bin_path, eval_checksum_expr, fetch_checksum_from_file_with_headers,
    fetch_checksum_from_shasums_with_headers, for_target, get_filename_from_url, install_target,
    lookup_value_with_fallback, pinned_checksum, platform_download, rename_binary_name,
    render_bin_path, resolve_lock_url, shasums_has_entries, template_string,
    template_string_for_target, template_string_strict, try_template_string_for_target,
    verify_artifact,
};
use crate::backend::version_list;
use crate::backend::{MISE_BINS_DIR, runtime_path_for_install_path};
use crate::config::Config;
use crate::config::{Settings, SettingsExt};
use crate::http::{DownloadFileMetadata, HTTP};
use crate::install_context::InstallContext;
use crate::lockfile::PlatformInfo;
use crate::platform::Platform;
use crate::runtime_symlinks::is_runtime_symlink;
use crate::toolset::ToolRequest;
use crate::toolset::ToolVersion;
use crate::toolset::ToolVersionOptions;
use crate::toolset::install_state;
use crate::ui::progress_report::SingleReport;
use crate::{dirs, env, file, hash};
use async_trait::async_trait;
use jdx_err::{Result, WrapErr, bail};
use mise_util::redactions::{strip_credentials_in_value, strip_url_credentials_in_value};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

// Constants
const HTTP_TARBALLS_DIR: &str = "http-tarballs";
const METADATA_FILE: &str = "metadata.json";
/// Longest cache key used verbatim as a directory name; longer keys are hashed.
const MAX_CACHE_KEY_LEN: usize = 240;

/// Metadata stored alongside cached extractions
#[derive(Debug, Serialize, Deserialize)]
struct CacheMetadata {
    url: String,
    checksum: Option<String>,
    size: u64,
    extracted_at: u64,
    platform: String,
}

/// Describes what type of content was extracted to cache
#[derive(Debug, Clone)]
enum ExtractionType {
    /// A single raw file (not an archive) with its filename
    RawFile { filename: String },
    /// An archive (tarball, zip, etc.) that was extracted
    Archive,
}

/// Information about a downloaded file's format
struct FileInfo {
    /// Path with effective extension (after applying format option)
    effective_path: PathBuf,
    /// File extension
    extension: String,
    /// Detected archive format
    format: file::ExtractionFormat,
    /// Whether this is a compressed single binary (not a tar archive)
    is_compressed_binary: bool,
    /// Whether format detection used information other than the original filename
    format_affects_cache: bool,
}

struct CachePlan {
    key: String,
    file_info: FileInfo,
    strip_components: usize,
}

struct CacheTarget<'a> {
    dir: &'a Path,
    plan: &'a CachePlan,
}

/// The name an install gives a download of `tr` that was redirected to a file
/// called `effective`, when it differs from `path`'s: `mise lock` names the
/// file so, so that its unpack reads the same format and binary name.
pub(crate) fn locked_artifact_name(
    tr: &crate::toolset::ToolRequest,
    target: &PlatformTarget,
    path: &Path,
    effective: &str,
) -> Option<String> {
    let raw_opts = tr.options();
    let opts = HttpOptions::new(&raw_opts);
    // `format` may be set per platform: the install's is the target's.
    let format = for_target(target, || opts.format());
    if format.is_some()
        || effective.contains(['/', '\\'])
        || effective == ".."
        || path.file_name().is_some_and(|name| name == effective)
        || file::ExtractionFormat::from_file_name(effective) == file::ExtractionFormat::Raw
    {
        return None;
    }
    Some(effective.to_string())
}

impl FileInfo {
    /// Analyze a file path and options to determine format information
    fn new(file_path: &Path, effective_filename: Option<&str>, opts: &HttpOptions<'_>) -> Self {
        // Apply format config to determine effective extension
        let (effective_path, format_affects_cache) = if let Some(added_ext) = opts.format() {
            let mut path = file_path.to_path_buf();
            let current_ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            let new_ext = if current_ext.is_empty() {
                added_ext
            } else {
                format!("{}.{}", current_ext, added_ext)
            };
            path.set_extension(new_ext);
            (path, true)
        } else if let Some(filename) = effective_filename
            && file::ExtractionFormat::from_file_name(filename) != file::ExtractionFormat::Raw
        {
            let path = PathBuf::from(filename);
            let affects_cache = path.file_name() != file_path.file_name();
            (path, affects_cache)
        } else {
            (file_path.to_path_buf(), false)
        };

        let file_name = effective_path.file_name().unwrap().to_string_lossy();
        let format = file::ExtractionFormat::from_file_name(&file_name);

        let extension = format.extension().unwrap_or_else(|| {
            effective_path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string()
        });

        let is_compressed_binary = !format.is_archive() && format != file::ExtractionFormat::Raw;

        Self {
            effective_path,
            extension,
            format,
            is_compressed_binary,
            format_affects_cache,
        }
    }

    /// Get the filename portion of the effective path
    fn file_name(&self) -> String {
        self.effective_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string()
    }

    /// Get the decompressed name (for compressed binaries)
    fn decompressed_name(&self) -> String {
        self.file_name()
            .trim_end_matches(&format!(".{}", self.extension))
            .to_string()
    }
}

#[derive(Debug)]
pub(crate) struct HttpBackend {
    ba: Arc<BackendArg>,
}

/// The http options. `url`, `checksum_url`, `bin_path` and `headers` are rendered again here, so
/// they are read as stored, with what config load substituted escaped. Every other option is
/// used as written, as a file name, a checksum or a version-listing setting, so it is read from
/// [`ToolVersionOptions::literal`].
#[derive(Debug, Clone)]
struct HttpOptions<'a> {
    values: BackendOptions<'a>,
    literal: ToolVersionOptions,
}

/// The options a download is checked against: a pinned `checksum`, or a `checksum_url` to read
/// the publisher's checksum from. `checksum_expr` only picks a checksum out of the file at
/// `checksum_url`, so it is no checksum on its own. Each one is read at the top level and per
/// platform (`HttpOptions::checksum`, `HttpOptions::checksum_url_for_target`). See
/// [`crate::backend::options::checksum_sources`].
pub(crate) const CHECKSUM_SOURCES: [&str; 2] = ["checksum", "checksum_url"];

impl<'a> HttpOptions<'a> {
    fn new(raw: &'a ToolVersionOptions) -> Self {
        Self {
            values: BackendOptions::new(raw),
            literal: raw.literal(),
        }
    }

    fn raw(&self) -> &'a ToolVersionOptions {
        self.values.raw()
    }

    fn plain(&self) -> BackendOptions<'_> {
        BackendOptions::new(&self.literal)
    }

    fn url(&self) -> Option<String> {
        platform_download(self.raw()).url
    }

    fn checksum(&self) -> Option<String> {
        self.plain().platform_string("checksum")
    }

    fn format(&self) -> Option<String> {
        self.plain().platform_string("format")
    }

    fn strip_components(&self) -> Option<String> {
        self.plain().platform_string("strip_components")
    }

    /// The `bin` named with the [`Self::url`] downloaded (see [`platform_download`]), as written.
    /// The literal copy has the same keys, so it picks the same platform entry as the `url`.
    fn bin(&self) -> Option<String> {
        platform_download(&self.literal).bin
    }

    fn rename_exe(&self) -> Option<String> {
        self.plain().platform_string("rename_exe")
    }

    /// `rename_exe` as written, in its string or table form.
    fn rename_exe_value(&self) -> Option<&toml::Value> {
        lookup_value_with_fallback(&self.literal, "rename_exe")
    }

    fn bin_path(&self) -> Option<String> {
        self.values.platform_string("bin_path")
    }

    /// `filter_bins` as a list: a comma-separated string or an array. A platform
    /// value wins over the top-level one.
    fn filter_bins(&self) -> Option<Vec<String>> {
        let parse = |value: Option<&toml::Value>| {
            let bins: Vec<String> = match value? {
                toml::Value::String(s) => s.split(',').map(|s| s.trim().to_string()).collect(),
                toml::Value::Array(a) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .collect(),
                _ => return None,
            };
            let bins: Vec<String> = bins.into_iter().filter(|s| !s.is_empty()).collect();
            (!bins.is_empty()).then_some(bins)
        };
        parse(self.plain().platform_value_without_base("filter_bins"))
            .or_else(|| parse(self.literal.opts.get("filter_bins")))
    }

    fn shared_extraction(&self) -> bool {
        self.values.bool("shared_extraction")
    }

    fn windows_script_interpreter(&self) -> Option<String> {
        self.plain().platform_string("windows_script_interpreter")
    }

    fn checksum_expr(&self) -> Option<&str> {
        self.literal.get("checksum_expr")
    }

    // Target-aware accessors for cross-platform `mise lock`. These resolve
    // `platforms.<key>.<opt>` for an arbitrary target rather than the host.
    fn url_for_target(&self, target: &PlatformTarget) -> Option<String> {
        self.values.platform_string_for_target("url", target)
    }

    fn checksum_for_target(&self, target: &PlatformTarget) -> Option<String> {
        self.plain().platform_string_for_target("checksum", target)
    }

    fn checksum_url_for_target(&self, target: &PlatformTarget) -> Option<String> {
        self.values
            .platform_string_for_target("checksum_url", target)
    }

    /// Whether `mise lock` evaluates `checksum_expr` for `target`: only when no
    /// checksum is pinned for it and a checksum source names the manifest.
    fn lock_evaluates_checksum_expr(&self, target: &PlatformTarget) -> bool {
        self.checksum_expr().is_some()
            && self.checksum_for_target(target).is_none()
            && self.checksum_url_for_target(target).is_some()
    }

    fn format_for_target(&self, target: &PlatformTarget) -> Option<String> {
        self.plain().platform_string_for_target("format", target)
    }

    fn strip_components_for_target(&self, target: &PlatformTarget) -> Option<String> {
        self.plain()
            .platform_string_for_target("strip_components", target)
    }

    fn rename_exe_for_target(&self, target: &PlatformTarget) -> Option<String> {
        self.plain()
            .platform_string_for_target("rename_exe", target)
    }

    /// Request headers from the `headers` table, with each value rendered as a template
    /// (`{{ env.TOKEN }}`). Values are marked sensitive so they stay out of debug output.
    /// `version` is `None` where no concrete version exists, such as `version_list_url`.
    fn headers(&self, version: Option<&str>) -> Result<HeaderMap> {
        header_map(
            lookup_value_with_fallback(self.raw(), "headers"),
            lookup_value_with_fallback(&self.literal, "headers_forward"),
            version,
            &install_target(),
        )
    }

    /// [`Self::headers`] resolved for another platform, for `mise lock`.
    fn headers_for_target(
        &self,
        version: Option<&str>,
        target: &PlatformTarget,
    ) -> Result<HeaderMap> {
        header_map(
            self.values.platform_value_for_target("headers", target),
            self.plain()
                .platform_value_for_target("headers_forward", target),
            version,
            target,
        )
    }

    fn version_list_url(&self) -> Option<&str> {
        self.literal.get("version_list_url")
    }

    fn version_regex(&self) -> Option<&str> {
        self.literal.get("version_regex")
    }

    fn version_json_path(&self) -> Option<&str> {
        self.literal.get("version_json_path")
    }

    fn version_expr(&self) -> Option<&str> {
        self.literal.get("version_expr")
    }

    fn version_date_expr(&self) -> Option<&str> {
        self.literal.get("version_date_expr")
    }

    fn version_date_url(&self) -> Option<&str> {
        self.literal.get("version_date_url")
    }

    fn version_date_next_expr(&self) -> Option<&str> {
        self.literal.get("version_date_next_expr")
    }

    fn url_platforms(&self) -> Vec<String> {
        self.values.available_platforms_with_key("url")
    }
}

fn header_map(
    value: Option<&toml::Value>,
    forward: Option<&toml::Value>,
    version: Option<&str>,
    target: &PlatformTarget,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let Some(value) = value else {
        if forward.is_some() {
            bail!("`headers_forward` requires `headers`");
        }
        return Ok(headers);
    };
    let Some(table) = value.as_table() else {
        bail!("`headers` must be a table of header names to values");
    };
    for (name, value) in table {
        if mise_util::http::is_reserved_header_name(name) {
            bail!("header name `{name}` is reserved");
        }
        let Some(value) = value.as_str() else {
            bail!("header `{name}` must be a string");
        };
        let rendered = template_string_strict(value, version, target)
            .wrap_err_with(|| format!("failed to render header `{name}`"))?;
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .wrap_err_with(|| format!("invalid header name `{name}`"))?;
        // The error from `from_str` never echoes the value, which is a credential.
        let mut header_value = HeaderValue::from_str(rendered.trim())
            .map_err(|_| jdx_err::err!("header `{name}` has an invalid value"))?;
        header_value.set_sensitive(true);
        headers.insert(header_name, header_value);
    }
    if let Some(forward) = forward {
        let Some(forward) = forward.as_table() else {
            bail!("`headers_forward` must be a table of header names to host lists");
        };
        for (name, hosts) in forward {
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .wrap_err_with(|| format!("invalid header name `{name}` in `headers_forward`"))?;
            if !headers.contains_key(&header_name) {
                bail!("`headers_forward` names `{name}`, which is not in `headers`");
            }
            let hosts = match hosts {
                toml::Value::String(host) => vec![host.clone()],
                toml::Value::Array(hosts) => hosts
                    .iter()
                    .map(|host| {
                        host.as_str().map(str::to_string).ok_or_else(|| {
                            jdx_err::err!("`headers_forward.{name}` must contain only strings")
                        })
                    })
                    .collect::<Result<Vec<_>>>()?,
                _ => bail!("`headers_forward.{name}` must be a host or a list of hosts"),
            };
            for host in &hosts {
                if !mise_util::http::is_valid_forward_host(host) {
                    bail!(
                        "`headers_forward.{name}` has invalid host `{host}`; use an exact host or `*.` plus a suffix"
                    );
                }
            }
            let (rule_name, rule_value) =
                mise_util::http::forward_rule_header(&header_name, &hosts)?;
            headers.insert(rule_name, rule_value);
        }
    }
    Ok(headers)
}

/// The options that name a URL the http backend sends `headers` to.
const URL_OPTIONS: [&str; 4] = [
    "url",
    "checksum_url",
    "version_list_url",
    "version_date_url",
];

/// Every URL option of `opts`, as written: at the top level, in a `platforms` table, and under
/// a flat (`platforms_linux_x64_url`) or dotted (`platforms.linux-x64.url`) platform key.
fn url_options(opts: &ToolVersionOptions) -> Vec<&str> {
    let is_platform_key = |key: &str| {
        key.starts_with("platform")
            && URL_OPTIONS.iter().any(|name| {
                key.strip_suffix(name)
                    .is_some_and(|rest| rest.ends_with(['_', '.']))
            })
    };
    let mut urls = vec![];
    for (key, value) in &opts.opts {
        match value {
            toml::Value::String(url)
                if URL_OPTIONS.contains(&key.as_str()) || is_platform_key(key) =>
            {
                urls.push(url.as_str());
            }
            toml::Value::Table(platforms) if key == "platforms" || key == "platform" => {
                urls.extend(
                    platforms
                        .values()
                        .filter_map(toml::Value::as_table)
                        .flatten()
                        .filter(|(key, _)| URL_OPTIONS.contains(&key.as_str()))
                        .filter_map(|(_, url)| url.as_str()),
                );
            }
            _ => {}
        }
    }
    urls
}

/// The origin a URL option names, read from its text. The option is not rendered for this: a
/// template can run a command, and what config load substituted is in the text already. `None`
/// when a template tag starts before the host ends, and for a URL with no host (`file://`).
fn url_option_origin(template: &str) -> Option<url::Origin> {
    let literal = template.split('{').next().unwrap_or_default();
    if literal.len() < template.len() {
        let (_, rest) = literal.split_once("://")?;
        if !rest.contains(['/', '?', '#']) {
            return None;
        }
    }
    let origin = url::Url::parse(literal).ok()?.origin();
    origin.is_tuple().then_some(origin)
}

/// Which of a tool's URLs its `headers` are sent to.
///
/// Options are layered per key. A registry tool whose config sets a `url` on a private mirror
/// and the `headers` to fetch it keeps the registry's `version_list_url`, `version_date_url`
/// and `checksum_url`, and the registry's download too where the entry has a `url` per
/// platform, which wins over a top-level one. Those are public hosts the config never names,
/// and the headers are a credential for the mirror.
///
/// So once a tool sets a URL option of its own, a URL that is still the registry's gets the
/// headers only on the origin of a URL the tool set. A tool that sets none has headers that can
/// only be for the registry's URLs, and a tool with no registry entry wrote every URL itself:
/// both send them to every URL. Redirects are not decided here; `headers_forward` is.
///
/// The registry's URLs are told apart by value, not by `ToolOptionSource`: the config layer of
/// `Config::resolve_tool_opts_with_overrides` is a request's effective options, which repeat
/// the registry's under its own source.
#[derive(Debug)]
enum HeaderScope {
    /// Every URL of the tool.
    All,
    /// The URLs the tool set, and the registry's on one of `origins`.
    OwnUrls {
        /// The registry's URL options, as stored and as [`ToolVersionOptions::literal`]
        /// reads them, since the backend reads some options one way and some the other.
        registry_urls: HashSet<String>,
        origins: Vec<url::Origin>,
    },
}

impl HeaderScope {
    /// The scope for `opts`, a tool's effective options, over `registry`, the options its
    /// registry entry has for this backend.
    fn new(opts: &ToolVersionOptions, registry: &ToolVersionOptions) -> Self {
        let literal = registry.literal();
        let registry_urls: HashSet<String> = url_options(registry)
            .into_iter()
            .chain(url_options(&literal))
            .map(str::to_string)
            .collect();
        let own_urls: Vec<&str> = url_options(opts)
            .into_iter()
            .filter(|url| !registry_urls.contains(*url))
            .collect();
        if registry_urls.is_empty() || own_urls.is_empty() {
            return Self::All;
        }
        Self::OwnUrls {
            origins: own_urls.into_iter().filter_map(url_option_origin).collect(),
            registry_urls,
        }
    }

    /// Whether the headers go with a request for `url`, which the URL option written as
    /// `template` rendered to.
    fn sends_to(&self, template: &str, url: &str) -> bool {
        match self {
            Self::All => true,
            Self::OwnUrls {
                registry_urls,
                origins,
            } => {
                !registry_urls.contains(template)
                    || url::Url::parse(url).is_ok_and(|url| origins.contains(&url.origin()))
            }
        }
    }
}

impl HttpBackend {
    pub(crate) fn from_arg(ba: BackendArg) -> Self {
        Self { ba: Arc::new(ba) }
    }

    /// Whether a configured option calls the template function `name`, which
    /// makes the artifact depend on a host trait the platform key must carry.
    /// `request` holds the options a tool request adds on top of the shorthand's
    /// own, such as a `url` written in `mise.toml`.
    pub(crate) fn template_uses(&self, request: Option<&ToolVersionOptions>, name: &str) -> bool {
        // Only URLs are templates that pick an artifact; other options can mention
        // the function in plain text.
        fn calls(value: &serde_json::Value, key: &str, call: &regex::Regex) -> bool {
            match value {
                serde_json::Value::String(s) => key.ends_with("url") && call.is_match(s),
                serde_json::Value::Object(map) => map.iter().any(|(k, v)| calls(v, k, call)),
                _ => false,
            }
        }
        let call =
            regex::Regex::new(&format!(r"\b{name}\s*\(")).expect("valid template call regex");
        let uses = |opts: &ToolVersionOptions| {
            serde_json::to_value(&opts.opts).is_ok_and(|opts| calls(&opts, "", &call))
        };
        uses(&self.ba.opts()) || request.is_some_and(uses)
    }

    /// The platform variants a request locks, for [`Backend::platform_variants`].
    fn variants_for(
        &self,
        request: Option<&ToolVersionOptions>,
        platform: &Platform,
    ) -> Vec<Platform> {
        if let Some(qualifier) = platform.qualifier.as_deref() {
            // An explicit target keeps its own key. A no-AVX2 host installs the
            // key `platform_key_for` builds, so lock that one as well.
            let mut variants = vec![platform.clone()];
            if platform.arch == "x64"
                && !qualifier.split('-').any(|part| part == "baseline")
                && self.template_uses(request, "avx2")
            {
                let musl = platform.libc() == Some("musl") && self.template_uses(request, "libc");
                variants.push(Platform {
                    qualifier: Some(if musl { "musl-baseline" } else { "baseline" }.to_string()),
                    ..platform.clone()
                });
            }
            return variants;
        }
        let baseline = platform.arch == "x64" && self.template_uses(request, "avx2");
        let musl = platform.os == "linux" && self.template_uses(request, "libc");
        let variant = |qualifier: &str| Platform {
            qualifier: Some(qualifier.to_string()),
            ..platform.clone()
        };
        let mut variants = vec![platform.clone()];
        if baseline {
            variants.push(variant("baseline"));
        }
        if musl {
            variants.push(variant("musl"));
        }
        if baseline && musl {
            variants.push(variant("musl-baseline"));
        }
        variants
    }

    /// The platform key, as [`Backend::get_platform_key`] builds it, for a request
    /// whose own options may also call `avx2()` or `libc()`.
    fn platform_key_for(&self, request: Option<&ToolVersionOptions>) -> String {
        let mut platform = Platform::current();
        if platform.arch == "x64"
            && !crate::platform::host_has_avx2()
            && self.template_uses(request, "avx2")
        {
            // `platform_variants` lists `musl-baseline` only for a template that
            // also calls `libc()`, so the key must not claim musl otherwise.
            let musl = platform.qualifier.is_some() && self.template_uses(request, "libc");
            platform.qualifier = Some(if musl { "musl-baseline" } else { "baseline" }.to_string());
        }
        platform.to_key()
    }

    /// Built in one place so the dry-run check and the install itself cannot drift apart.
    /// Names the platform it looked for and the ones the tool does declare, because the fix is
    /// usually to add that key rather than to pick a different tool.
    fn missing_url_error(&self, opts: &HttpOptions<'_>) -> jdx_err::Report {
        let platform_key = self.platform_key_for(Some(opts.raw()));
        let available = opts.url_platforms();
        if available.is_empty() {
            jdx_err::err!("Http backend requires 'url' option")
        } else {
            jdx_err::err!(
                "No URL for platform {platform_key}. Available: {}. \
                 Provide 'url' or add 'platforms.{platform_key}.url'",
                available.join(", ")
            )
        }
    }

    // -------------------------------------------------------------------------
    // Cache path helpers
    // -------------------------------------------------------------------------

    /// Get the extraction cache used by installs opting into shared extraction.
    pub(crate) fn tarballs_dir() -> PathBuf {
        dirs::DATA.join(HTTP_TARBALLS_DIR)
    }

    /// Get the path to a specific cache entry
    fn cache_path(cache_dir: &Path, cache_key: &str) -> PathBuf {
        cache_dir.join(cache_key)
    }

    /// Remove an install entry without following an existing symlink. This is
    /// needed when migrating an install from a cache symlink to a real directory.
    fn remove_install_path(path: &Path) -> Result<()> {
        if path
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            std::fs::remove_file(path)?;
        } else {
            file::remove_all(path)?;
        }
        Ok(())
    }

    /// Get the path to the metadata file for a cache entry
    fn metadata_path(cache_dir: &Path, cache_key: &str) -> PathBuf {
        Self::cache_path(cache_dir, cache_key).join(METADATA_FILE)
    }

    /// Name for a staging directory next to a cache or install entry. The cache key
    /// is hashed rather than embedded: it can already be over 220 bytes, and adding a
    /// prefix, pid and timestamp to it overflows the 255-byte `NAME_MAX`.
    fn tmp_dir_name(prefix: &str, cache_key: &str) -> Result<String> {
        // Installs can unpack the same download into the same directory within
        // a millisecond, from one process or from hosts sharing the directory,
        // so the pid and time are not enough.
        Ok(format!(
            "{prefix}-{}-{}-{}-{}",
            hash::hash_blake3_to_str(cache_key),
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
            ::rand::random::<u32>()
        ))
    }

    /// Check if a cache entry exists and is valid
    fn is_cached(cache_dir: &Path, cache_key: &str) -> bool {
        Self::cache_path(cache_dir, cache_key).exists()
            && Self::metadata_path(cache_dir, cache_key).exists()
    }

    // -------------------------------------------------------------------------
    // Cache key generation
    // -------------------------------------------------------------------------

    /// Generate a cache key based on file content and extraction options.
    /// `bin_path` is the rendered, checked `bin_path` option.
    fn cache_key(
        &self,
        file_path: &Path,
        opts: &HttpOptions<'_>,
        file_info: &FileInfo,
        strip_components: usize,
        bin_path: Option<&str>,
    ) -> Result<String> {
        let checksum = hash::file_hash_blake3(file_path, None)?;

        // Include extraction options that affect output structure
        // Note: bin_path is NOT included - handled at symlink time for deduplication
        let mut parts = vec![checksum];

        if file_info.format_affects_cache {
            parts.push(format!("format_{}", file_info.format));
        }

        // Raw files and compressed binaries are stored under their effective
        // executable name. Reusing different names would expose the first
        // install's filename on every subsequent cache hit.
        if file_info.format == file::ExtractionFormat::Raw || file_info.is_compressed_binary {
            let destination = self.dest_filename(file_path, file_info, opts)?;
            parts.push(format!("name_{}", hash::hash_blake3_to_str(&destination)));
        }

        if let Some(strip) = opts.strip_components() {
            parts.push(format!("strip_{strip}"));
        } else if strip_components > 0 {
            parts.push(format!("strip_{strip_components}"));
        }

        // Include rename_exe in cache key since it modifies the extracted content.
        // Use the raw value so the table form (multi-binary rename) is captured too;
        // `opts.rename_exe()` only stringifies the scalar form. `rename_cache_token`
        // keeps a readable name when it is path-safe and hashes anything else (the
        // table form, or a scalar with path separators / Windows-invalid characters)
        // so nothing unsafe reaches the cache directory name.
        if let Some(rename) = opts.rename_exe_value() {
            parts.push(format!("rename_{}", rename_cache_token(rename)));
            // When rename_exe is used, bin_path affects where the rename happens,
            // so different bin_path values result in different cached content.
            // The rendered path is what counts (`{{ version }}/bin` differs per
            // version), and it is hashed like rename_exe, so no path text reaches
            // the cache directory name.
            if let Some(bin_path) = bin_path {
                parts.push(format!("binpath_{}", hash::hash_blake3_to_str(bin_path)));
            }
        }

        // `.mise-bins` is written into the (possibly shared) extraction.
        if let Some(bins) = opts.filter_bins() {
            // The links point into the directory `bin_path` names.
            parts.push(format!(
                "filter_bins_{}",
                hash::hash_blake3_to_str(&format!(
                    "{}\n{}",
                    bins.join("\n"),
                    bin_path.unwrap_or_default()
                ))
            ));
        }

        if let Some(interpreter) = opts.windows_script_interpreter() {
            parts.push(format!(
                "windows_script_interpreter_{}",
                hash::hash_blake3_to_str(&interpreter)
            ));
        }

        let mut key = parts.join("_");
        // The key names a cache directory. With rename_exe and bin_path it reaches
        // 279 bytes, over the 255-byte NAME_MAX, so long keys are replaced by their hash.
        if key.len() > MAX_CACHE_KEY_LEN {
            key = hash::hash_blake3_to_str(&key);
        }
        debug!("Cache key: {}", key);
        Ok(key)
    }

    fn cache_plan(
        &self,
        file_path: &Path,
        effective_filename: Option<&str>,
        opts: &HttpOptions<'_>,
        bin_path: Option<&str>,
    ) -> Result<CachePlan> {
        let file_info = FileInfo::new(file_path, effective_filename, opts);
        let strip_components = self.effective_strip_components(file_path, &file_info, opts)?;
        let key = self.cache_key(file_path, opts, &file_info, strip_components, bin_path)?;

        Ok(CachePlan {
            key,
            file_info,
            strip_components,
        })
    }

    fn effective_strip_components(
        &self,
        file_path: &Path,
        file_info: &FileInfo,
        opts: &HttpOptions<'_>,
    ) -> Result<usize> {
        let mut strip_components: Option<usize> = opts
            .strip_components()
            .map(|s| {
                s.parse::<usize>()
                    .map_err(|_| jdx_err::err!("Invalid strip_components value: {s}"))
            })
            .transpose()?;

        // Auto-detect strip_components=1 for single-directory archives
        if strip_components.is_none()
            && !file_info.is_compressed_binary
            && file_info.format != file::ExtractionFormat::Raw
            && opts.bin_path().is_none()
            && file::should_strip_components(file_path, file_info.format).unwrap_or(false)
        {
            debug!("Auto-detected single directory archive, using strip_components=1");
            strip_components = Some(1);
        }

        Ok(strip_components.unwrap_or(0))
    }

    // -------------------------------------------------------------------------
    // Filename determination
    // -------------------------------------------------------------------------

    /// Determine the destination filename for a raw file or compressed binary.
    /// `bin` accepts safe relative paths; `rename_exe` must be a plain filename.
    /// Both reject parent traversal and absolute paths outside the extraction directory.
    fn dest_filename(
        &self,
        file_path: &Path,
        file_info: &FileInfo,
        opts: &HttpOptions<'_>,
    ) -> Result<String> {
        let source_name = if file_info.is_compressed_binary {
            file_info.decompressed_name()
        } else {
            file_path.file_name().unwrap().to_string_lossy().to_string()
        };

        // Check for explicit bin name first
        if let Some(bin_name) = opts.bin() {
            ensure_safe_relative_bin_path("bin", &bin_name)?;
            return Ok(bin_name_for_download(&source_name, &bin_name));
        }
        if let Some(rename_to) = opts.rename_exe() {
            ensure_plain_bin_name("rename_exe", &rename_to)?;
            return Ok(rename_binary_name(&source_name, &rename_to));
        }

        // Auto-clean the binary name
        Ok(clean_binary_name(&source_name, Some(&self.ba.tool_name)))
    }

    // -------------------------------------------------------------------------
    // Extraction type detection
    // -------------------------------------------------------------------------

    /// Reconstruct the extraction result from the options included in the cache key.
    fn extraction_type_from_cache(
        &self,
        file_path: &Path,
        file_info: &FileInfo,
        opts: &HttpOptions<'_>,
    ) -> Result<ExtractionType> {
        if !file_info.is_compressed_binary && file_info.format != file::ExtractionFormat::Raw {
            return Ok(ExtractionType::Archive);
        }

        // The cache key includes this exact filename, including nested paths.
        // Listing immediate children would mistake a parent directory for the file.
        Ok(ExtractionType::RawFile {
            filename: self.dest_filename(file_path, file_info, opts)?,
        })
    }

    // -------------------------------------------------------------------------
    // Extraction
    // -------------------------------------------------------------------------

    /// Extract artifact to cache with atomic rename
    fn extract_to_cache(
        &self,
        tv: &ToolVersion,
        cache: CacheTarget<'_>,
        file_path: &Path,
        url: &str,
        opts: &HttpOptions<'_>,
        pr: Option<&dyn SingleReport>,
    ) -> Result<ExtractionType> {
        let cache_path = Self::cache_path(cache.dir, &cache.plan.key);

        // Ensure parent directory exists
        file::create_dir_all(cache.dir)?;

        // Create unique temp directory for atomic extraction
        let tmp_path = cache.dir.join(Self::tmp_dir_name(".tmp", &cache.plan.key)?);

        // Clean up any stale temp directory
        if tmp_path.exists() {
            let _ = file::remove_all(&tmp_path);
        }

        // Every path out of here from now on removes the temp directory it
        // created. The name carries this process's pid and the millisecond it
        // started, so nothing else will ever match it and the cleanup above can
        // never reclaim what an earlier run left behind — a failure that walks
        // away leaves a hash-named directory beside the real entries for good.
        // `extract_to_install_path` already does this; this is the same shape.
        // Cleanup errors are dropped rather than returned so they cannot hide
        // the failure that caused them.
        let extraction_type =
            match self.extract_artifact(tv, &tmp_path, file_path, cache.plan, opts, pr) {
                std::result::Result::Ok(extraction_type) => extraction_type,
                Err(err) => {
                    let _ = file::remove_all(&tmp_path);
                    return Err(err);
                }
            };

        // Atomic replace
        if cache_path.exists()
            && let Err(err) = file::remove_all(&cache_path)
        {
            let _ = file::remove_all(&tmp_path);
            return Err(err);
        }
        if let Err(err) = file::rename(&tmp_path, &cache_path) {
            let _ = file::remove_all(&tmp_path);
            return Err(err);
        }

        // Write metadata
        self.write_metadata(cache.dir, &cache.plan.key, url, file_path, opts)?;

        Ok(extraction_type)
    }

    /// Extract directly into the installation's own directory.
    /// The temporary directory lives next to the destination so the final rename
    /// is atomic and the installation does not depend on shared extraction storage.
    fn extract_to_install_path(
        &self,
        tv: &ToolVersion,
        file_path: &Path,
        cache_plan: &CachePlan,
        opts: &HttpOptions<'_>,
        pr: Option<&dyn SingleReport>,
    ) -> Result<()> {
        let install_path = Self::install_path_for(tv, &cache_plan.key);
        let parent = install_path
            .parent()
            .ok_or_else(|| jdx_err::err!("HTTP install path must have a parent"))?;
        file::create_dir_all(parent)?;
        let tmp_path = parent.join(Self::tmp_dir_name(".mise-tmp", &cache_plan.key)?);
        file::remove_all(&tmp_path)?;

        let extract_path = if matches!(cache_plan.file_info.format, file::ExtractionFormat::Raw)
            || cache_plan.file_info.is_compressed_binary
        {
            opts.bin_path()
                .map(|path| render_bin_path(&path, tv))
                .transpose()?
                .map(|path| tmp_path.join(path))
                .unwrap_or_else(|| tmp_path.clone())
        } else {
            tmp_path.clone()
        };

        if let Err(err) = self.extract_artifact(tv, &extract_path, file_path, cache_plan, opts, pr)
        {
            let _ = file::remove_all(&tmp_path);
            return Err(err);
        }

        if let Err(err) = Self::remove_install_path(&install_path) {
            let _ = file::remove_all(&tmp_path);
            return Err(err);
        }
        if let Err(err) = file::rename(&tmp_path, &install_path) {
            let _ = file::remove_all(&tmp_path);
            return Err(err);
        }
        Ok(())
    }

    /// Extract a single artifact to the given directory
    fn extract_artifact(
        &self,
        tv: &ToolVersion,
        dest: &Path,
        file_path: &Path,
        cache_plan: &CachePlan,
        opts: &HttpOptions<'_>,
        pr: Option<&dyn SingleReport>,
    ) -> Result<ExtractionType> {
        file::create_dir_all(dest)?;

        if cache_plan.file_info.is_compressed_binary {
            self.extract_compressed_binary(dest, file_path, &cache_plan.file_info, opts, pr)
        } else if cache_plan.file_info.format == file::ExtractionFormat::Raw {
            self.extract_raw_file(dest, file_path, &cache_plan.file_info, opts, pr)
        } else {
            self.extract_archive(tv, dest, file_path, cache_plan, opts, pr)
        }
    }

    /// Extract a compressed binary (gz, xz, bz2, zst)
    fn extract_compressed_binary(
        &self,
        dest: &Path,
        file_path: &Path,
        file_info: &FileInfo,
        opts: &HttpOptions<'_>,
        pr: Option<&dyn SingleReport>,
    ) -> Result<ExtractionType> {
        let filename = self.dest_filename(file_path, file_info, opts)?;
        let dest_file = dest.join(&filename);

        // Report extraction progress (no bytes - we don't know total for extraction)
        if let Some(pr) = pr {
            pr.set_message(format!("extract {}", file_info.file_name()));
        }

        file::decompress_file(file_path, &dest_file, file_info.format)?;

        file::make_executable(&dest_file)?;
        Ok(ExtractionType::RawFile { filename })
    }

    /// Extract a raw (uncompressed) file
    fn extract_raw_file(
        &self,
        dest: &Path,
        file_path: &Path,
        file_info: &FileInfo,
        opts: &HttpOptions<'_>,
        pr: Option<&dyn SingleReport>,
    ) -> Result<ExtractionType> {
        let filename = self.dest_filename(file_path, file_info, opts)?;
        let dest_file = dest.join(&filename);

        // Report extraction progress (no bytes - we don't know total for extraction)
        if let Some(pr) = pr {
            pr.set_message(format!("extract {}", file_info.file_name()));
        }

        if let Some(parent) = dest_file.parent() {
            file::create_dir_all(parent)?;
        }
        file::copy(file_path, &dest_file)?;

        file::make_executable(&dest_file)?;
        write_windows_script_launcher(&dest_file, opts.windows_script_interpreter())?;
        Ok(ExtractionType::RawFile { filename })
    }

    /// Extract an archive (tar, zip, etc.)
    fn extract_archive(
        &self,
        tv: &ToolVersion,
        dest: &Path,
        file_path: &Path,
        cache_plan: &CachePlan,
        opts: &HttpOptions<'_>,
        pr: Option<&dyn SingleReport>,
    ) -> Result<ExtractionType> {
        let extract_opts = file::ExtractOptions {
            strip_components: cache_plan.strip_components,
            pr,
            preserve_mtime: false,
        };

        file::extract_archive(file_path, dest, cache_plan.file_info.format, &extract_opts)?;
        // rename_exe below renames by name, which would follow a link the
        // archive shipped out of the extraction directory.
        file::ensure_symlinks_stay_within(dest)?;

        // Handle rename_exe option for archives
        if let Some(rename_value) = opts.rename_exe_value() {
            // When bin_path is not explicitly set, auto-detect bin/ subdirectory to match
            // the same logic used by discover_bin_paths() for PATH construction
            let search_dir = if let Some(bin_path_template) = opts.bin_path() {
                let bin_path = render_bin_path(&bin_path_template, tv)?;
                dest.join(&bin_path)
            } else {
                // Case-aware, as in discover_bin_paths: a `Bin` only Windows
                // finds stops `mise lock` from recording a Windows digest.
                let bin_dir = dest.join("bin");
                if crate::backend::static_helpers::exists(&bin_dir) && bin_dir.is_dir() {
                    bin_dir
                } else {
                    dest.to_path_buf()
                }
            };
            // rsplit('/') always yields at least one element (the full string if no delimiter)
            let tool_name = self.ba.tool_name.rsplit('/').next().unwrap();
            apply_rename_exe(&search_dir, rename_value, Some(tool_name))?;
        }

        Ok(ExtractionType::Archive)
    }

    /// Write cache metadata file
    fn write_metadata(
        &self,
        cache_dir: &Path,
        cache_key: &str,
        url: &str,
        file_path: &Path,
        opts: &HttpOptions<'_>,
    ) -> Result<()> {
        // The URL is rendered, so a credential templated in from the
        // environment is in it by now, and this file is part of the install
        // tree (and of an image `mise oci build` makes).
        let metadata = CacheMetadata {
            url: strip_credentials_in_value(url).into_owned(),
            checksum: opts.checksum(),
            size: file_path.metadata()?.len(),
            extracted_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            platform: self.platform_key_for(Some(opts.raw())),
        };

        let json = serde_json::to_string_pretty(&metadata)?;
        file::write(Self::metadata_path(cache_dir, cache_key), json)?;
        Ok(())
    }

    /// [`Self::strip_metadata_credentials`] on an extraction that is about to
    /// be reused. The reuse goes ahead when the rewrite fails: the metadata
    /// may not be JSON, or the cache may belong to another user and be
    /// read-only. The message names no URL, since the URL is what holds the
    /// credential.
    fn strip_reused_metadata_credentials(cache_dir: &Path, cache_key: &str) {
        if let Err(err) = Self::strip_metadata_credentials(cache_dir, cache_key) {
            debug!("left the metadata of cached extraction {cache_key} as it was: {err}");
        }
    }

    /// Rewrite the metadata of a reused extraction whose URL still holds a
    /// credential, as [`Self::write_metadata`] would have stored it. An
    /// extraction is reused without its metadata being written again, and
    /// one made by an earlier mise recorded the URL as it was. Nothing is
    /// written when the URL holds no credential.
    fn strip_metadata_credentials(cache_dir: &Path, cache_key: &str) -> Result<()> {
        let path = Self::metadata_path(cache_dir, cache_key);
        let mut metadata: serde_json::Value = serde_json::from_str(&file::read_to_string(&path)?)?;
        let Some(url) = metadata.get("url").and_then(|url| url.as_str()) else {
            return Ok(());
        };
        let stripped = strip_credentials_in_value(url);
        if stripped == url {
            return Ok(());
        }
        metadata["url"] = stripped.into_owned().into();
        file::write(&path, serde_json::to_string_pretty(&metadata)?)?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Symlink creation
    // -------------------------------------------------------------------------

    /// Return the single path component used for the HTTP install symlink.
    fn install_version_name(tv: &ToolVersion, cache_key: &str) -> String {
        if tv.version == "latest" {
            Self::content_version_name(cache_key)
        } else if tv.version.is_empty() {
            "_implicit".to_string()
        } else {
            Self::sanitize_install_version_name(&tv.version, tv.tv_pathname())
        }
    }

    /// Return the absolute path where the HTTP install symlink should live.
    fn install_path_for(tv: &ToolVersion, cache_key: &str) -> PathBuf {
        if tv.install_path_is_exact
            && let Some(install_path) = &tv.install_path
        {
            return install_path.clone();
        }
        let tool_dir = tv
            .install_path
            .as_ref()
            .and_then(|path| path.parent())
            .unwrap_or(tv.ba().installs_path());
        tool_dir.join(Self::install_version_name(tv, cache_key))
    }

    /// Return the install path later lookups should check for this HTTP tool.
    fn lookup_install_path(tv: &ToolVersion) -> PathBuf {
        if let Some(path) = &tv.install_path {
            return path.clone();
        }
        if tv.version == "latest" {
            tv.install_path()
        } else {
            let pathname = Self::install_version_name(tv, "");
            env::find_in_shared_installs(
                tv.ba().installs_path().join(&pathname),
                &tv.ba().tool_dir_name(),
                &pathname,
            )
        }
    }

    /// Return a deterministic content-derived version name for `latest` installs.
    fn content_version_name(cache_key: &str) -> String {
        let short = &cache_key[..7.min(cache_key.len())];
        if short.is_empty() {
            "_implicit".to_string()
        } else {
            short.to_string()
        }
    }

    /// Sanitize a requested version into a path component without collapsing identities.
    fn sanitize_install_version_name(raw_version: &str, version_name: String) -> String {
        let sanitized = match version_name.replace('\\', "-").as_str() {
            "." => "_".to_string(),
            ".." => "__".to_string(),
            name => name.to_string(),
        };
        if sanitized == raw_version {
            sanitized
        } else {
            let hash = hash::hash_sha256_to_str(raw_version);
            format!("{}-{}", sanitized, &hash[..7])
        }
    }

    /// Create install symlink(s) from install directory to cache
    fn create_install_symlink(
        &self,
        tv: &ToolVersion,
        cache_dir: &Path,
        cache_key: &str,
        extraction_type: &ExtractionType,
        opts: &HttpOptions<'_>,
    ) -> Result<()> {
        let cache_path = Self::cache_path(cache_dir, cache_key);

        // Determine version name for install path
        let install_path = Self::install_path_for(tv, cache_key);

        // Clean up existing install
        Self::remove_install_path(&install_path)?;
        if let Some(parent) = install_path.parent() {
            file::create_dir_all(parent)?;
        }

        // Handle raw files with bin_path specially for deduplication
        if let ExtractionType::RawFile { filename } = extraction_type
            && let Some(bin_path_template) = opts.bin_path()
        {
            let bin_path = render_bin_path(&bin_path_template, tv)?;
            let dest_dir = install_path.join(&bin_path);
            file::create_dir_all(&dest_dir)?;

            let cached_file = cache_path.join(filename);
            let install_file = dest_dir.join(filename);
            if let Some(parent) = install_file.parent() {
                file::create_dir_all(parent)?;
            }
            // Not `make_symlink`: the target here is a *file*, and on Windows
            // that goes through `junction::create`, which builds a directory
            // reparse point. It succeeds and leaves a link that cannot be
            // resolved — the install looks fine and the binary will not run.
            // `make_symlink_or_copy` is what the rest of the codebase uses for a
            // file that has to be executable at the link path (swift, github,
            // conda and aqua all do). On Windows it copies, which would store
            // the file twice, so hard link there and copy only when the two
            // paths are on different volumes or the filesystem has no hard
            // links. Elsewhere it symlinks.
            #[cfg(windows)]
            file::hard_link_or_copy(&cached_file, &install_file)?;
            #[cfg(not(windows))]
            file::make_symlink_or_copy(&cached_file, &install_file)?;
            return Ok(());
        }

        // Default: symlink entire install path to cache
        file::make_symlink(&cache_path, &install_path)?;
        Ok(())
    }

    /// Create additional symlink for latest versions
    fn create_version_alias_symlink(&self, tv: &ToolVersion, cache_key: &str) -> Result<()> {
        if tv.version != "latest" || tv.install_path_is_exact {
            return Ok(());
        }

        let content_path = Self::install_path_for(tv, cache_key);
        let tool_dir = content_path
            .parent()
            .ok_or_else(|| jdx_err::err!("HTTP install path must have a parent"))?;
        let original_path = tool_dir.join(&tv.version);

        Self::remove_install_path(&original_path)?;
        if let Some(parent) = original_path.parent() {
            file::create_dir_all(parent)?;
        }

        file::make_symlink(&content_path, &original_path)?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Checksum verification
    // -------------------------------------------------------------------------

    /// Verify or generate checksum for lockfile support
    fn verify_checksum(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
        file_path: &Path,
    ) -> Result<()> {
        let settings = Settings::get();
        let filename = file_path.file_name().unwrap().to_string_lossy();
        let lockfile_enabled = settings.lockfile_enabled();

        let platform_key = self.platform_key_for(Some(&tv.request.options()));
        let platform_info = tv.lock_platforms.entry(platform_key).or_default();

        // Verify or generate checksum
        if let Some(checksum) = &platform_info.checksum {
            ctx.pr.set_message(format!("checksum {filename}"));
            let (algo, check) = checksum
                .split_once(':')
                .ok_or_else(|| jdx_err::err!("Invalid checksum format: {checksum}"))?;
            hash::ensure_checksum(file_path, check, Some(ctx.pr.as_ref()), algo)?;
        } else if lockfile_enabled {
            ctx.pr.set_message(format!("generate checksum {filename}"));
            let h = hash::file_hash_blake3(file_path, Some(ctx.pr.as_ref()))?;
            platform_info.checksum = Some(format!("blake3:{h}"));
        }

        // Verify or record size
        if let Some(expected_size) = platform_info.size {
            ctx.pr.set_message(format!("verify size {filename}"));
            let actual_size = file_path.metadata()?.len();
            if actual_size != expected_size {
                return Err(jdx_err::err!(
                    "Size mismatch for {filename}: expected {expected_size}, got {actual_size}"
                ));
            }
        } else if lockfile_enabled {
            platform_info.size = Some(file_path.metadata()?.len());
        }

        Ok(())
    }

    // -------------------------------------------------------------------------
    // Version listing
    // -------------------------------------------------------------------------

    /// Refuses, in safe mode, to evaluate the expression option `key` of a tool that
    /// project config requests. Nothing limits the memory or time an expression takes
    /// (`0..40000000` alone is an array of that many values), and safe mode loads project
    /// config nobody reviewed. The registry's own expression for the tool still runs, and
    /// so does every expression of a tool that only global or system config declares, or
    /// that the user named only on the command line or in their environment.
    fn ensure_safe_expr(&self, key: &str, expr: &str) -> Result<()> {
        if Settings::safe_mode()
            && crate::config::is_safe_mode_project_tool(&self.ba)
            && self.ba.registry_opts().get(key) != Some(expr)
        {
            Settings::ensure_not_safe(&format!("evaluating {key} of {}", self.ba.short))?;
        }
        Ok(())
    }

    /// `headers` for the request to `url` that the `key` option, written as `template`, makes,
    /// or none where `scope` keeps them from it.
    fn headers_in_scope(
        &self,
        scope: &HeaderScope,
        headers: HeaderMap,
        key: &str,
        template: &str,
        url: &str,
    ) -> HeaderMap {
        if headers.is_empty() || scope.sends_to(template, url) {
            return headers;
        }
        let host = url::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .unwrap_or_else(|| "its host".to_string());
        debug!(
            "{}: not sending `headers` to {host} for {key}: that URL is the registry's, and \
             the URL options this tool sets are on other origins",
            self.ba.short
        );
        HeaderMap::new()
    }

    /// Fetch versions from version_list_url if configured, with release dates from
    /// `version_date_expr` when it is set.
    async fn fetch_versions(&self, config: &Arc<Config>) -> Result<Vec<VersionInfo>> {
        let raw_opts = config.get_tool_opts_with_overrides(&self.ba).await?;
        let opts = HttpOptions::new(&raw_opts);

        let url = match opts.version_list_url() {
            Some(url) => url.to_string(),
            None => return Ok(vec![]),
        };

        let regex = opts.version_regex();
        let json_path = opts.version_json_path();
        let version_expr = opts.version_expr();
        for (key, expr) in [
            ("version_expr", version_expr),
            ("version_date_expr", opts.version_date_expr()),
            ("version_date_next_expr", opts.version_date_next_expr()),
        ] {
            if let Some(expr) = expr {
                self.ensure_safe_expr(key, expr)?;
            }
        }

        let headers = opts.headers(None)?;
        let scope = HeaderScope::new(&raw_opts, &self.ba.registry_opts());
        let list_headers =
            self.headers_in_scope(&scope, headers.clone(), "version_list_url", &url, &url);
        let (versions, body) = version_list::fetch_versions_with_body(
            &url,
            &list_headers,
            regex,
            json_path,
            version_expr,
        )
        .await?;

        let dates = if let Some(date_expr) = opts.version_date_expr() {
            let bodies = match opts.version_date_url() {
                Some(date_url) => {
                    let date_headers = self.headers_in_scope(
                        &scope,
                        headers,
                        "version_date_url",
                        date_url,
                        date_url,
                    );
                    version_list::fetch_date_sources(
                        date_url,
                        opts.version_date_next_expr(),
                        &date_headers,
                    )
                    .await?
                }
                None if opts.version_date_next_expr().is_some() => {
                    bail!("`version_date_next_expr` requires `version_date_url`")
                }
                None => vec![body],
            };
            version_list::eval_version_dates(date_expr, &bodies, &versions)
                .wrap_err_with(|| format!("failed to evaluate version_date_expr for {}", self.ba))?
        } else if opts.version_date_url().is_some() || opts.version_date_next_expr().is_some() {
            bail!("`version_date_url` and `version_date_next_expr` require `version_date_expr`");
        } else {
            HashMap::new()
        };

        Ok(versions
            .into_iter()
            .map(|version| VersionInfo {
                created_at: dates.get(&version).cloned(),
                version,
                ..Default::default()
            })
            .collect())
    }

    // -------------------------------------------------------------------------
    // Cross-platform lock resolution
    // -------------------------------------------------------------------------

    /// Resolve the artifact URL for a target platform during `mise lock`.
    /// Renders `os()`/`arch()` for the target rather than the host.
    /// Returns the URL as written, and as rendered.
    fn lock_url_for_target(
        &self,
        opts: &HttpOptions<'_>,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Option<(String, String)> {
        opts.url_for_target(target).map(|template| {
            let url = template_string_for_target(&template, tv, target);
            (template, url)
        })
    }

    /// Resolve a published checksum for a target platform without downloading
    /// the artifact. Tries, in order: a checksum configured directly for the
    /// platform, a manifest evaluated via `checksum_expr`, a SHASUMS file keyed
    /// by filename, then an individual checksum file. Returns `None`
    /// (best-effort) when no published checksum is available.
    async fn resolve_lock_checksum(
        &self,
        opts: &HttpOptions<'_>,
        tv: &ToolVersion,
        target: &PlatformTarget,
        url: &str,
    ) -> Option<String> {
        // 1. Checksum declared directly for this platform.
        if let Some(checksum) = opts.checksum_for_target(target) {
            return Some(checksum);
        }

        // 2. Fetch from a declared checksum source.
        let checksum_url_template = opts.checksum_url_for_target(target)?;
        let checksum_url = template_string_for_target(&checksum_url_template, tv, target);
        let filename = get_filename_from_url(url);
        let headers = match opts.headers_for_target(Some(tv.version.as_str()), target) {
            Ok(headers) => headers,
            Err(e) => {
                debug!(
                    "{}",
                    checksum_source_failure("build headers for", &checksum_url, &e)
                );
                return None;
            }
        };
        let headers = self.headers_in_scope(
            &HeaderScope::new(opts.raw(), &tv.ba().registry_opts()),
            headers,
            "checksum_url",
            &checksum_url_template,
            &checksum_url,
        );

        // 2a. Manifest with an extraction expression. The expression returns an
        // `algo:hash` string. The manifest is the same across platforms, so use
        // the cached fetch.
        if let Some(expr) = opts.checksum_expr() {
            let body = match HTTP
                .get_text_cached_with_headers(&checksum_url, &headers)
                .await
            {
                Ok(body) => body,
                Err(e) => {
                    debug!(
                        "{}",
                        checksum_source_failure("fetch checksum manifest", &checksum_url, &e)
                    );
                    return None;
                }
            };
            let vars = [
                ("version", tv.version.as_str()),
                ("os", target.os_name()),
                ("arch", target.arch_name()),
                ("url", url),
                ("filename", filename.as_str()),
            ];
            return eval_checksum_expr(expr, &body, &vars);
        }

        // 2b. Checksum file: a SHASUMS list (filename match) first, then an
        // individual checksum file. The algorithm is detected from its name.
        if let Some(checksum) =
            fetch_checksum_from_shasums_with_headers(&checksum_url, &filename, &headers).await
        {
            return Some(checksum);
        }
        // A SHASUMS list that has entries but none matching our artifact is a
        // naming mismatch, not an individual checksum file. Falling back to the
        // individual-file scan would return the first hash in the list — another
        // platform's checksum — and silently lock it. Bail so the platform is
        // reported unresolved instead.
        if shasums_has_entries(&checksum_url, &headers).await {
            debug!(
                "checksum_url {checksum_url} is a SHASUMS list with no entry for {filename}; \
                 not falling back to a first-hash scan"
            );
            return None;
        }
        let file_algo = crate::backend::asset_matcher::detect_checksum_algorithm(
            &get_filename_from_url(&checksum_url),
        );
        fetch_checksum_from_file_with_headers(&checksum_url, &file_algo, &headers).await
    }
}

fn windows_script_launcher(script: &Path, interpreter: &str) -> Result<(PathBuf, String)> {
    ensure_plain_bin_name("windows_script_interpreter", interpreter)?;
    if interpreter.is_empty()
        || !interpreter
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        jdx_err::bail!(
            "windows_script_interpreter: {interpreter:?} must be a plain executable name"
        );
    }
    let filename = script
        .file_name()
        .and_then(|filename| filename.to_str())
        .ok_or_else(|| jdx_err::err!("Windows script launcher requires a UTF-8 file name"))?;
    ensure_plain_bin_name("windows script", filename)?;
    if filename.is_empty()
        || !filename
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        jdx_err::bail!("Windows script file name {filename:?} contains unsupported characters");
    }
    let launcher = script.with_file_name(format!("{filename}.cmd"));
    let body = format!("@echo off\r\n{interpreter} \"%~dp0{filename}\" %*\r\n");
    Ok((launcher, body))
}

/// Write the `.cmd` launcher a Windows install runs `script` through, when
/// it has an interpreter and the install is laid out for Windows: on Windows,
/// and when `mise lock` lays out a Windows install on another host.
fn write_windows_script_launcher(script: &Path, interpreter: Option<String>) -> Result<()> {
    let Some(interpreter) =
        interpreter.filter(|_| crate::backend::static_helpers::unpacks_for_windows())
    else {
        return Ok(());
    };
    let (launcher, body) = windows_script_launcher(script, &interpreter)?;
    file::write(launcher, body)
}

/// The first of `dirs` that holds `name`, by the case-aware `exists`: a
/// `filter_bins` name that matches a file only by case, which Windows finds
/// and this host does not, stops `mise lock` from recording a Windows digest.
fn find_bin_source(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(name))
        .find(|src| crate::backend::static_helpers::exists(src))
}

/// The file a `.mise-bins` entry for `src` is made from. A Windows entry is a
/// copy, which cannot dangle, and its source record has to be spelled through
/// the install path, so only an install laid out for elsewhere resolves the
/// link; `mise lock` lays out a Windows install as Windows does on any host.
/// `bin_path = "."` leaves `.` components, which a source record rejects.
fn mise_bins_source(src: PathBuf) -> PathBuf {
    if crate::backend::static_helpers::unpacks_for_windows() {
        src.components()
            .filter(|c| !matches!(c, std::path::Component::CurDir))
            .collect::<PathBuf>()
    } else {
        dunce::canonicalize(&src).unwrap_or(src)
    }
}

/// Returns install-time-only option keys for HTTP backend.
pub(crate) fn install_time_option_keys() -> Vec<String> {
    vec![
        "url".into(),
        "checksum".into(),
        "version_list_url".into(),
        "version_regex".into(),
        "version_json_path".into(),
        "version_expr".into(),
        "version_date_url".into(),
        "version_date_next_expr".into(),
        "version_date_expr".into(),
        "format".into(),
        "rename_exe".into(),
        "windows_script_interpreter".into(),
        "checksum_url".into(),
        "checksum_expr".into(),
        "headers".into(),
        "headers_forward".into(),
    ]
}

#[async_trait]
impl Backend for HttpBackend {
    fn version_order(&self, opts: &ToolVersionOptions) -> Result<VersionOrder> {
        VersionOrder::from_options_or(opts, self.ba.registry_version_order().unwrap_or_default())
    }

    fn option_spec(&self) -> Option<crate::backend::OptionSpec> {
        Some(crate::backend::OptionSpec::with_platforms(
            &["tool_http_options"],
            &["tool_http_platforms"],
        ))
    }

    fn get_type(&self) -> BackendType {
        BackendType::Http
    }

    fn configured_lock_url(&self, tv: &ToolVersion, target: &PlatformTarget) -> Option<String> {
        let raw_opts = tv.request.options();
        let opts = HttpOptions::new(&raw_opts);
        // Unknown, not different, where the template does not render.
        try_template_string_for_target(&opts.url_for_target(target)?, tv, target)
    }

    fn configured_lock_checksum(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Option<String> {
        HttpOptions::new(&tv.request.options()).checksum_for_target(target)
    }

    /// A URL template that picks its build with `avx2()` or `libc()` downloads a
    /// different artifact on a no-AVX2 host, so the lockfile key carries the
    /// `baseline` qualifier the way `mise lock` writes it for that variant.
    fn get_platform_key(&self) -> String {
        self.platform_key_for(None)
    }

    fn get_platform_key_for_request(&self, request: &ToolRequest) -> String {
        self.platform_key_for(Some(&request.options()))
    }

    fn platform_variants(&self, platform: &Platform) -> Vec<Platform> {
        self.variants_for(None, platform)
    }

    fn platform_variants_for(&self, tv: &ToolVersion, platform: &Platform) -> Vec<Platform> {
        self.variants_for(Some(&tv.request.options()), platform)
    }

    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    fn mark_prereleases_from_version_pattern(&self) -> bool {
        true
    }

    fn remote_version_listing_tool_option_keys(&self) -> &'static [&'static str] {
        &[
            "version_list_url",
            "version_regex",
            "version_json_path",
            "version_expr",
            "version_date_url",
            "version_date_next_expr",
            "version_date_expr",
            "headers",
            "headers_forward",
        ]
    }

    /// Version discovery, and where a checksum is looked up when `mise lock` has none.
    /// Neither is consulted to install a concrete version from `url`.
    ///
    /// `bin_path` is not listed: it decides where a raw file or an archive lands in the
    /// install directory, not only which directory goes on PATH. Note that http installs
    /// keep the legacy layout, so this is not consulted for them today.
    fn identity_ignored_options(&self) -> &'static [&'static str] {
        &[
            "version_list_url",
            "version_regex",
            "version_json_path",
            "version_expr",
            "version_date_url",
            "version_date_next_expr",
            "version_date_expr",
            "checksum_url",
            "checksum_expr",
            "headers",
            "headers_forward",
        ]
    }

    async fn install_operation_count(&self, tv: &ToolVersion, _ctx: &InstallContext) -> usize {
        let raw_opts = tv.request.options();
        let opts = HttpOptions::new(&raw_opts);
        super::http_install_operation_count(
            opts.checksum().is_some(),
            &self.platform_key_for(Some(&tv.request.options())),
            tv,
        )
    }

    /// Options that affect which artifact is downloaded, resolved for the target
    /// platform so cross-platform lockfile entries match install-time lookups.
    fn resolve_lockfile_options(
        &self,
        request: &ToolRequest,
        target: &PlatformTarget,
    ) -> Result<BTreeMap<String, String>> {
        let raw_opts = request.options();
        let opts = HttpOptions::new(&raw_opts);
        let mut result = BTreeMap::new();
        if let Some(format) = opts.format_for_target(target) {
            result.insert("format".to_string(), format);
        }
        if let Some(strip) = opts.strip_components_for_target(target) {
            result.insert("strip_components".to_string(), strip);
        }
        if let Some(rename) = opts.rename_exe_for_target(target) {
            result.insert("rename_exe".to_string(), rename);
        }
        Ok(result)
    }

    /// A normal install extracts into its own directory. `shared_extraction`
    /// points that directory at a cache whose `metadata.json` changes with
    /// `extracted_at`, so a tree taken from it would not stay the same.
    fn records_install_tree(&self, tv: &ToolVersion) -> bool {
        let raw_opts = tv.request.options();
        let opts = HttpOptions::new(&raw_opts);
        tv.install_path_is_explicit || !opts.shared_extraction()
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
        let raw_opts = tv.request.options();
        let opts = HttpOptions::new(&raw_opts);
        if !self.records_install_tree(tv) {
            bail!(
                "{} uses shared_extraction, which this digest does not unpack yet",
                self.id()
            );
        }
        let mut tv = tv.clone();
        tv.install_path = Some(dest.to_path_buf());
        // `install_path_for` otherwise rewrites the destination to a sibling
        // named after the cache key, and lock would hash an empty directory.
        tv.install_path_is_exact = true;
        for_target(target, || {
            let file_info = FileInfo::new(artifact, None, &opts);
            // Without `format`, a URL whose file name says nothing can still
            // unpack as an archive when the download is redirected or named by
            // Content-Disposition. Lock only has the recorded URL's file name.
            if file_info.format == file::ExtractionFormat::Raw && opts.format().is_none() {
                bail!(
                    "{} unpacks {} from a URL whose file name does not say the format, which this digest does not unpack yet",
                    self.id(),
                    target.to_key()
                );
            }
            let bin_path = opts
                .bin_path()
                .map(|bin_path| render_bin_path(&bin_path, &tv))
                .transpose()?;
            let cache_plan = self.cache_plan(artifact, None, &opts, bin_path.as_deref())?;
            self.extract_to_install_path(&tv, artifact, &cache_plan, &opts, None)?;
            if let Some(bins) = opts.filter_bins() {
                self.create_symlink_bin_dir(&tv, &opts, bins)?;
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
        let opts = HttpOptions::new(&raw_opts);
        for_target(target, || {
            artifacts
                .iter()
                .map(|path| FileInfo::new(path, None, &opts).format)
                .collect()
        })
    }

    /// Resolve URL + published checksum for a target platform during `mise lock`,
    /// without downloading the artifact. Best-effort: a platform with no
    /// resolvable URL fails closed (`Err`) so the lock run reports it as skipped
    /// rather than writing nothing under a success count; a missing checksum
    /// yields a url-only entry.
    async fn resolve_lock_info(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        let raw_opts = tv.request.options();
        let opts = HttpOptions::new(&raw_opts);

        // Fail closed when the platform can't be resolved so the lock
        // orchestration reports it as skipped, rather than returning an empty
        // entry that is miscounted as a successful platform (see #7113).
        let Some((url_template, url)) = self.lock_url_for_target(&opts, tv, target) else {
            return Err(crate::errors::Error::UnsupportedTarget(format!(
                "no URL configured for {} on {}; skipping",
                self.ba.full(),
                target.to_key()
            ))
            .into());
        };

        // Refused here, since a checksum that cannot be resolved still writes a url-only
        // entry, but only where `resolve_lock_checksum` would evaluate it: a platform
        // with a pinned checksum, or with no checksum source, never reads the manifest.
        if opts.lock_evaluates_checksum_expr(target)
            && let Some(expr) = opts.checksum_expr()
        {
            self.ensure_safe_expr("checksum_expr", expr)?;
        }
        let mut checksum = self.resolve_lock_checksum(&opts, tv, target, &url).await;

        // A checksum source was configured but produced nothing for this target
        // (manifest miss, SHASUMS naming mismatch, unreachable file, ...). The
        // url-only entry is still written, but surface it so it isn't a silent
        // drop of checksum verification.
        if checksum.is_none() && opts.checksum_url_for_target(target).is_some() {
            if Settings::get().generate_lockfiles() {
                jdx_err::bail!(
                    "could not resolve the configured checksum for {} on {}",
                    self.ba.full(),
                    target.to_key()
                );
            }
            warn!(
                "could not resolve a checksum for {} on {}; locking the URL without checksum verification",
                self.ba.full(),
                target.to_key()
            );
        }

        // The lockfile is committed, so it names the artifact without the
        // credentials that fetch it. Installs take the URL from config.
        // `generate` would otherwise hash what the recorded URL serves, which
        // without the credentials is an authentication error, so a missing or
        // md5/sha1 checksum is settled here from the URL with its login and
        // the configured `headers`, which are sent but not recorded either.
        let headers = self.headers_in_scope(
            &HeaderScope::new(&raw_opts, &tv.ba().registry_opts()),
            opts.headers_for_target(Some(tv.version.as_str()), target)?,
            "url",
            &url_template,
            &url,
        );
        let headers =
            (!headers.is_empty()).then_some(crate::lockfile::DownloadHeaders::Client(headers));
        let lock_url = resolve_lock_url(&url, headers.as_ref(), &mut checksum).await?;

        Ok(PlatformInfo {
            download_url: crate::lockfile::LoginUrl::of(&url),
            download_headers: headers,
            url: Some(lock_url),
            checksum,
            ..Default::default()
        })
    }

    async fn _list_remote_versions(&self, config: &Arc<Config>) -> Result<Vec<VersionInfo>> {
        self.fetch_versions(config).await
    }

    /// An http tool with no URL for this platform cannot be installed, and the options say so
    /// without a single request. `--dry-run` used to answer "would install" for exactly the case
    /// the real install rejects on its first line.
    async fn verify_install_feasible(&self, _ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
        let raw_opts = tv.request.options();
        let opts = HttpOptions::new(&raw_opts);
        match opts.url() {
            // An install that safe mode refuses is not one `--dry-run` promises. The URL is
            // rendered only then: outside safe mode the policy can't refuse it, and the
            // template may run commands that only the install should run.
            Some(url) if Settings::safe_mode() => {
                local_artifact_url(&tv.request, &template_string(&url, tv)).map(|_| ())
            }
            Some(_) => Ok(()),
            None => Err(self.missing_url_error(&opts)),
        }
    }

    async fn install_version_(
        &self,
        ctx: &InstallContext,
        mut tv: ToolVersion,
    ) -> Result<ToolVersion> {
        let raw_opts = tv.request.options();
        let opts = HttpOptions::new(&raw_opts);

        // Get URL template
        let url_template = opts.url().ok_or_else(|| self.missing_url_error(&opts))?;
        // Check bin_path before anything is downloaded, extracted or keyed on it.
        let bin_path = opts
            .bin_path()
            .map(|bin_path| render_bin_path(&bin_path, &tv))
            .transpose()?;

        let url = template_string(&url_template, &tv);

        // Download
        let filename = get_filename_from_url(&url);
        let file_path = tv.download_path().join(&filename);

        // Record URL in lock platforms, without the credentials that fetch it
        let platform_key = self.platform_key_for(Some(&raw_opts));
        tv.lock_platforms
            .entry(platform_key.clone())
            .or_default()
            .url = Some(strip_url_credentials_in_value(&url).into_owned());

        // For lockfile checksum verification
        let settings = Settings::get();
        let lockfile_enabled = settings.lockfile_enabled();
        let has_lockfile_checksum = tv
            .lock_platforms
            .get(&platform_key)
            .and_then(|p| p.checksum.as_ref())
            .is_some();

        let mut pinned = pinned_checksum(&tv, &platform_key, opts.raw());

        // A published checksum (`checksum_url`) is the expected digest when nothing else
        // pins the download. Without this, an install with no `mise.lock` entry would
        // record the download's own digest and never compare it to the published one.
        //
        // Rendered for the platform the `url` and its headers are, not the one the lockfile
        // key names: that leaves out `baseline` where no URL calls `avx2()`, and a header may.
        let target = install_target();
        if pinned.is_none()
            && !has_lockfile_checksum
            && opts.checksum_url_for_target(&target).is_some()
        {
            ctx.pr.set_message(format!("resolve checksum {filename}"));
            if let Some(expr) = opts.checksum_expr() {
                self.ensure_safe_expr("checksum_expr", expr)?;
            }
            let published = self
                .resolve_lock_checksum(&opts, &tv, &target, &url)
                .await
                .ok_or_else(|| {
                    jdx_err::err!(
                        "could not resolve the checksum from checksum_url for {} on {}",
                        self.ba.full(),
                        platform_key
                    )
                })?;
            if let Some(platform_info) = tv.lock_platforms.get_mut(&platform_key) {
                platform_info.checksum = Some(published.clone());
            }
            pinned = Some(published);
        }

        let download = match local_artifact_path(&tv.request, &url)? {
            Some(src) => {
                ctx.pr.set_message(format!("copy {filename}"));
                if let Some(parent) = file_path.parent() {
                    file::create_dir_all(parent)?;
                }
                file::run_blocking(|| file::copy(&src, &file_path))?;
                DownloadFileMetadata::default()
            }
            None => {
                ctx.pr.set_message(format!("download {filename}"));
                let headers = self.headers_in_scope(
                    &HeaderScope::new(&raw_opts, &tv.ba().registry_opts()),
                    opts.headers(Some(tv.version.as_str()))?,
                    "url",
                    &url_template,
                    &url,
                );
                if headers.is_empty() {
                    HTTP.download_file_linked(
                        &url,
                        &file_path,
                        &crate::http::host_auth_headers(&reqwest::Url::parse(&url)?)?,
                        pinned.as_deref(),
                        Some(ctx.pr.as_ref()),
                    )
                    .await?
                } else {
                    // Keep the automatic host token; configured headers override it.
                    let headers =
                        crate::http::with_host_auth(&reqwest::Url::parse(&url)?, &headers)?;
                    HTTP.download_file_linked(
                        &url,
                        &file_path,
                        &headers,
                        pinned.as_deref(),
                        Some(ctx.pr.as_ref()),
                    )
                    .await?
                }
            }
        };

        // Verify artifact (checksum if provided)
        if opts.checksum().is_some() {
            ctx.pr.next_operation();
        }
        verify_artifact(&tv, &file_path, opts.raw(), Some(ctx.pr.as_ref()))?;

        // Verify/generate lockfile checksum (before extraction for security). A rejected
        // download must never reach `install_path_for`, which is not always the
        // `tv.install_path()` the caller removes when this returns an error.
        if lockfile_enabled || has_lockfile_checksum {
            ctx.pr.next_operation();
        }
        self.verify_checksum(ctx, &mut tv, &file_path)?;

        // Generate cache key
        let cache_plan = self.cache_plan(
            &file_path,
            download.effective_filename.as_deref(),
            &opts,
            bin_path.as_deref(),
        )?;
        ctx.pr.next_operation();
        // Explicit destinations must remain independent of the user's data dir,
        // even when the tool opts into sharing normal user installations.
        if tv.install_path_is_explicit || !opts.shared_extraction() {
            ctx.pr.set_message("extracting to install path".into());
            self.extract_to_install_path(
                &tv,
                &file_path,
                &cache_plan,
                &opts,
                Some(ctx.pr.as_ref()),
            )?;
        } else {
            let cache_dir = Self::tarballs_dir();
            let cache_path = Self::cache_path(&cache_dir, &cache_plan.key);
            let _lock = crate::lock_file::get(&cache_path, ctx.force)?;
            let extraction_type = if Self::is_cached(&cache_dir, &cache_plan.key) {
                // The download happened; it is the unpacked tree that is reused.
                // Not "cached <file>", which reporters read as a skipped fetch.
                ctx.pr.set_message("extracting from cache".into());
                ctx.pr.set_length(1);
                ctx.pr.set_position(1);
                Self::strip_reused_metadata_credentials(&cache_dir, &cache_plan.key);
                self.extraction_type_from_cache(&file_path, &cache_plan.file_info, &opts)?
            } else {
                ctx.pr.set_message("extracting to cache".into());
                self.extract_to_cache(
                    &tv,
                    CacheTarget {
                        dir: &cache_dir,
                        plan: &cache_plan,
                    },
                    &file_path,
                    &url,
                    &opts,
                    Some(ctx.pr.as_ref()),
                )?
            };
            self.create_install_symlink(&tv, &cache_dir, &cache_plan.key, &extraction_type, &opts)?;
        }
        self.create_version_alias_symlink(&tv, &cache_plan.key)?;
        tv.install_path = Some(Self::install_path_for(&tv, &cache_plan.key));
        if let Some(bins) = opts.filter_bins() {
            self.create_symlink_bin_dir(&tv, &opts, bins)?;
        }

        Ok(tv)
    }

    fn is_version_installed(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
        check_symlink: bool,
    ) -> bool {
        match tv.request {
            ToolRequest::System { .. } => true,
            _ => {
                let install_path = Self::lookup_install_path(tv);
                install_path.exists()
                    && (!install_state::is_incomplete(tv.ba(), &tv.state_key())
                        || super::is_active_postinstall_install(tv, &install_path))
                    && (!check_symlink || !is_runtime_symlink(&install_path))
            }
        }
    }

    async fn list_bin_paths(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Result<Vec<PathBuf>> {
        let raw_opts = tv.request.options();
        let opts = HttpOptions::new(&raw_opts);
        let install_path = Self::lookup_install_path(tv);
        let mut tv = tv.clone();
        tv.install_path = Some(install_path.clone());

        // An install made before `filter_bins` was set has no `.mise-bins`; build it
        // rather than dropping the tool from PATH.
        // An archive's own `.mise-bins` counts only when `filter_bins` asks for one.
        // A failed repair is an error: the unfiltered directory would put the bundled
        // helpers back on PATH.
        let mut filtered = false;
        if let Some(bins) = opts.filter_bins() {
            // Idempotent: it keeps a directory that already holds the right links and
            // replaces an archive's own or one built for another filter.
            self.create_symlink_bin_dir(&tv, &opts, bins)
                .wrap_err_with(|| {
                    format!(
                        "could not create {MISE_BINS_DIR}; reinstall {}",
                        self.ba.tool_name
                    )
                })?;
            filtered = true;
        }
        if filtered {
            return Ok(vec![runtime_path_for_install_path(
                &tv,
                install_path.join(MISE_BINS_DIR),
            )]);
        }

        Ok(Self::discover_bin_paths(&opts, &tv)?
            .into_iter()
            .map(|path| runtime_path_for_install_path(&tv, path))
            .collect())
    }
}

impl HttpBackend {
    /// The directories of the install that hold executables, before `filter_bins`.
    /// `tv.install_path` must be the real install path.
    fn discover_bin_paths(opts: &HttpOptions<'_>, tv: &ToolVersion) -> Result<Vec<PathBuf>> {
        let install_path = tv.install_path();
        if let Some(bin_path_template) = opts.bin_path() {
            let bin_path = render_bin_path(&bin_path_template, tv)?;
            return Ok(vec![install_path.join(bin_path)]);
        }

        // These lookups go through the case-aware `exists`, so that a name
        // only Windows finds (`Bin` for `bin`) stops `mise lock` from recording
        // a Windows digest laid out as this host finds it.
        let bin_dir = install_path.join("bin");
        if crate::backend::static_helpers::exists(&bin_dir) {
            return Ok(vec![bin_dir]);
        }

        // Search subdirectories for bin directories
        let mut paths = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&install_path) {
            for entry in entries.flatten() {
                let sub_bin = entry.path().join("bin");
                if entry.path().is_dir() && crate::backend::static_helpers::exists(&sub_bin) {
                    paths.push(sub_bin);
                }
            }
        }

        if paths.is_empty() {
            paths = crate::backend::static_helpers::app_bundle_bin_paths(&install_path);
        }
        if paths.is_empty() {
            Ok(vec![install_path])
        } else {
            // By name, not in the order the filesystem lists them, so every host
            // takes a `filter_bins` name found in two of them from the same one.
            paths.sort();
            Ok(paths)
        }
    }

    /// Links only the `filter_bins` executables into `.mise-bins`, so bundled helpers
    /// stay off `PATH`.
    fn create_symlink_bin_dir(
        &self,
        tv: &ToolVersion,
        opts: &HttpOptions<'_>,
        bins: Vec<String>,
    ) -> Result<()> {
        let install_path = tv.install_path();
        let symlink_dir = install_path.join(MISE_BINS_DIR);

        let mut src_dirs = Self::discover_bin_paths(opts, tv)?;
        // The documented lookup: `bin_path`, then `bin/`, then the install root.
        let bin_dir = install_path.join("bin");
        if crate::backend::static_helpers::exists(&bin_dir)
            && bin_dir.is_dir()
            && !src_dirs.contains(&bin_dir)
        {
            src_dirs.push(bin_dir);
        }
        if !src_dirs.contains(&install_path) {
            src_dirs.push(install_path.clone());
        }

        let mut wanted = Vec::new();
        for bin_name in bins {
            // A name with separators or parent components would resolve outside
            // the install and symlink an arbitrary file onto PATH.
            if !file::is_plain_file_name(&bin_name) {
                warn!("filter_bins: '{bin_name}' must be a plain file name, skipping");
                continue;
            }
            let Some(src) = find_bin_source(&src_dirs, &bin_name) else {
                warn!(
                    "Could not find binary '{bin_name}' in install directories. Available paths: {src_dirs:?}"
                );
                continue;
            };
            // Link the real file: a link through this install's path would dangle for
            // another tool sharing the extraction once this one is uninstalled.
            wanted.push((bin_name, mise_bins_source(src)));
        }

        // The sources must outlive the rebuild below.
        let real_dir = dunce::canonicalize(&symlink_dir).unwrap_or_else(|_| symlink_dir.clone());
        if let Some((name, _)) = wanted.iter().find(|(_, src)| {
            let real = dunce::canonicalize(src).unwrap_or_else(|_| src.clone());
            without_verbatim_prefix(&real).starts_with(without_verbatim_prefix(&real_dir))
        }) {
            bail!(
                "filter_bins: '{name}' is inside {MISE_BINS_DIR}, which mise reserves; use another bin_path"
            );
        }

        // An archive can ship its own `.mise-bins`; keep only a previous run's links.
        if symlink_dir.exists() && Self::bins_dir_matches(&symlink_dir, &wanted) {
            return Ok(());
        }
        // Build the links aside and publish the finished directory, so a concurrent
        // command never sees a partial `.mise-bins`.
        let staging = install_path.join(format!("{MISE_BINS_DIR}.tmp-{}", std::process::id()));
        file::remove_all(&staging)?;
        file::create_dir_all(&staging)?;
        for (name, src) in &wanted {
            super::mise_bins::link(src, &staging.join(name))?;
        }
        if symlink_dir.exists() {
            file::remove_all(&symlink_dir)?;
        }
        if let Err(err) = std::fs::rename(&staging, &symlink_dir) {
            file::remove_all(&staging)?;
            // Another process published it first.
            if !Self::bins_dir_matches(&symlink_dir, &wanted) {
                return Err(err.into());
            }
        }
        Ok(())
    }

    /// Whether the `.mise-bins` entry is our link to `src`.
    #[cfg(not(windows))]
    fn entry_links_to(entry: &Path, src: &Path) -> bool {
        std::fs::read_link(entry).ok().as_deref() == Some(src)
    }

    /// On Windows an entry is a copy, and its source record says where it came from;
    /// an archive's own file has none.
    #[cfg(windows)]
    fn entry_links_to(entry: &Path, src: &Path) -> bool {
        let real = |path: &Path| {
            dunce::canonicalize(path)
                .ok()
                .map(|p| without_verbatim_prefix(&p))
        };
        super::mise_bins::source_of(entry)
            .and_then(|source| real(&source))
            .is_some_and(|source| Some(source) == real(src))
    }

    /// Whether `dir` holds exactly the links for `wanted`, so it can be kept as it is.
    fn bins_dir_matches(dir: &Path, wanted: &[(String, PathBuf)]) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        let mut found = 0;
        for entry in entries.flatten() {
            // Windows keeps a `.<name>.source` record beside each copy.
            if cfg!(windows) && entry.file_name().to_string_lossy().ends_with(".source") {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((_, src)) = wanted.iter().find(|(n, _)| *n == name) else {
                return false;
            };
            if !Self::entry_links_to(&entry.path(), src) {
                return false;
            }
            found += 1;
        }
        found == wanted.len()
    }
}

/// `path` without a Windows `\\?\` prefix, which `dunce` keeps on long paths, so
/// two forms of one path compare equal.
fn without_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Produce a cache-key token for a `rename_exe` value. The value is always hashed
/// rather than embedded, so nothing can leak into or alias the cache directory
/// name — not the table form's glob/brace syntax, not path separators or
/// Windows-invalid characters, and not trailing dots/spaces that Windows strips
/// (which would otherwise make `tool.` and `tool` share a cache entry). The key
/// still differs whenever the rename config differs, which is all it needs to do;
/// the human-readable part of the cache key is the file checksum, not this token.
/// The local file a `file://` artifact URL names, so an archive fetched by hand
/// (or from a mirror mise cannot reach) installs exactly like a downloaded one.
/// Any other scheme is left to the HTTP client.
///
/// So is the URL of a request `tr` for any other backend. None of them installs a
/// local file, and their URLs can come from a release API's answer, which must
/// not choose a file for `mise lock` to hash.
///
/// Safe mode loads config nobody reviewed, so it reads a local file only for a
/// tool that global or system config requests. Any other is refused before the
/// path is looked at: the checksum in `mise.lock` would tell what a file outside
/// the project holds, and the error below whether it exists.
pub(crate) fn local_artifact_path(tr: &ToolRequest, url: &str) -> Result<Option<PathBuf>> {
    let Some(parsed) = local_artifact_url(tr, url)? else {
        return Ok(None);
    };
    let path = parsed
        .to_file_path()
        .map_err(|_| jdx_err::err!("invalid file URL: {url}"))?;
    if !path.is_file() {
        jdx_err::bail!("local artifact not found: {}", path.display());
    }
    Ok(Some(path))
}

/// The `file://` URL of a local artifact that a request `tr` installs, refused
/// in safe mode as [`local_artifact_path`] says, without looking at the file.
fn local_artifact_url(tr: &ToolRequest, url: &str) -> Result<Option<url::Url>> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    if parsed.scheme() != "file" || tr.ba().backend_type() != BackendType::Http {
        return Ok(None);
    }
    if !tr.is_global_config_tool() {
        Settings::ensure_not_safe(
            "reading a local file:// artifact for a tool that global config does not request",
        )?;
    }
    Ok(Some(parsed))
}

fn rename_cache_token(rename: &toml::Value) -> String {
    hash::hash_blake3_to_str(&rename.to_string())
}

/// The debug message for a checksum source mise could not read. The URL is
/// redacted as one value: a template can leave a raw space or quote in its
/// path, where the logger, which reads URLs in free text, would end it before
/// a token in the query.
fn checksum_source_failure(what: &str, url: &str, error: &dyn std::fmt::Display) -> String {
    let url = mise_util::redactions::redact_url_credentials_in_arg(url);
    format!("failed to {what} {url}: {error}")
}

#[cfg(test)]
mod tests {
    use super::checksum_source_failure;

    #[test]
    fn checksum_source_failure_hides_a_token_after_a_raw_space() {
        for url in [
            "https://host.example/my sums.txt?token=hunter2",
            "https://host.example/sums\"x.txt?token=hunter2",
            "https://host.example/sums.txt?token=hunter2",
        ] {
            let message = checksum_source_failure("fetch checksum manifest", url, &"404");
            let logged = mise_util::redactions::redact_url_credentials(&message);
            assert!(!logged.contains("hunter2"), "{logged}");
            assert!(logged.contains("token=[redacted]"), "{logged}");
        }
    }

    #[test]
    fn verbatim_prefixes_are_removed_for_comparison() {
        use super::without_verbatim_prefix as strip;
        use std::path::Path;
        assert_eq!(strip(Path::new(r"\\?\C:\a\b")), Path::new(r"C:\a\b"));
        assert_eq!(
            strip(Path::new(r"\\?\UNC\srv\share")),
            Path::new(r"\\srv\share")
        );
        assert_eq!(strip(Path::new("/usr/bin")), Path::new("/usr/bin"));
    }

    use super::*;
    use crate::args::BackendResolution;
    use crate::toolset::{ToolRequest, ToolSource};

    #[test]
    fn local_artifact_path_only_claims_file_urls() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("my tool-1.0.0.tar.gz");
        std::fs::write(&archive, b"").unwrap();
        let url = url::Url::from_file_path(&archive).unwrap().to_string();

        let request = |tool: &str| {
            ToolRequest::new(Arc::new(tool.into()), "1.0.0", ToolSource::Argument).unwrap()
        };
        let http = request("http:my-tool");

        assert_eq!(
            local_artifact_path(&http, &url).unwrap(),
            Some(archive.clone())
        );
        assert_eq!(
            local_artifact_path(&http, "https://example.com/tool.tar.gz").unwrap(),
            None
        );
        // A release API's answer does not name a file on this machine.
        for forge in ["github:o/r", "gitlab:o/r", "forgejo:o/r", "aqua:o/r"] {
            assert_eq!(
                local_artifact_path(&request(forge), &url).unwrap(),
                None,
                "{forge}"
            );
        }

        let missing = url::Url::from_file_path(tmp.path().join("missing.tar.gz")).unwrap();
        let err = local_artifact_path(&http, missing.as_str()).unwrap_err();
        assert!(
            err.to_string().contains("local artifact not found"),
            "{err}"
        );
        // The policy check `--dry-run` makes does not look at the file.
        assert_eq!(
            local_artifact_url(&http, missing.as_str()).unwrap(),
            Some(missing.clone())
        );
        assert_eq!(
            local_artifact_url(&request("github:o/r"), missing.as_str()).unwrap(),
            None
        );
    }

    #[test]
    fn windows_script_launcher_preserves_script_filename() {
        for filename in ["tool", "tool.js", "tool.cmd"] {
            let script = Path::new("C:/tools").join(filename);
            let (launcher, body) = windows_script_launcher(&script, "node").unwrap();
            assert_eq!(launcher, script.with_file_name(format!("{filename}.cmd")));
            assert_eq!(
                body,
                format!("@echo off\r\nnode \"%~dp0{filename}\" %*\r\n")
            );
            assert_ne!(launcher, script);
        }
        assert!(windows_script_launcher(Path::new("tool.js"), "node & echo injected").is_err());
    }

    fn platform_target(platform: &str) -> crate::backend::platform_target::PlatformTarget {
        crate::backend::platform_target::PlatformTarget::new(
            crate::platform::Platform::parse(platform).unwrap(),
        )
    }

    /// `mise lock` on any host writes the launcher a Windows install has, and
    /// none for another platform.
    #[test]
    fn script_launcher_follows_the_unpack_target() {
        use crate::backend::static_helpers::for_target;
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("tool.js");
        std::fs::write(&script, "console.log(1)").unwrap();
        let launcher = tmp.path().join("tool.js.cmd");
        for_target(&platform_target("linux-x64"), || {
            write_windows_script_launcher(&script, Some("node".into()))
        })
        .unwrap();
        assert!(!launcher.exists());
        for_target(&platform_target("windows-x64"), || {
            write_windows_script_launcher(&script, None)
        })
        .unwrap();
        assert!(!launcher.exists());
        for_target(&platform_target("windows-x64"), || {
            write_windows_script_launcher(&script, Some("node".into()))
        })
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&launcher).unwrap(),
            "@echo off\r\nnode \"%~dp0tool.js\" %*\r\n"
        );
    }

    #[test]
    fn app_bundles_are_bin_dirs_when_nothing_else_is() {
        let tmp = tempfile::tempdir().unwrap();
        let install = tmp.path().join("1.0.0");
        let macos = install.join("Demo.app").join("Contents").join("MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        let mut tv = http_test_tv_with_installs("1.0.0", None);
        tv.install_path = Some(install.clone());
        tv.install_path_is_exact = true;
        let raw_opts = ToolVersionOptions::default();
        let opts = HttpOptions::new(&raw_opts);
        assert_eq!(
            HttpBackend::discover_bin_paths(&opts, &tv).unwrap(),
            [macos]
        );

        std::fs::create_dir_all(install.join("cli").join("bin")).unwrap();
        assert_eq!(
            HttpBackend::discover_bin_paths(&opts, &tv).unwrap(),
            [install.join("cli").join("bin")]
        );
    }

    /// Nested `bin` directories come in name order, whatever order the
    /// filesystem lists them in, so a `filter_bins` name two of them hold
    /// resolves to the same file on every host.
    #[test]
    fn nested_bin_dirs_come_in_name_order() {
        let tmp = tempfile::tempdir().unwrap();
        let install = tmp.path().join("1.0.0");
        for dir in ["zeta", "alpha", "mid"] {
            std::fs::create_dir_all(install.join(dir).join("bin")).unwrap();
        }
        let mut tv = http_test_tv_with_installs("1.0.0", None);
        tv.install_path = Some(install.clone());
        tv.install_path_is_exact = true;
        let raw_opts = ToolVersionOptions::default();
        let opts = HttpOptions::new(&raw_opts);
        assert_eq!(
            HttpBackend::discover_bin_paths(&opts, &tv).unwrap(),
            ["alpha", "mid", "zeta"].map(|dir| install.join(dir).join("bin"))
        );
    }

    /// A `filter_bins` name that matches only by case is found where the
    /// filesystem folds case and is flagged for a Windows target where it does
    /// not, so `mise lock` records no Windows digest a Windows install misses.
    #[test]
    fn filter_bins_lookup_flags_a_case_only_match_for_windows() {
        use crate::backend::static_helpers::{for_target, unpack_depends_on_case};
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("Foo.exe"), "x").unwrap();
        let dirs = [tmp.path().to_path_buf()];
        let exact = for_target(&platform_target("windows-x64"), || {
            (find_bin_source(&dirs, "Foo.exe"), unpack_depends_on_case())
        });
        assert_eq!(exact, (Some(tmp.path().join("Foo.exe")), false));
        if tmp.path().join("foo.exe").exists() {
            return; // this filesystem folds case, as Windows does
        }
        let folded = for_target(&platform_target("windows-x64"), || {
            (find_bin_source(&dirs, "foo.exe"), unpack_depends_on_case())
        });
        assert_eq!(folded, (None, true));
        let linux = for_target(&platform_target("linux-x64"), || {
            (find_bin_source(&dirs, "foo.exe"), unpack_depends_on_case())
        });
        assert_eq!(linux, (None, false));
    }

    /// A Windows install copies a `.mise-bins` entry from the path `bin_path`
    /// names, link or not, and records that path; `mise lock` on any host does
    /// the same. Elsewhere the entry links the real file.
    #[cfg(unix)]
    #[test]
    fn mise_bins_source_follows_the_unpack_target() {
        use crate::backend::static_helpers::for_target;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("real.exe"), "x").unwrap();
        std::os::unix::fs::symlink("real.exe", bin.join("foo.exe")).unwrap();
        let named = tmp.path().join(".").join("bin").join("foo.exe");
        assert_eq!(
            for_target(&platform_target("windows-x64"), || mise_bins_source(
                named.clone()
            )),
            bin.join("foo.exe")
        );
        assert_eq!(
            for_target(&platform_target("linux-x64"), || mise_bins_source(
                named.clone()
            )),
            dunce::canonicalize(bin.join("real.exe")).unwrap()
        );
    }

    #[test]
    fn identity_options_ignore_listing_and_lock_time_options() {
        use crate::backend::static_helpers::test_identity_options;
        let backend = HttpBackend::from_arg(BackendArg::new_raw(
            "http-xtool".to_string(),
            Some("http:xtool".to_string()),
            "xtool".to_string(),
            None,
            BackendResolution::new(true),
        ));
        let identity = |options: &[(&str, &str)]| {
            test_identity_options(
                &backend,
                "1.0.0",
                &[
                    &[("url", "https://example.com/xtool-{{version}}.tar.gz")],
                    options,
                ]
                .concat(),
            )
        };
        let base = identity(&[]);
        for (key, value) in [
            ("version_list_url", "https://example.com/versions.json"),
            ("version_regex", "xtool-([0-9.]+)"),
            ("version_json_path", "versions"),
            ("version_expr", "split(body, \"\\n\")"),
            ("checksum_url", "https://example.com/SHA256SUMS"),
            ("checksum_expr", "body"),
        ] {
            assert_eq!(
                identity(&[(key, value)]),
                base,
                "{key} is not install-affecting"
            );
        }
        for (key, value) in [
            ("bin_path", "tool/bin"),
            ("strip_components", "2"),
            ("rename_exe", "xt"),
            ("format", "tar.gz"),
        ] {
            assert_ne!(
                identity(&[(key, value)]),
                base,
                "{key} changes what is installed"
            );
        }
    }

    fn http_test_tv(version: &str) -> ToolVersion {
        http_test_tv_with_installs(version, None)
    }

    fn http_test_tv_with_installs(version: &str, installs_path: Option<PathBuf>) -> ToolVersion {
        let mut backend = BackendArg::new_raw(
            "http-absolute-version".to_string(),
            Some("http:absolute-version".to_string()),
            "absolute-version".to_string(),
            None,
            BackendResolution::new(true),
        );
        if let Some(installs_path) = installs_path {
            backend.set_installs_path(installs_path);
        }
        let backend = Arc::new(backend);
        let request = ToolRequest::new_version_for_test(backend, version, ToolSource::Argument);
        ToolVersion::new(request, version.to_string())
    }

    fn version_hash(version: &str) -> String {
        crate::hash::hash_sha256_to_str(version)[..7].to_string()
    }

    #[test]
    fn template_string_for_target_renders_target_os_arch() {
        let tv = http_test_tv("0.40.0");
        let template =
            r#"sentinel_{{ version }}_{{ os(macos="darwin") }}_{{ arch(x64="amd64") }}.zip"#;
        let linux = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        assert_eq!(
            template_string_for_target(template, &tv, &linux),
            "sentinel_0.40.0_linux_amd64.zip"
        );
        let win = PlatformTarget::new(crate::platform::Platform::parse("windows-x64").unwrap());
        assert_eq!(
            template_string_for_target(template, &tv, &win),
            "sentinel_0.40.0_windows_amd64.zip"
        );
    }

    /// Header templates that reach the backend unrendered, as a registry entry's do, are
    /// rendered for the platform `mise lock` resolves. Config load renders those of a mise.toml.
    #[test]
    fn headers_for_target_render_target_os_arch() {
        let raw: ToolVersionOptions = toml::from_str(
            r#"
            [headers]
            X-Build = "{{ version }}-{{ os() }}-{{ arch() }}"
            "#,
        )
        .unwrap();
        let opts = HttpOptions::new(&raw);
        for key in ["linux-x64", "linux-arm64", "windows-x64"] {
            let target = PlatformTarget::new(crate::platform::Platform::parse(key).unwrap());
            let headers = opts.headers_for_target(Some("1.0"), &target).unwrap();
            assert_eq!(headers["x-build"], format!("1.0-{key}"));
        }
    }

    #[test]
    fn lock_evaluates_checksum_expr_only_for_unpinned_platforms() {
        let raw: ToolVersionOptions = toml::from_str(
            r#"
            checksum_url = "https://example.invalid/SHASUMS"
            checksum_expr = "body"

            [platforms.linux-x64]
            checksum = "sha256:abc"
            "#,
        )
        .unwrap();
        let opts = HttpOptions::new(&raw);
        let target =
            |key: &str| PlatformTarget::new(crate::platform::Platform::parse(key).unwrap());
        // a pinned platform never reads the manifest, so safe mode need not refuse it
        assert!(!opts.lock_evaluates_checksum_expr(&target("linux-x64")));
        assert!(opts.lock_evaluates_checksum_expr(&target("macos-arm64")));
        let no_source: ToolVersionOptions = toml::from_str(r#"checksum_expr = "body""#).unwrap();
        assert!(!HttpOptions::new(&no_source).lock_evaluates_checksum_expr(&target("linux-x64")));
    }

    #[test]
    fn install_symlink_path_uses_sanitized_version_pathname() {
        let version = "/outside-root/mise-http-version-out/selected-prefix";
        let tv = http_test_tv(version);
        let version_name = HttpBackend::install_version_name(&tv, "abcdef123456");

        assert_eq!(
            version_name,
            format!(
                "-outside-root-mise-http-version-out-selected-prefix-{}",
                version_hash(version)
            )
        );
        assert!(!Path::new(&version_name).is_absolute());
    }

    #[test]
    fn install_symlink_path_sanitizes_parent_version() {
        let version = "..";
        let tv = http_test_tv(version);
        let version_name = HttpBackend::install_version_name(&tv, "abcdef123456");

        assert_eq!(version_name, format!("__-{}", version_hash(version)));
        assert!(
            Path::new(&version_name)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        );
    }

    #[test]
    fn install_symlink_path_sanitizes_windows_separators() {
        let version = r"..\..\outside-root\mise-http-version-out\selected-prefix";
        let tv = http_test_tv(version);
        let version_name = HttpBackend::install_version_name(&tv, "abcdef123456");

        assert_eq!(
            version_name,
            format!(
                "..-..-outside-root-mise-http-version-out-selected-prefix-{}",
                version_hash(version)
            )
        );
        assert!(!version_name.contains('\\'));
    }

    #[test]
    fn install_symlink_path_sanitizes_windows_unc_paths() {
        let version = r"\\server\share";
        let tv = http_test_tv(version);
        let version_name = HttpBackend::install_version_name(&tv, "abcdef123456");

        assert_eq!(
            version_name,
            format!("--server-share-{}", version_hash(version))
        );
        assert!(!version_name.contains('\\'));
    }

    #[test]
    fn install_symlink_path_preserves_distinct_sanitized_versions() {
        let slash = HttpBackend::install_version_name(&http_test_tv("a/b"), "abcdef123456");
        let colon = HttpBackend::install_version_name(&http_test_tv("a:b"), "abcdef123456");
        let backslash = HttpBackend::install_version_name(&http_test_tv(r"a\b"), "abcdef123456");
        let dash = HttpBackend::install_version_name(&http_test_tv("a-b"), "abcdef123456");

        assert_eq!(dash, "a-b");
        assert_ne!(slash, dash);
        assert_ne!(colon, dash);
        assert_ne!(backslash, dash);
        assert_ne!(slash, colon);
        assert_ne!(slash, backslash);
        assert_ne!(colon, backslash);
    }

    #[test]
    fn latest_install_symlink_still_uses_content_version() {
        let tv = http_test_tv("latest");
        let version_name = HttpBackend::install_version_name(&tv, "abcdef123456");

        assert_eq!(version_name, "abcdef1");
    }

    #[test]
    fn empty_install_symlink_uses_implicit_version() {
        let tv = http_test_tv("");
        let version_name = HttpBackend::install_version_name(&tv, "abcdef123456");

        assert_eq!(version_name, "_implicit");
    }

    #[test]
    fn empty_install_path_uses_implicit_version_path() {
        let tv = http_test_tv("");
        let install_path = HttpBackend::install_path_for(&tv, "abcdef123456");

        assert_eq!(install_path, tv.ba().installs_path().join("_implicit"));
        assert_ne!(install_path, tv.ba().installs_path());
    }

    #[test]
    fn lookup_install_path_matches_sanitized_install_path() {
        let version = "/outside-root/mise-http-version-out/selected-prefix";
        let tv = http_test_tv(version);
        let install_path = HttpBackend::install_path_for(&tv, "abcdef123456");
        let lookup_path = HttpBackend::lookup_install_path(&tv);

        assert_eq!(lookup_path, install_path);
    }

    #[test]
    fn explicit_install_path_uses_destination_tool_dir() {
        let temp = tempfile::tempdir().unwrap();
        let primary_tool_dir = temp.path().join("user/installs/http-absolute-version");
        let destination_tool_dir = temp.path().join("shared/http-absolute-version");
        let mut tv = http_test_tv_with_installs("1.0.0", Some(primary_tool_dir));
        tv.install_path = Some(destination_tool_dir.join("1.0.0"));

        assert_eq!(
            HttpBackend::install_path_for(&tv, "abcdef123456"),
            destination_tool_dir.join("1.0.0")
        );
    }

    #[test]
    fn explicit_latest_install_stays_in_destination_tool_dir() {
        let temp = tempfile::tempdir().unwrap();
        let primary_tool_dir = temp.path().join("user/installs/http-absolute-version");
        let destination_tool_dir = temp.path().join("system/http-absolute-version");
        let mut tv = http_test_tv_with_installs("latest", Some(primary_tool_dir));
        tv.install_path = Some(destination_tool_dir.join("latest"));

        assert_eq!(
            HttpBackend::install_path_for(&tv, "abcdef123456"),
            destination_tool_dir.join("abcdef1")
        );
    }

    #[test]
    fn shared_extractions_stay_in_data_dir() {
        assert_eq!(
            HttpBackend::tarballs_dir(),
            dirs::DATA.join(HTTP_TARBALLS_DIR)
        );
    }

    #[test]
    fn exact_install_path_is_not_rewritten() {
        let temp = tempfile::tempdir().unwrap();
        let primary_tool_dir = temp.path().join("user/installs/http-absolute-version");
        let destination = temp.path().join("install-into/destination");
        let mut tv = http_test_tv_with_installs("1.0.0", Some(primary_tool_dir));
        tv.install_path = Some(destination.clone());
        tv.install_path_is_exact = true;

        assert_eq!(
            HttpBackend::install_path_for(&tv, "abcdef123456"),
            destination
        );
    }

    // The message `--dry-run` now produces before claiming it would install. Built by
    // `missing_url_error` so the dry-run check and the install itself cannot drift apart; this
    // asserts both of its branches, which are two different mistakes with two different fixes.
    #[test]
    fn missing_url_error_names_this_platform_and_the_ones_declared() {
        let backend = HttpBackend {
            ba: Arc::new(BackendArg::new_raw(
                "http-mytool".to_string(),
                Some("http:mytool".to_string()),
                "mytool".to_string(),
                None,
                BackendResolution::new(true),
            )),
        };

        let declared =
            crate::toolset::parse_tool_options("platforms_linux_x64_url=https://example.invalid/t");
        let declared = HttpOptions::new(&declared);
        let err = backend.missing_url_error(&declared).to_string();
        assert!(err.contains(&backend.get_platform_key()), "{err}");
        assert!(err.contains("linux-x64"), "{err}");

        // A tool that declares no URL anywhere is a different mistake: there is no list to print
        // and nothing platform-specific to say.
        let none = ToolVersionOptions::default();
        let none = HttpOptions::new(&none);
        assert_eq!(
            backend.missing_url_error(&none).to_string(),
            "Http backend requires 'url' option"
        );
    }

    #[test]
    fn options_used_as_written_read_the_substituted_text() {
        // config load stored `tool{` and `a{{b`, which templates substituted, escaped
        let escaped = |text: &str| crate::tera::escape_template_syntax(text);
        let raw: ToolVersionOptions = toml::from_str(&format!(
            "url = 'https://example.com/{dir}/tool'\nrename_exe = '{name}'\nbin = '{name}'\n\
             version_list_url = 'https://example.com/{dir}/versions'",
            dir = escaped("a{{b"),
            name = escaped("tool{"),
        ))
        .unwrap();
        let opts = HttpOptions::new(&raw);
        assert_eq!(opts.rename_exe().as_deref(), Some("tool{"));
        assert_eq!(
            opts.rename_exe_value(),
            Some(&toml::Value::String("tool{".to_string()))
        );
        assert_eq!(opts.bin().as_deref(), Some("tool{"));
        assert_eq!(
            opts.version_list_url(),
            Some("https://example.com/a{{b/versions")
        );
        // the URL is rendered for each version, so it keeps the escaped text
        assert_eq!(
            opts.url().as_deref(),
            Some(r#"https://example.com/a{{ "{{" }}b/tool"#)
        );
    }

    #[test]
    fn file_info_prefers_explicit_then_redirected_then_original_format() {
        let no_opts = ToolVersionOptions::default();
        let no_opts = HttpOptions::new(&no_opts);

        let redirected = FileInfo::new(Path::new("download"), Some("tool.tar.gz"), &no_opts);
        assert_eq!(redirected.format, file::ExtractionFormat::TarGz);
        assert!(redirected.format_affects_cache);

        let redirected_over_original =
            FileInfo::new(Path::new("tool.zip"), Some("tool.tar.gz"), &no_opts);
        assert_eq!(
            redirected_over_original.format,
            file::ExtractionFormat::TarGz
        );
        assert!(redirected_over_original.format_affects_cache);

        let original = FileInfo::new(Path::new("tool.zip"), Some("download"), &no_opts);
        assert_eq!(original.format, file::ExtractionFormat::Zip);
        assert!(!original.format_affects_cache);

        let raw = FileInfo::new(Path::new("download"), Some("artifact"), &no_opts);
        assert_eq!(raw.format, file::ExtractionFormat::Raw);
        assert!(!raw.format_affects_cache);

        let explicit_opts = crate::toolset::parse_tool_options("format=tar.xz");
        let explicit_opts = HttpOptions::new(&explicit_opts);
        let explicit = FileInfo::new(Path::new("download"), Some("tool.tar.gz"), &explicit_opts);
        assert_eq!(explicit.format, file::ExtractionFormat::TarXz);
        assert!(explicit.format_affects_cache);
    }

    #[test]
    fn redirected_format_has_a_distinct_cache_identity() {
        let backend = HttpBackend {
            ba: Arc::new(BackendArg::new_raw(
                "http-mytool".to_string(),
                Some("http:mytool".to_string()),
                "mytool".to_string(),
                None,
                BackendResolution::new(true),
            )),
        };
        let artifact = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(artifact.path(), b"same-content").unwrap();
        let raw_opts = ToolVersionOptions::default();
        let opts = HttpOptions::new(&raw_opts);
        let raw = FileInfo::new(artifact.path(), None, &opts);
        let redirected = FileInfo::new(artifact.path(), Some("tool.tar.gz"), &opts);

        let raw_key = backend
            .cache_key(artifact.path(), &opts, &raw, 0, None)
            .unwrap();
        let redirected_key = backend
            .cache_key(artifact.path(), &opts, &redirected, 0, None)
            .unwrap();

        assert_ne!(raw_key, redirected_key);
        assert!(redirected_key.ends_with("format_tar.gz"));
    }

    #[test]
    fn redirected_compressed_filenames_have_distinct_cache_identities() {
        let backend = HttpBackend {
            ba: Arc::new(BackendArg::new_raw(
                "http-mytool".to_string(),
                Some("http:mytool".to_string()),
                "mytool".to_string(),
                None,
                BackendResolution::new(true),
            )),
        };
        let artifact = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(artifact.path(), b"same-content").unwrap();
        let raw_opts = ToolVersionOptions::default();
        let opts = HttpOptions::new(&raw_opts);
        let alpha = FileInfo::new(artifact.path(), Some("alpha.gz"), &opts);
        let beta = FileInfo::new(artifact.path(), Some("beta.gz"), &opts);

        let alpha_key = backend
            .cache_key(artifact.path(), &opts, &alpha, 0, None)
            .unwrap();
        let beta_key = backend
            .cache_key(artifact.path(), &opts, &beta, 0, None)
            .unwrap();

        assert_ne!(alpha_key, beta_key);
    }

    #[test]
    fn raw_cache_identity_includes_effective_filename() {
        let tv = http_test_tv("1.0.0");
        let backend = HttpBackend {
            ba: Arc::new(tv.ba().clone()),
        };
        let temp = tempfile::tempdir().unwrap();
        for filename in ["tool", "tool.gz"] {
            let artifact = temp.path().join(filename);
            std::fs::write(&artifact, b"same-content").unwrap();
            let key = |options: &str| {
                let raw_opts = crate::toolset::parse_tool_options(options);
                backend
                    .cache_plan(&artifact, None, &HttpOptions::new(&raw_opts), None)
                    .unwrap()
                    .key
            };
            assert_ne!(key("bin=alpha"), key("bin=beta"), "{filename}");
            assert_eq!(
                key("bin=alpha,bin_path=first"),
                key("bin=alpha,bin_path=second"),
                "{filename}"
            );
            assert!(!key("bin=nested/alpha").contains('/'));
        }
    }

    #[test]
    fn dest_filename_uses_decompressed_name_for_rename_exe_extension() {
        let backend = HttpBackend {
            ba: Arc::new(BackendArg::new_raw(
                "http-code2prompt".to_string(),
                Some("http:code2prompt".to_string()),
                "code2prompt".to_string(),
                None,
                BackendResolution::new(true),
            )),
        };
        let raw_opts = crate::toolset::parse_tool_options("rename_exe=code2prompt");
        let opts = HttpOptions::new(&raw_opts);
        let file_path = Path::new("code2prompt-x86_64-pc-windows-msvc.exe.gz");
        let file_info = FileInfo::new(file_path, None, &opts);

        assert!(file_info.is_compressed_binary);
        assert_eq!(
            backend.dest_filename(file_path, &file_info, &opts).unwrap(),
            "code2prompt.exe"
        );
    }

    #[test]
    fn dest_filename_keeps_windows_extension_for_bin() {
        let backend = HttpBackend {
            ba: Arc::new(BackendArg::new_raw(
                "http-cloud-sql-proxy".to_string(),
                Some("http:cloud-sql-proxy".to_string()),
                "cloud-sql-proxy".to_string(),
                None,
                BackendResolution::new(true),
            )),
        };
        let raw_opts = crate::toolset::parse_tool_options("bin=cloud-sql-proxy");
        let opts = HttpOptions::new(&raw_opts);
        let expected = if cfg!(windows) {
            "cloud-sql-proxy.exe"
        } else {
            "cloud-sql-proxy"
        };

        // Both a raw download and a compressed one are named from the executable inside.
        for file_path in [
            Path::new("cloud-sql-proxy.x64.exe"),
            Path::new("cloud-sql-proxy.x64.exe.gz"),
        ] {
            let file_info = FileInfo::new(file_path, None, &opts);
            assert_eq!(
                backend.dest_filename(file_path, &file_info, &opts).unwrap(),
                expected,
                "{}",
                file_path.display()
            );
        }
    }

    #[test]
    fn dest_filename_rejects_path_traversal_in_bin_and_rename_exe() {
        let backend = HttpBackend {
            ba: Arc::new(BackendArg::new_raw(
                "http-mytool".to_string(),
                Some("http:mytool".to_string()),
                "mytool".to_string(),
                None,
                BackendResolution::new(true),
            )),
        };
        let file_path = Path::new("mytool-linux-x64");

        for (opt, expected) in [
            (r#"bin="../evil""#, "safe relative path"),
            (r#"rename_exe="a/b""#, "plain file name"),
        ] {
            let raw_opts = crate::toolset::parse_tool_options(opt);
            let opts = HttpOptions::new(&raw_opts);
            let file_info = FileInfo::new(file_path, None, &opts);
            let err = backend
                .dest_filename(file_path, &file_info, &opts)
                .unwrap_err();
            assert!(
                err.to_string().contains(expected),
                "unexpected error for {opt}: {err}"
            );
        }

        let raw_opts = crate::toolset::parse_tool_options(r#"bin="bin/mytool""#);
        let opts = HttpOptions::new(&raw_opts);
        let file_info = FileInfo::new(file_path, None, &opts);
        assert_eq!(
            backend.dest_filename(file_path, &file_info, &opts).unwrap(),
            "bin/mytool"
        );
    }

    #[test]
    fn tmp_dir_name_stays_under_name_max_for_long_cache_keys() {
        // http:yarn with a checksum: three 64-char hashes plus their labels (226 bytes).
        let key = format!(
            "{0}_name_{0}_windows_script_interpreter_{0}",
            "a".repeat(64)
        );
        assert_eq!(key.len(), 226);
        for prefix in [".mise-tmp", ".tmp"] {
            let name = HttpBackend::tmp_dir_name(prefix, &key).unwrap();
            // Linux pids reach 7 digits; the millisecond timestamp is 13 digits.
            assert!(name.len() + 2 < 255, "{name} is {} bytes", name.len());
            assert!(name.starts_with(prefix));
        }
    }

    #[test]
    fn metadata_records_the_url_without_its_credentials() {
        let backend = HttpBackend {
            ba: Arc::new(BackendArg::new_raw(
                "http-mytool".to_string(),
                Some("http:mytool".to_string()),
                "mytool".to_string(),
                None,
                BackendResolution::new(true),
            )),
        };
        let cache_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(cache_dir.path().join("key")).unwrap();
        let artifact = cache_dir.path().join("tool.tar.gz");
        std::fs::write(&artifact, b"archive-contents").unwrap();
        let opts = ToolVersionOptions::default();
        let opts = HttpOptions::new(&opts);

        let recorded = |url: &str| {
            backend
                .write_metadata(cache_dir.path(), "key", url, &artifact, &opts)
                .unwrap();
            let json =
                file::read_to_string(HttpBackend::metadata_path(cache_dir.path(), "key")).unwrap();
            serde_json::from_str::<CacheMetadata>(&json).unwrap().url
        };
        assert_eq!(
            recorded("https://ci:s3cret@dl.example.com/tool.tar.gz?token=s3cret"),
            "https://dl.example.com/tool.tar.gz"
        );
        // Only the parameters named like a credential go.
        assert_eq!(
            recorded("https://dl.example.com/tool.tar.gz?ref=main&X-Amz-Signature=s3cret"),
            "https://dl.example.com/tool.tar.gz?ref=main"
        );
        assert_eq!(
            recorded("https://dl.example.com/tool.tar.gz?ref=main"),
            "https://dl.example.com/tool.tar.gz?ref=main"
        );
    }

    #[test]
    fn reused_metadata_loses_the_credentials_in_its_url() {
        let cache_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(cache_dir.path().join("key")).unwrap();
        let path = HttpBackend::metadata_path(cache_dir.path(), "key");
        let reused = |url: &str| {
            let json = serde_json::json!({
                "url": url,
                "checksum": null,
                "size": 16,
                "extracted_at": 1,
                "platform": "linux-x64",
            });
            std::fs::write(&path, json.to_string()).unwrap();
            HttpBackend::strip_metadata_credentials(cache_dir.path(), "key").unwrap();
            let metadata: CacheMetadata =
                serde_json::from_str(&file::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(metadata.size, 16);
            metadata.url
        };
        assert_eq!(
            reused("https://ci:s3cret@dl.example.com/tool.tar.gz?token=s3cret"),
            "https://dl.example.com/tool.tar.gz"
        );
        assert_eq!(
            reused("https://dl.example.com/tool.tar.gz?ref=main"),
            "https://dl.example.com/tool.tar.gz?ref=main"
        );
    }

    #[test]
    fn reuse_goes_ahead_when_metadata_is_not_json() {
        let cache_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(cache_dir.path().join("key")).unwrap();
        let path = HttpBackend::metadata_path(cache_dir.path(), "key");
        std::fs::write(&path, "not json").unwrap();
        assert!(HttpBackend::strip_metadata_credentials(cache_dir.path(), "key").is_err());
        HttpBackend::strip_reused_metadata_credentials(cache_dir.path(), "key");
        assert_eq!(file::read_to_string(&path).unwrap(), "not json");
    }

    #[test]
    fn cache_key_is_path_safe_for_scalar_and_table_rename_exe() {
        let backend = HttpBackend {
            ba: Arc::new(BackendArg::new_raw(
                "http-mytool".to_string(),
                Some("http:mytool".to_string()),
                "mytool".to_string(),
                None,
                BackendResolution::new(true),
            )),
        };

        let tmp = tempfile::Builder::new()
            .suffix(".tar.gz")
            .tempfile()
            .unwrap();
        std::fs::write(tmp.path(), b"archive-contents").unwrap();

        // Characters that are illegal or unsafe in Windows path components and
        // must never appear in a cache directory name derived from rename_exe.
        let illegal = ['*', '"', '{', '}', '<', '>', ':', '|', '?', '\\', '/', ' '];

        let key_for = |opt: &str| {
            let opts = crate::toolset::parse_tool_options(opt);
            let opts = HttpOptions::new(&opts);
            let file_info = FileInfo::new(tmp.path(), None, &opts);
            let bin_path = opts.bin_path();
            backend
                .cache_key(tmp.path(), &opts, &file_info, 0, bin_path.as_deref())
                .unwrap()
        };

        // Scalar, table, and adversarial values all yield path-safe keys.
        for opt in [
            "rename_exe=plz",
            r#"rename_exe="foo/bar:baz""#,
            r#"rename_exe={ "ols-*" = "ols", "odinfmt-*" = "odinfmt" }"#,
        ] {
            let key = key_for(opt);
            assert!(key.contains("rename_"), "key: {key}");
            assert!(!key.contains(illegal), "unsafe cache key for {opt}: {key}");
        }

        // Different rename configs must produce different keys...
        assert_ne!(key_for("rename_exe=plz"), key_for("rename_exe=other"));
        assert_ne!(
            key_for(r#"rename_exe={ "ols-*" = "ols" }"#),
            key_for(r#"rename_exe={ "ols-*" = "renamed" }"#)
        );

        // ...including values that only differ by a trailing dot or space, which
        // Windows would otherwise collapse to the same path component.
        assert_ne!(key_for("rename_exe=tool"), key_for(r#"rename_exe="tool.""#));
        assert_ne!(key_for("rename_exe=tool"), key_for(r#"rename_exe="tool ""#));

        // bin_path joins the key next to rename_exe, so it is hashed too.
        for bin_path in ["../../evil", "/abs/dir", "a/b"] {
            let key = key_for(&format!(r#"rename_exe=plz,bin_path="{bin_path}""#));
            assert!(key.contains("binpath_"), "key: {key}");
            assert!(
                !key.contains(illegal),
                "unsafe cache key for {bin_path}: {key}"
            );
            assert!(
                !key.contains(".."),
                "unsafe cache key for {bin_path}: {key}"
            );
        }
        assert_ne!(
            key_for(r#"rename_exe=plz,bin_path="a""#),
            key_for(r#"rename_exe=plz,bin_path="b""#)
        );

        // The key follows the rendered bin_path: the same archive installed for
        // two versions with `bin_path = "{{ version }}/bin"` renames in two
        // different directories, so it must not share an extraction.
        let opts = crate::toolset::parse_tool_options(r#"rename_exe=plz"#);
        let opts = HttpOptions::new(&opts);
        let file_info = FileInfo::new(tmp.path(), None, &opts);
        let rendered = |bin_path| {
            backend
                .cache_key(tmp.path(), &opts, &file_info, 0, Some(bin_path))
                .unwrap()
        };
        assert_ne!(rendered("1.0.0/bin"), rendered("2.0.0/bin"));
    }

    #[test]
    fn cache_key_stays_under_name_max_with_every_part() {
        let backend = HttpBackend {
            ba: Arc::new(BackendArg::new_raw(
                "http-mytool".to_string(),
                Some("http:mytool".to_string()),
                "mytool".to_string(),
                None,
                BackendResolution::new(true),
            )),
        };
        let tmp = tempfile::Builder::new().suffix(".bin").tempfile().unwrap();
        std::fs::write(tmp.path(), b"raw-binary").unwrap();
        let opts = crate::toolset::parse_tool_options(
            r#"rename_exe="plz",windows_script_interpreter="node",strip_components=1"#,
        );
        let opts = HttpOptions::new(&opts);
        let file_info = FileInfo::new(tmp.path(), None, &opts);
        let key = backend
            .cache_key(tmp.path(), &opts, &file_info, 0, Some("bin"))
            .unwrap();
        assert!(
            key.len() <= MAX_CACHE_KEY_LEN,
            "{key} is {} bytes",
            key.len()
        );
        let other = backend
            .cache_key(tmp.path(), &opts, &file_info, 0, Some("other"))
            .unwrap();
        assert_ne!(key, other);
    }

    /// A registry entry with one `url` for every platform, like `sentinel`'s.
    const REGISTRY_ONE_URL: &str = r#"
        url = "https://releases.vendor.example/tool/{{ version }}/tool_{{ version }}_{{ os() }}.zip"
        checksum_url = "https://releases.vendor.example/tool/{{ version }}/SHA256SUMS"
        version_list_url = "https://releases.vendor.example/tool/index.json"
        version_date_url = "https://api.vendor.example/v1/releases/tool"
    "#;

    /// A registry entry with a `url` per platform, like `nim`'s.
    const REGISTRY_PLATFORM_URLS: &str = r#"
        version_list_url = "https://vendor.example/install.html"
        [platforms.linux-x64]
        url = "https://vendor.example/download/tool-{{ version }}-linux_x64.tar.xz"
        checksum_url = "https://vendor.example/download/tool-{{ version }}-linux_x64.tar.xz.sha256"
        [platforms.macos-arm64]
        url = "https://vendor.example/download/tool-{{ version }}-macosx_arm64.tar.xz"
    "#;

    const MIRROR_URL: &str = "https://mirror.corp.example/tool_{{ version }}.zip";

    /// The registry options in `registry`, and those with the tool's own `config` layered
    /// over them per key, as `BackendArg::resolve_opts_with_layers` layers them.
    fn layered(registry: &str, config: &str) -> (ToolVersionOptions, ToolVersionOptions) {
        let registry: ToolVersionOptions = toml::from_str(registry).unwrap();
        let mut opts = registry.clone();
        opts.apply_overrides(&toml::from_str(config).unwrap());
        (opts, registry)
    }

    fn scope_of(registry: &str, config: &str) -> HeaderScope {
        let (opts, registry) = layered(registry, config);
        HeaderScope::new(&opts, &registry)
    }

    /// Whether `scope` sends headers with the request an unrendered URL option makes.
    fn sends(scope: &HeaderScope, url: &str) -> bool {
        scope.sends_to(url, url)
    }

    #[test]
    fn headers_for_a_mirror_stay_off_the_registry_urls() {
        let scope = scope_of(
            REGISTRY_ONE_URL,
            &format!(
                "url = '{MIRROR_URL}'\nheaders = {{ Authorization = 'Bearer {{{{ env.T }}}}' }}"
            ),
        );
        assert!(scope.sends_to(MIRROR_URL, "https://mirror.corp.example/tool_1.0.0.zip"));
        for (template, url) in [
            (
                "https://releases.vendor.example/tool/index.json",
                "https://releases.vendor.example/tool/index.json",
            ),
            (
                "https://api.vendor.example/v1/releases/tool",
                "https://api.vendor.example/v1/releases/tool",
            ),
            (
                "https://releases.vendor.example/tool/{{ version }}/SHA256SUMS",
                "https://releases.vendor.example/tool/1.0.0/SHA256SUMS",
            ),
        ] {
            assert!(!scope.sends_to(template, url), "{url}");
        }
    }

    #[test]
    fn headers_with_no_url_of_the_tools_own_go_to_the_registry_urls() {
        for config in [
            "headers = { Authorization = 'Bearer t' }",
            "headers = { Authorization = 'Bearer t' }\nversion_regex = 'v(.*)'",
            // restating a URL of the registry's adds no URL of the tool's own
            "headers = { Authorization = 'Bearer t' }\n\
             version_list_url = 'https://releases.vendor.example/tool/index.json'",
        ] {
            let scope = scope_of(REGISTRY_ONE_URL, config);
            assert!(matches!(scope, HeaderScope::All), "{config}");
            assert!(sends(
                &scope,
                "https://releases.vendor.example/tool/index.json"
            ));
        }
    }

    #[test]
    fn a_tool_with_no_registry_entry_sends_headers_to_every_url() {
        let scope = scope_of(
            "",
            "url = 'https://a.example/t.zip'\nversion_list_url = 'https://b.example/versions'\n\
             checksum_url = 'https://c.example/SHA256SUMS'\nheaders = { X-Api-Key = 'k' }",
        );
        assert!(matches!(scope, HeaderScope::All));
        for url in [
            "https://a.example/t.zip",
            "https://b.example/versions",
            "https://c.example/SHA256SUMS",
        ] {
            assert!(sends(&scope, url), "{url}");
        }
    }

    #[test]
    fn a_registry_url_gets_headers_on_the_origin_of_a_url_the_tool_set() {
        // The tool lists versions from its own path on the release host: the registry's
        // checksum file is on that origin, its release dates are not.
        let scope = scope_of(
            REGISTRY_ONE_URL,
            "version_list_url = 'https://releases.vendor.example/private/index.json'",
        );
        assert!(sends(
            &scope,
            "https://releases.vendor.example/private/index.json"
        ));
        assert!(scope.sends_to(
            "https://releases.vendor.example/tool/{{ version }}/SHA256SUMS",
            "https://releases.vendor.example/tool/1.0.0/SHA256SUMS",
        ));
        assert!(!sends(
            &scope,
            "https://api.vendor.example/v1/releases/tool"
        ));

        // Another scheme or port is another origin, as it is for a redirect.
        for own in [
            "http://releases.vendor.example/private/index.json",
            "https://releases.vendor.example:8443/private/index.json",
        ] {
            let scope = scope_of(REGISTRY_ONE_URL, &format!("version_list_url = '{own}'"));
            assert!(sends(&scope, own), "{own}");
            assert!(
                !scope.sends_to(
                    "https://releases.vendor.example/tool/{{ version }}/SHA256SUMS",
                    "https://releases.vendor.example/tool/1.0.0/SHA256SUMS",
                ),
                "{own}"
            );
        }
    }

    #[test]
    fn headers_stay_off_a_registry_download_that_wins_over_the_tools_url() {
        let download = "https://vendor.example/download/tool-{{ version }}-linux_x64.tar.xz";
        let rendered = "https://vendor.example/download/tool-1.0.0-linux_x64.tar.xz";

        // The registry's `platforms.<platform>.url` is read before a top-level `url`, so
        // the mirror is not what gets downloaded.
        let scope = scope_of(REGISTRY_PLATFORM_URLS, &format!("url = '{MIRROR_URL}'"));
        assert!(!scope.sends_to(download, rendered));
        assert!(!sends(&scope, "https://vendor.example/install.html"));

        // A `platforms` table of the tool's own replaces the registry's, and the version
        // list is still the registry's.
        for config in [
            format!("[platforms.linux-x64]\nurl = '{MIRROR_URL}'"),
            format!("platforms_linux_x64_url = '{MIRROR_URL}'"),
            format!("'platforms.linux-x64.url' = '{MIRROR_URL}'"),
        ] {
            let scope = scope_of(REGISTRY_PLATFORM_URLS, &config);
            assert!(
                scope.sends_to(MIRROR_URL, "https://mirror.corp.example/tool_1.0.0.zip"),
                "{config}"
            );
            assert!(
                !sends(&scope, "https://vendor.example/install.html"),
                "{config}"
            );
        }
    }

    #[test]
    fn url_option_origin_is_read_without_rendering() {
        let origin = |url: &str| url::Url::parse(url).unwrap().origin();
        for (template, expected) in [
            (MIRROR_URL, Some("https://mirror.corp.example")),
            ("https://host.example", Some("https://host.example")),
            (
                "https://host.example:8443/a",
                Some("https://host.example:8443"),
            ),
            (
                "http://host.example/a?v={{ version }}",
                Some("http://host.example"),
            ),
            (
                "https://u:p@host.example/{{ version }}",
                Some("https://host.example"),
            ),
            // the host is not known until the template is rendered
            ("https://{{ version }}.example/a", None),
            ("https://host.example{{ exec(command='id') }}/a", None),
            ("https://u:{{ version }}@host.example/a", None),
            ("{{ version }}", None),
            ("file:///opt/archives/tool-{{ version }}.tar.gz", None),
            ("not a url", None),
        ] {
            assert_eq!(
                url_option_origin(template),
                expected.map(origin),
                "{template}"
            );
        }

        // A URL whose host cannot be read sends its own request with headers, and adds
        // no origin for the registry's URLs.
        let own = "https://{{ version }}.corp.example/tool.zip";
        let scope = scope_of(REGISTRY_ONE_URL, &format!("url = '{own}'"));
        assert!(scope.sends_to(own, "https://1.0.0.corp.example/tool.zip"));
        assert!(!sends(
            &scope,
            "https://releases.vendor.example/tool/index.json"
        ));
    }

    /// The same decision for a tool of the compiled-in registry, with the options layered by
    /// `resolve_opts_with_layers` as they are for an install and a version listing.
    #[tokio::test]
    async fn headers_for_a_mirror_stay_off_the_urls_of_a_registry_tool() {
        let _config = Config::get().await.unwrap();
        let ba: BackendArg = "sentinel".into();
        let registry = ba.registry_opts();
        let registry_urls: Vec<String> = url_options(&registry)
            .into_iter()
            .map(str::to_string)
            .collect();
        assert!(
            registry_urls.len() > 1,
            "sentinel no longer has http URL options in the registry; use another http tool"
        );

        let own: ToolVersionOptions = toml::from_str(&format!(
            "url = '{MIRROR_URL}'\nheaders = {{ Authorization = 'Bearer t' }}"
        ))
        .unwrap();
        let opts = ba
            .resolve_opts_with_layers(None, Some(own), None)
            .into_effective();
        let scope = HeaderScope::new(&opts, &registry);
        assert!(scope.sends_to(MIRROR_URL, "https://mirror.corp.example/tool_1.0.0.zip"));
        for url in &registry_urls {
            assert!(!sends(&scope, url), "{url}");
        }

        // The config layer of a version listing is the request's effective options, which
        // hold the registry's URLs as well.
        let opts = ba
            .resolve_opts_with_layers(None, Some(opts), None)
            .into_effective();
        let scope = HeaderScope::new(&opts, &registry);
        for url in &registry_urls {
            assert!(!sends(&scope, url), "{url}");
        }

        let headers_only: ToolVersionOptions =
            toml::from_str("headers = { Authorization = 'Bearer t' }").unwrap();
        let opts = ba
            .resolve_opts_with_layers(None, Some(headers_only), None)
            .into_effective();
        let scope = HeaderScope::new(&opts, &registry);
        for url in &registry_urls {
            assert!(sends(&scope, url), "{url}");
        }
    }
}

#[cfg(test)]
mod tree_tests {
    use super::*;
    use crate::backend::platform_target::PlatformTarget;
    use crate::lockfile::PlatformInfo;
    use crate::platform::Platform;
    use std::io::Write;

    fn backend() -> HttpBackend {
        HttpBackend::from_arg(BackendArg::from("http:hello"))
    }

    fn tar_gz(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut builder = jdx_tar::Builder::new(Vec::new());
        for (path, data, mode) in files {
            let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::File);
            header.set_mode(*mode);
            header.set_size(data.len() as u64);
            builder.append_data(&mut header, path, *data).unwrap();
        }
        let tar = builder.into_inner().unwrap();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&tar).unwrap();
        encoder.finish().unwrap()
    }

    fn listed_matches(options: &[(&str, &str)], name: &str, bytes: &[u8], url: &str) {
        let backend = backend();
        let mut tv = crate::backend::static_helpers::test_tool_version(&backend, "1.0.0", options);
        let target = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        tv.lock_platforms.insert(
            target.to_key(),
            PlatformInfo {
                url: Some(url.to_string()),
                ..Default::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let write = |root: &str, bytes: &[u8]| {
            let path = dir.path().join(root).join("0").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let real = write("real", bytes);
        let formats = backend.artifact_formats(&tv, &target, std::slice::from_ref(&real));
        let format = mise_archive_list::Format::from_name(&formats[0].to_string()).unwrap();
        let list = mise_archive_list::list(format, bytes).unwrap();
        let stand_in = write("stand-in", &mise_archive_list::stand_in(0, &list).unwrap());
        let real_dest = dir.path().join("real-install");
        backend
            .unpack_artifacts(&tv, &target, &[real], &real_dest)
            .unwrap();
        let listed_dest = dir.path().join("listed-install");
        backend
            .unpack_artifacts(&tv, &target, &[stand_in], &listed_dest)
            .unwrap();
        assert_eq!(
            crate::install_tree::digest(&real_dest, crate::install_tree::Rule::Unix).unwrap(),
            crate::install_tree::digest_listed(
                &listed_dest,
                &[list],
                crate::install_tree::Rule::Unix
            )
            .unwrap()
        );
    }

    #[test]
    fn http_records_install_trees() {
        let backend = backend();
        let tv = crate::backend::static_helpers::test_tool_version(
            &backend,
            "1.0.0",
            &[("url", "https://example.com/hello-world-1.0.0.tar.gz")],
        );
        assert!(backend.records_install_tree(&tv));
    }

    #[test]
    fn a_redirected_download_is_named_as_an_install_names_it() {
        let backend = backend();
        let linux = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        let name = |options: &[(&str, &str)], recorded: &str, effective: &str| {
            let tv = crate::backend::static_helpers::test_tool_version(&backend, "1.0.0", options);
            locked_artifact_name(&tv.request, &linux, Path::new(recorded), effective)
        };
        let url = ("url", "https://example.com/download.gz");
        assert_eq!(
            name(&[url], "download.gz", "hello.gz").as_deref(),
            Some("hello.gz")
        );
        assert_eq!(
            name(&[url], "tool.gz", "tool.tar.gz").as_deref(),
            Some("tool.tar.gz")
        );
        assert_eq!(name(&[url], "download.gz", "download.gz"), None);
        assert_eq!(name(&[url], "download.gz", "hello"), None);
        assert_eq!(name(&[url], "download.gz", "../hello.gz"), None);
        assert_eq!(
            name(&[url, ("format", "tar.gz")], "download", "hello.gz"),
            None
        );
    }

    #[test]
    fn shared_extraction_does_not_record_an_install_tree() {
        let backend = backend();
        let tv = crate::backend::static_helpers::test_tool_version(
            &backend,
            "1.0.0",
            &[
                ("url", "https://example.com/hello-world-1.0.0.tar.gz"),
                ("shared_extraction", "true"),
            ],
        );
        assert!(!backend.records_install_tree(&tv));
    }

    #[test]
    fn listed_http_archive_matches_the_unpacked_archive() {
        let bytes = tar_gz(&[
            (
                "hello-world-1.0.0/bin/hello-world",
                b"#!/bin/sh\necho hello world\n",
                0o755,
            ),
            ("hello-world-1.0.0/README.md", b"read me", 0o644),
        ]);
        listed_matches(
            &[
                ("url", "https://example.com/hello-world-1.0.0.tar.gz"),
                ("bin_path", "hello-world-1.0.0/bin"),
            ],
            "hello-world-1.0.0.tar.gz",
            &bytes,
            "https://example.com/hello-world-1.0.0.tar.gz",
        );
    }

    #[test]
    fn a_url_whose_name_hides_the_format_is_not_unpacked_for_lock() {
        let backend = backend();
        let tv = crate::backend::static_helpers::test_tool_version(
            &backend,
            "1.0.0",
            &[("url", "https://example.com/download")],
        );
        let target = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        let dir = tempfile::tempdir().unwrap();
        let artifact = dir.path().join("download");
        std::fs::write(&artifact, b"raw").unwrap();
        let err = backend
            .unpack_artifacts(&tv, &target, &[artifact], &dir.path().join("install"))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("whose file name does not say the format"),
            "{err:#}"
        );
    }
}
