//! CycloneDX bills of materials for the tools a project uses.
//!
//! A tool gets its package URL from the lookups `mise audit` makes for it (see
//! [`crate::audit`]), so the two commands identify the same tools. What mise
//! downloads for it, on every locked platform, comes from its `mise.lock`
//! entry.

use std::path::Path;

use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value, json};

use crate::args::BackendArg;
use crate::audit::{self, AdvisoryQuery, OsvPackage};
use crate::backend::ABackend;
use crate::backend::aqua::github_release_tag_from_url;
use crate::file::display_path;
use crate::install_layout::resolver::redact_credentials;
use crate::lockfile::{PlatformInfo, ProvenanceType};
use crate::toolset::{ToolRequest, ToolSource, ToolVersion};

const SPEC_VERSION: &str = "1.6";
/// The `bom-ref` of the project the tools belong to.
const PROJECT_REF: &str = "project";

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
        if let Some(url) = &info.url {
            self.artifact(platform, url, info.checksum.as_deref());
        } else if let Some(checksum) = &info.checksum {
            self.property(format!("mise:checksum:{platform}"), checksum);
        }
        for artifact in &info.additional_artifacts {
            self.artifact(platform, &artifact.url, artifact.checksum.as_deref());
        }
        if let Some(provenance) = &info.provenance {
            self.property(
                format!("mise:provenance:{platform}"),
                provenance.to_string(),
            );
            if let ProvenanceType::Slsa { url: Some(url) } = provenance {
                self.references.insert(Reference {
                    kind: "attestation",
                    url: redact_credentials(url),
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
            url: redact_credentials(url),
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
    /// Keyed by backend, version and package URL: the same tool asked for by
    /// several configs, such as the projects of a monorepo, is one component.
    components: IndexMap<(String, Option<String>, Option<String>), Component>,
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
    pub async fn add(&mut self, backend: &ABackend, tv: &ToolVersion, root: &Path) {
        let queries = audit::advisory_queries(backend, tv).await;
        let mut release = tv.clone();
        release.strip_install_path_identity();
        self.insert(Entry {
            ba: tv.ba(),
            version: Some(portable_version(&release.version)),
            request: &tv.request,
            locked: tv.resolved_from_lockfile(),
            queries,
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
            platforms: std::iter::empty(),
            unsupported_platforms: std::iter::empty(),
            root,
        });
    }

    fn insert<'a>(
        &mut self,
        entry: Entry<
            'a,
            impl Iterator<Item = (&'a String, &'a PlatformInfo)> + Clone,
            impl Iterator<Item = &'a String>,
        >,
    ) {
        let backend = redact_credentials(&entry.ba.full_without_opts());
        let urls = entry
            .platforms
            .clone()
            .filter_map(|(_, info)| info.url.as_deref());
        let identity = identity(&entry.queries, urls);
        let purl = identity.as_ref().map(|i| i.purl.clone());
        let component = self
            .components
            .entry((backend.clone(), entry.version.clone(), purl.clone()))
            .or_insert_with(|| Component {
                name: redact_credentials(&entry.ba.short),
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
        let mut refs = IndexSet::new();
        let components = self
            .components
            .iter()
            .map(|((backend, version, _), component)| {
                let base = component.purl.clone().unwrap_or_else(|| match version {
                    Some(version) => format!("{backend}@{version}"),
                    None => backend.clone(),
                });
                let mut bom_ref = base.clone();
                for n in 2.. {
                    if !refs.contains(&bom_ref) {
                        break;
                    }
                    bom_ref = format!("{base}#{n}");
                }
                let json = component.to_json(&bom_ref);
                refs.insert(bom_ref);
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
            "dependencies": [{"ref": PROJECT_REF, "dependsOn": refs.iter().collect::<Vec<_>>()}],
        });
        if !refs.is_empty() {
            // What each tool is built from is not listed, so its dependencies
            // are not to be read as none.
            bom["compositions"] = json!([{
                "aggregate": "unknown",
                "dependencies": refs.iter().collect::<Vec<_>>(),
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

/// The identity behind a tool's advisory lookups: its repository when there is
/// one, else its registry package, else its Go module.
fn identity<'a>(
    queries: &[AdvisoryQuery],
    locked_urls: impl Iterator<Item = &'a str>,
) -> Option<Identity> {
    let find = |matches: fn(&str) -> bool| {
        queries.iter().find_map(|q| {
            let package = q.packages.iter().find(|p| matches(&p.ecosystem))?;
            Some((package, q.version.as_str()))
        })
    };
    if let Some((package, version)) = find(|e| e == "GIT") {
        return Some(repository_identity(&package.name, version, locked_urls));
    }
    if let Some((package, version)) = find(|e| e != "Go") {
        let kind = match package.ecosystem.as_str() {
            "npm" => "npm",
            "PyPI" => "pypi",
            "crates.io" => "cargo",
            "RubyGems" => "gem",
            "NuGet" => "nuget",
            _ => return None,
        };
        return Some(Identity {
            purl: purl(kind, &package.name, version),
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
        purl: purl("golang", module, &version),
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

fn repository_identity<'a>(
    url: &str,
    version: &str,
    mut locked_urls: impl Iterator<Item = &'a str>,
) -> Identity {
    let vcs = Some(url.to_string());
    if let Some(repo) = url.strip_prefix("https://github.com/") {
        // The release tag mise.lock downloads from is the one that counts.
        let releases = format!("{url}/releases/download/").to_ascii_lowercase();
        let tag = locked_urls
            .find(|locked| locked.to_ascii_lowercase().starts_with(&releases))
            .and_then(github_release_tag_from_url)
            .unwrap_or_else(|| conventional_tag(repo, version));
        return Identity {
            purl: purl("github", repo, &tag),
            vcs,
        };
    }
    // purl has no type for other forges.
    let name = url.rsplit('/').next().unwrap_or(url);
    Identity {
        purl: format!(
            "{}?vcs_url={}",
            purl("generic", name, version),
            encode_purl(&format!("git+{url}")).replace("%2F", "/")
        ),
        vcs,
    }
}

/// The release tag of a core tool, whose downloads are not GitHub releases.
fn conventional_tag(repo: &str, version: &str) -> String {
    let prefix = match repo {
        "nodejs/node" | "python/cpython" | "denoland/deno" => "v",
        "oven-sh/bun" => "bun-v",
        "erlang/otp" => "OTP-",
        _ => "",
    };
    if version.starts_with(|c: char| c.is_ascii_digit()) {
        format!("{prefix}{version}")
    } else {
        version.to_string()
    }
}

/// `pkg:<kind>/<namespace>/<name>@<version>`, where `path` is the namespace and
/// name.
fn purl(kind: &str, path: &str, version: &str) -> String {
    let path = path
        .split('/')
        .map(encode_purl)
        .collect::<Vec<_>>()
        .join("/");
    format!("pkg:{kind}/{path}@{}", encode_purl(version))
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
        Some(path) => format!("path:{}", display_path(path)),
        None => redact_credentials(version),
    }
}

/// What asked for a tool, without the user's home directory: the document is
/// handed to others.
fn source_label(source: &ToolSource, root: &Path) -> String {
    match source {
        ToolSource::ToolVersions(path)
        | ToolSource::MiseToml(path)
        | ToolSource::MiseTomlDaemon(path)
        | ToolSource::IdiomaticVersionFile(path)
        | ToolSource::ToolStub(path) => match path.strip_prefix(root) {
            Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
            Err(_) => display_path(path),
        },
        ToolSource::Environment(name, _) => name.clone(),
        ToolSource::Argument => "argument".to_string(),
        ToolSource::Unknown => "unknown".to_string(),
    }
}

#[cfg(test)]
mod tests;
