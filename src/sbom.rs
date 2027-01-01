//! CycloneDX bills of materials for the tools a project uses.
//!
//! A tool gets its package URL from the lookups `mise audit` makes for it (see
//! [`crate::audit`]), so the two commands identify the same tools. What mise
//! downloads for it, on every locked platform, comes from its `mise.lock`
//! entry.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use mise_util::redactions::strip_credentials_in_value;
use serde_json::{Map, Value, json};

use crate::args::BackendArg;
use crate::audit::{self, AdvisoryQuery, OsvPackage};
use crate::backend::backend_type::BackendType;
use crate::backend::github::custom_api_download_url;
use crate::backend::{ABackend, release_tag_from_download_url, release_tag_from_url};
use crate::config::Config;
use crate::file::display_path;
use crate::lockfile::{PlatformInfo, ProvenanceType, strip_lock_option_credentials};
use crate::path::strip_tilde_home;
use crate::toolset::{ToolRequest, ToolSource, ToolVersion};

const SPEC_VERSION: &str = "1.6";
/// The `bom-ref` of the project the tools belong to.
const PROJECT_REF: &str = "project";
/// The tool options that say where a tool comes from, which are written into
/// the document. Others can hold headers and other secrets.
const SOURCE_OPTIONS: [&str; 7] = [
    "api_url",
    "channel",
    "index",
    "registry",
    "registry_url",
    "source",
    "url",
];

/// What tells one component from another: backend, version, package URL and
/// the options that change what is installed.
type Key = (
    String,
    Option<String>,
    Option<String>,
    BTreeMap<String, String>,
);

/// A link from a component to something outside the document.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Reference {
    kind: &'static str,
    url: String,
    platform: Option<String>,
    /// Algorithm, as CycloneDX names it, and hex digest.
    hashes: Vec<(&'static str, String)>,
}

#[derive(Debug, Default)]
struct Component {
    name: String,
    version: Option<String>,
    purl: Option<String>,
    references: IndexSet<Reference>,
    properties: IndexSet<(String, String)>,
}

impl Component {
    fn property(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.properties.insert((name.into(), value.into()));
    }

    /// What `mise.lock` records for `platform`.
    fn platform(&mut self, platform: &str, info: &PlatformInfo) {
        if let Some(url) = download_url(info.url.as_deref(), info.url_api.as_deref()) {
            self.artifact(platform, url, info.checksum.as_deref());
        } else if let Some(checksum) = &info.checksum {
            self.property(format!("mise:checksum:{platform}"), checksum);
        }
        for artifact in &info.additional_artifacts {
            if let Some(url) = download_url(Some(&artifact.url), artifact.url_api.as_deref()) {
                self.artifact(platform, url, artifact.checksum.as_deref());
            }
        }
        if let Some(provenance) = &info.provenance {
            self.property(
                format!("mise:provenance:{platform}"),
                provenance.to_string(),
            );
            if let ProvenanceType::Slsa { url: Some(url) } = provenance {
                self.references.insert(Reference {
                    kind: "attestation",
                    url: without_credentials(url),
                    platform: Some(platform.to_string()),
                    hashes: vec![],
                });
            }
        }
        let fields = [
            ("signer", info.signer.clone()),
            ("attested_by", info.attested_by.clone()),
            (
                "checksum_source",
                info.checksum_source.map(|s| s.to_string()),
            ),
            ("install", info.install.clone()),
        ];
        for (field, value) in fields {
            if let Some(value) = value {
                self.property(format!("mise:{field}:{platform}"), value);
            }
        }
    }

    fn artifact(&mut self, platform: &str, url: &str, checksum: Option<&str>) {
        let hash = checksum.and_then(cyclonedx_hash);
        // An algorithm CycloneDX has no name for is kept as mise.lock has it.
        if let (None, Some(checksum)) = (&hash, checksum) {
            self.property(format!("mise:checksum:{platform}"), checksum);
        }
        self.references.insert(Reference {
            kind: "distribution",
            url: without_credentials(url),
            platform: Some(platform.to_string()),
            hashes: hash.into_iter().collect(),
        });
    }

    fn to_json(&self, bom_ref: &str) -> Value {
        let mut component = Map::new();
        component.insert("type".into(), "application".into());
        component.insert("bom-ref".into(), bom_ref.into());
        component.insert("name".into(), self.name.clone().into());
        if let Some(version) = &self.version {
            component.insert("version".into(), version.clone().into());
        }
        if let Some(purl) = &self.purl {
            component.insert("purl".into(), purl.clone().into());
        }
        if !self.references.is_empty() {
            let references = self
                .references
                .iter()
                .map(|r| {
                    let mut reference = json!({"type": r.kind, "url": r.url});
                    if let Some(platform) = &r.platform {
                        reference["comment"] = platform.clone().into();
                    }
                    if !r.hashes.is_empty() {
                        reference["hashes"] = r
                            .hashes
                            .iter()
                            .map(|(alg, content)| json!({"alg": alg, "content": content}))
                            .collect();
                    }
                    reference
                })
                .collect();
            component.insert("externalReferences".into(), references);
        }
        if !self.properties.is_empty() {
            let properties = self
                .properties
                .iter()
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect();
            component.insert("properties".into(), properties);
        }
        Value::Object(component)
    }
}

/// A bill of materials being put together.
#[derive(Debug)]
pub struct Bom {
    project: String,
    /// The same tool asked for by several configs, such as the projects of a
    /// monorepo, is one component.
    components: IndexMap<Key, Component>,
}

impl Bom {
    pub fn new(project: impl Into<String>) -> Self {
        Self {
            project: project.into(),
            components: IndexMap::new(),
        }
    }

    /// Adds a resolved tool version. `root` is the directory config paths are
    /// given relative to.
    pub async fn add(
        &mut self,
        config: &Arc<Config>,
        backend: &ABackend,
        tv: &ToolVersion,
        root: &Path,
    ) {
        let mut asked = tv.clone();
        if backend.get_type() == BackendType::Core {
            asked.version = plain_core_version(&backend.tool_name(), &tv.version).to_string();
        }
        let queries = audit::advisory_queries(config, backend, &asked).await;
        let mut release = tv.clone();
        release.strip_install_path_identity();
        let release_tag = match repository(&queries) {
            Some((repo, version)) => {
                let urls = tv.lock_platforms.values().filter_map(|i| i.url.as_deref());
                match known_tag(backend.get_type(), repo, version, urls) {
                    Some(tag) => Some(tag),
                    None => listed_tag(config, backend, repo, version).await,
                }
            }
            None => None,
        };
        self.insert(Entry {
            ba: tv.ba(),
            version: Some(portable_version(&release.version)),
            request: &tv.request,
            locked: tv.resolved_from_lockfile(),
            queries,
            release_tag,
            options: backend.install_identity_options(tv),
            platforms: tv.lock_platforms.iter(),
            unsupported_platforms: tv.lock_unsupported_platforms.iter(),
            root,
        });
    }

    /// Adds a request that resolved to no version, so it is still listed.
    pub fn add_unresolved(&mut self, ba: &BackendArg, request: &ToolRequest, root: &Path) {
        self.insert(Entry {
            ba,
            version: None,
            request,
            locked: false,
            queries: vec![],
            release_tag: None,
            options: BTreeMap::new(),
            platforms: std::iter::empty(),
            unsupported_platforms: std::iter::empty(),
            root,
        });
    }

    fn insert<'a>(
        &mut self,
        entry: Entry<
            'a,
            impl Iterator<Item = (&'a String, &'a PlatformInfo)>,
            impl Iterator<Item = &'a String>,
        >,
    ) {
        let backend = without_credentials(&entry.ba.full_without_opts());
        let identity = identity(&entry.queries, entry.release_tag.as_deref());
        let purl = identity.as_ref().map(|i| i.purl.clone());
        let component = self
            .components
            .entry((
                backend.clone(),
                entry.version.clone(),
                purl.clone(),
                entry.options.clone(),
            ))
            .or_insert_with(|| Component {
                name: without_credentials(&entry.ba.short),
                version: entry.version.clone(),
                purl,
                ..Default::default()
            });
        component.property("mise:backend", backend);
        component.property("mise:requested", portable_version(&entry.request.version()));
        component.property(
            "mise:source",
            source_label(entry.request.source(), entry.root),
        );
        if entry.version.is_some() {
            component.property("mise:locked", entry.locked.to_string());
        } else {
            component.property("mise:resolved", "false");
        }
        for (name, value) in &entry.options {
            if SOURCE_OPTIONS.contains(&name.as_str()) {
                let value = without_credentials(&strip_lock_option_credentials(value));
                component.property(format!("mise:option:{name}"), value);
            }
        }
        if let Some(url) = identity.and_then(|i| i.vcs) {
            component.references.insert(Reference {
                kind: "vcs",
                url,
                platform: None,
                hashes: vec![],
            });
        }
        for (platform, info) in entry.platforms {
            component.platform(platform, info);
        }
        for platform in entry.unsupported_platforms {
            component.property("mise:unsupported_platform", platform);
        }
    }

    /// The `name@version` of each tool without a package URL.
    pub fn without_purl(&self) -> Vec<String> {
        self.components
            .values()
            .filter(|c| c.purl.is_none())
            .filter_map(|c| Some(format!("{}@{}", c.name, c.version.as_ref()?)))
            .collect()
    }

    /// The CycloneDX document. Each one gets its own serial number and the
    /// time it was made at.
    pub fn document(&self) -> Value {
        let mut taken = HashSet::from([PROJECT_REF.to_string()]);
        let mut refs = vec![];
        let components = self
            .components
            .iter()
            .map(|((backend, version, ..), component)| {
                let base = component.purl.clone().unwrap_or_else(|| match version {
                    Some(version) => format!("{backend}@{version}"),
                    None => backend.clone(),
                });
                let mut bom_ref = base.clone();
                for n in 2.. {
                    if taken.insert(bom_ref.clone()) {
                        break;
                    }
                    bom_ref = format!("{base}#{n}");
                }
                let json = component.to_json(&bom_ref);
                refs.push(bom_ref);
                json
            })
            .collect::<Vec<_>>();

        let mut bom = json!({
            "$schema": format!("http://cyclonedx.org/schema/bom-{SPEC_VERSION}.schema.json"),
            "bomFormat": "CycloneDX",
            "specVersion": SPEC_VERSION,
            "serialNumber": format!("urn:uuid:{}", uuid::Uuid::new_v4()),
            "version": 1,
            "metadata": {
                "timestamp": jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
                "lifecycles": [{"phase": "pre-build"}],
                "tools": {"components": [{
                    "type": "application",
                    "name": "mise",
                    "version": env!("CARGO_PKG_VERSION"),
                }]},
                "component": {"type": "application", "bom-ref": PROJECT_REF, "name": self.project},
            },
            "components": components,
            "dependencies": [{"ref": PROJECT_REF, "dependsOn": &refs}],
        });
        if !refs.is_empty() {
            // What each tool is built from is not listed, so its dependencies
            // are not to be read as none.
            bom["compositions"] = json!([{
                "aggregate": "unknown",
                "dependencies": refs,
            }]);
        }
        bom
    }
}

struct Entry<'a, P, U> {
    ba: &'a BackendArg,
    version: Option<String>,
    request: &'a ToolRequest,
    locked: bool,
    queries: Vec<AdvisoryQuery>,
    /// The release tag, for a tool identified by a GitHub repository.
    release_tag: Option<String>,
    options: BTreeMap<String, String>,
    platforms: P,
    unsupported_platforms: U,
    root: &'a Path,
}

/// What a tool is released as.
#[derive(Debug, PartialEq)]
struct Identity {
    /// <https://github.com/package-url/purl-spec>
    purl: String,
    /// The repository, for a tool identified by one.
    vcs: Option<String>,
}

/// The first of the lookups' packages whose ecosystem `matches`, with the
/// version looked up.
fn package(queries: &[AdvisoryQuery], matches: fn(&str) -> bool) -> Option<(&OsvPackage, &str)> {
    queries.iter().find_map(|q| {
        let package = q.packages.iter().find(|p| matches(&p.ecosystem))?;
        Some((package, q.version.as_str()))
    })
}

/// The repository URL of a tool looked up by one, with the version.
fn repository(queries: &[AdvisoryQuery]) -> Option<(&str, &str)> {
    package(queries, |e| e == "GIT").map(|(p, version)| (p.name.as_str(), version))
}

/// The identity behind a tool's advisory lookups: its repository when there is
/// one, else its registry package, else its Go module. `release_tag` is that of
/// a GitHub repository's release.
fn identity(queries: &[AdvisoryQuery], release_tag: Option<&str>) -> Option<Identity> {
    if let Some((url, version)) = repository(queries) {
        return Some(repository_identity(url, version, release_tag));
    }
    if let Some((package, version)) = package(queries, |e| e != "Go") {
        let kind = match package.ecosystem.as_str() {
            "npm" => "npm",
            "PyPI" => "pypi",
            "crates.io" => "cargo",
            "RubyGems" => "gem",
            "NuGet" => "nuget",
            _ => return None,
        };
        return Some(Identity {
            purl: purl(kind, &package.name, Some(version)),
            vcs: None,
        });
    }
    let query = queries.iter().find(|q| !q.packages.is_empty())?;
    let module = go_module(&query.packages)?;
    let version = &query.version;
    // Go module versions carry a `v`; the standard library's do not.
    let version = if module != "stdlib" && version.starts_with(|c: char| c.is_ascii_digit()) {
        format!("v{version}")
    } else {
        version.clone()
    };
    Some(Identity {
        purl: purl("golang", module, Some(&version)),
        vcs: None,
    })
}

/// The module of a `go:` tool, among the prefixes of its package path (longest
/// first): without asking a module proxy, it is taken to end before `cmd/`,
/// where Go modules keep their programs.
fn go_module(packages: &[OsvPackage]) -> Option<&str> {
    packages
        .iter()
        .map(|p| p.name.as_str())
        .find(|name| !name.split('/').any(|part| part == "cmd"))
}

fn repository_identity(url: &str, version: &str, release_tag: Option<&str>) -> Identity {
    let vcs = Some(url.to_string());
    if let Some(repo) = url.strip_prefix("https://github.com/") {
        return Identity {
            purl: purl("github", repo, release_tag),
            vcs,
        };
    }
    // purl has no type for other forges.
    let name = url.rsplit('/').next().unwrap_or(url);
    Identity {
        purl: format!(
            "{}?vcs_url={}",
            purl("generic", name, Some(version)),
            encode_purl(&format!("git+{url}")).replace("%2F", "/")
        ),
        vcs,
    }
}

/// A core tool's version as a plain number. Offline, it stays as the config
/// writes it, which can be the release tag or have a `v`, and the lookup of a
/// core tool only takes numbers.
fn plain_core_version<'a>(tool: &str, version: &'a str) -> &'a str {
    let prefix = match tool {
        "go" | "node" | "python" | "deno" => "v",
        "bun" => "bun-v",
        "erlang" => "OTP-",
        _ => return version,
    };
    version
        .strip_prefix(prefix)
        .or_else(|| version.strip_prefix('v'))
        .filter(|plain| plain.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(version)
}

/// The release tag of `version` that needs no lookup: the one mise.lock
/// downloads a release asset or source archive from, else, for a core tool,
/// how its repository names tags, as its downloads are not GitHub releases.
/// Another backend's version can be the tag already, so nothing is added to it.
fn known_tag<'a>(
    backend: BackendType,
    repo_url: &str,
    version: &str,
    mut locked_urls: impl Iterator<Item = &'a str>,
) -> Option<String> {
    let locked = locked_urls.find_map(|url| {
        release_tag_from_download_url(url, repo_url)
            .or_else(|| release_tag_from_archive_url(url, repo_url))
    });
    if locked.is_some() || backend != BackendType::Core {
        return locked;
    }
    let prefix = match repo_url.strip_prefix("https://github.com/")? {
        "nodejs/node" | "python/cpython" | "denoland/deno" => "v",
        "oven-sh/bun" => "bun-v",
        "erlang/otp" => "OTP-",
        _ => return None,
    };
    Some(format!("{prefix}{version}"))
}

/// The tag in a source archive URL,
/// `<repo_web_url>/archive/refs/tags/<tag>.tar.gz`.
fn release_tag_from_archive_url(url: &str, repo_web_url: &str) -> Option<String> {
    let prefix = format!("{}/archive/refs/tags/", repo_web_url.trim_end_matches('/'));
    let head = url.get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(&prefix) {
        return None;
    }
    let file = &url[prefix.len()..];
    let tag = file
        .strip_suffix(".tar.gz")
        .or_else(|| file.strip_suffix(".zip"))
        .filter(|tag| !tag.is_empty())?;
    urlencoding::decode(tag).ok().map(|tag| tag.into_owned())
}

/// The release tag the tool's version list records for `version`, listed with
/// the options of the `config` that asks for the tool. `None` when
/// mise cannot tell: a package URL does not name a guessed tag.
async fn listed_tag(
    config: &Arc<Config>,
    backend: &ABackend,
    repo_url: &str,
    version: &str,
) -> Option<String> {
    // A git install names the tag itself.
    if matches!(backend.get_type(), BackendType::Cargo | BackendType::Pipx) {
        return Some(version.to_string());
    }
    let versions = match backend.list_remote_versions_with_info(config).await {
        Ok(versions) => versions,
        Err(err) => {
            debug!("no release tag for {}@{version}: {err:#}", backend.id());
            return None;
        }
    };
    let url = versions
        .into_iter()
        .find(|v| v.version == version)?
        .release_url?;
    release_tag_from_url(&url, repo_url)
}

/// `pkg:<kind>/<namespace>/<name>@<version>`, where `path` is the namespace and
/// name.
fn purl(kind: &str, path: &str, version: Option<&str>) -> String {
    let path = path
        .split('/')
        .map(encode_purl)
        .collect::<Vec<_>>()
        .join("/");
    match version {
        Some(version) => format!("pkg:{kind}/{path}@{}", encode_purl(version)),
        None => format!("pkg:{kind}/{path}"),
    }
}

fn encode_purl(part: &str) -> String {
    urlencoding::encode(part).replace("%3A", ":")
}

/// A `<algorithm>:<hex>` checksum as CycloneDX names it.
fn cyclonedx_hash(checksum: &str) -> Option<(&'static str, String)> {
    let (algorithm, hex) = checksum.split_once(':')?;
    let (name, len) = match algorithm {
        "sha256" => ("SHA-256", 64),
        "sha512" => ("SHA-512", 128),
        "sha384" => ("SHA-384", 96),
        "sha1" => ("SHA-1", 40),
        "md5" => ("MD5", 32),
        "blake3" => ("BLAKE3", 64),
        _ => return None,
    };
    (hex.len() == len && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| (name, hex.to_ascii_lowercase()))
}

/// A version without what only means something on this machine: the home
/// directory in a `path:` version, and any login in a URL.
fn portable_version(version: &str) -> String {
    match version.strip_prefix("path:") {
        Some(path) => format!("path:{}", portable_path(Path::new(path))),
        None => without_credentials(version),
    }
}

/// `value` without the login or credential parameters of any URL in it. The
/// other query parameters can choose what is downloaded, so they stay.
fn without_credentials(value: &str) -> String {
    strip_credentials_in_value(value).into_owned()
}

/// `path` with the home directory, which names the user, written as `~/…` on
/// every platform: the document is handed to others.
fn portable_path(path: &Path) -> String {
    match strip_tilde_home(path) {
        Some(rest) => std::iter::once("~".into())
            .chain(rest.components().map(|c| c.as_os_str().to_string_lossy()))
            .collect::<Vec<_>>()
            .join("/"),
        None => display_path(path),
    }
}

/// Where a locked install downloads an artifact from: the API URL for a forge
/// on a custom API, else the recorded URL.
fn download_url<'a>(url: Option<&'a str>, url_api: Option<&'a str>) -> Option<&'a str> {
    url_api.and_then(custom_api_download_url).or(url)
}

/// What asked for a tool, without the user's home directory: the document is
/// handed to others.
fn source_label(source: &ToolSource, root: &Path) -> String {
    match source {
        ToolSource::ToolVersions(path)
        | ToolSource::MiseToml(path)
        | ToolSource::MiseTomlDaemon(path)
        | ToolSource::IdiomaticVersionFile(path)
        | ToolSource::ToolStub(path)
        | ToolSource::Task { path, .. } => match path.strip_prefix(root) {
            Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
            Err(_) => portable_path(path),
        },
        ToolSource::Environment(name, _) => name.clone(),
        ToolSource::Argument => "argument".to_string(),
        ToolSource::Unknown => "unknown".to_string(),
    }
}

#[cfg(test)]
mod tests;
