pub mod bootstrap_plugins;
mod extra_bindings;
pub mod generate;
mod graph;
mod native_packages;
pub mod skills;
mod superseded;
pub mod transaction;
pub mod write;

use extra_bindings::{ExtraBinding, preserve_extra_bindings, task_tool_bindings};
pub use graph::sidecar_root;
pub use graph::symlink_below;
pub(crate) use graph::{GraphRef, NativeGraph};
use superseded::superseded_tools;
pub use superseded::{forget_config_changes, reload_config_after_install};

use crate::args::BackendArg;
use crate::backend::backend_type::BackendType;
use crate::backend::conda::CondaBackend;
use crate::backend::platform_target::PlatformTarget;
use crate::backend::{self, Backend};
use crate::config::{
    Config, ConfigMap, Settings, SettingsExt, config_is_on_share, skip_config_on_share,
};
use crate::env;
use crate::file;
use crate::file::display_path;
use crate::path::PathExt;
use crate::platform::Platform;
use crate::toolset::tool_request::LockfileScope;
use crate::toolset::{ToolRequest, ToolSource, ToolVersion, ToolVersionOptions, Toolset};
use crate::ui::style::display_path_escaped;
use indexmap::IndexSet;
use itertools::Itertools;
use jdx_err::{Report, Result, WrapErr, bail, err};
use mise_util::yaml;
use path_absolutize::Absolutize;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock as Lazy;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use toml_edit::DocumentMut;
use xx::regex;

/// Global caches for lockfile data - declared here so invalidation can access them
static ALL_LOCKFILES_CACHE: Lazy<Mutex<HashMap<Vec<PathBuf>, Arc<Lockfile>>>> =
    Lazy::new(Default::default);
type LockfilesByPrecedence = HashMap<Vec<PathBuf>, Arc<Vec<Arc<Lockfile>>>>;
/// The lockfiles [`read_all_lockfiles`] merges, highest precedence first,
/// filled alongside its cache.
static LOCKFILES_BY_PRECEDENCE_CACHE: Lazy<Mutex<LockfilesByPrecedence>> =
    Lazy::new(Default::default);
type LegacyLockfilePathsCacheKey = (PathBuf, Option<bool>, Vec<String>);
static LEGACY_LOCKFILE_PATHS_CACHE: Lazy<
    Mutex<HashMap<LegacyLockfilePathsCacheKey, IndexSet<PathBuf>>>,
> = Lazy::new(Default::default);
/// The modification time and length a lockfile had when it was parsed.
type FileStamp = (Option<std::time::SystemTime>, u64);
/// Lockfiles as [`Lockfile::read`] returned them, by path. The merged view and
/// each config's own view read the same files into separate caches, and parsing
/// a lockfile that covers every platform costs more than the lookups it serves.
static PARSED_LOCKFILE_CACHE: Lazy<Mutex<ParsedLockfiles>> = Lazy::new(Default::default);
/// The dependency graphs [`Lockfile::drop_what_needs_trust`] dropped, by tool,
/// version, lock options, graph kind (`aube` or `uv`) and the lockfile that
/// held each. An install that then finds no graph says why instead of asking
/// for a `mise lock` that would write the same graph again. A uv graph is kept
/// unread, to be loaded only if an error asks about it.
type IgnoredGraphKey = (
    String,
    String,
    BTreeMap<String, String>,
    &'static str,
    PathBuf,
);
type IgnoredGraphs = HashMap<IgnoredGraphKey, Option<GraphRef<UvLock>>>;
static IGNORED_GRAPHS: Lazy<Mutex<IgnoredGraphs>> = Lazy::new(Default::default);
/// What [`read_all_lockfiles`] derives once per [`Config`]: the paths that key
/// the shared cache, plus the monorepo/legacy discovery results the cache-miss
/// path needs, so a miss doesn't repeat that discovery.
pub(crate) struct LockfileDiscovery {
    cache_key: Vec<PathBuf>,
    /// [`tools_pinned_by_version_files`], which the merged views leave out.
    pinned_by_version_files: BTreeSet<String>,
    monorepo_root: Option<PathBuf>,
    legacy_lockfiles: IndexSet<PathBuf>,
    outdated_warning_checked: AtomicBool,
    outdated_warning_suppressed: AtomicBool,
    /// [`get_locked_backend_for_version`]'s answers. Every [`BackendArg::full`]
    /// asks, so a `mise run` asks thousands of times about a few dozen tools.
    locked_backends: Mutex<LockedBackends>,
    /// Parsed files are shared, but only this config knows which lockfiles it
    /// trusts. A task's `mise_env` may load an owner the invocation didn't.
    single_lockfiles: Mutex<SingleLockfiles>,
}

#[derive(Default)]
struct SingleLockfiles {
    generation: u64,
    by_path: HashMap<SingleLockfileKey, Arc<Lockfile>>,
}

#[derive(Hash, PartialEq, Eq)]
struct SingleLockfileKey {
    primary: PathBuf,
    legacy: Option<PathBuf>,
    // A stub can have its own trusted config outside the loaded hierarchy.
    stub: Option<PathBuf>,
}

/// Locked backends by tool, as the lockfiles read at [`CACHE_GENERATION`]
/// `generation` recorded them. A tool's entries are scanned once, however
/// many of its versions are asked about.
#[derive(Default)]
struct LockedBackends {
    generation: u64,
    by_tool: HashMap<String, Arc<LockedTool>>,
}

/// What a tool's lock entries say about its backend, for any requested version;
/// see [`locked_backend`].
#[derive(Debug, Default)]
struct LockedTool {
    /// The first entry's backend, for a request without a version.
    first: Option<String>,
    /// The backend every entry shares, for a version that has no entry.
    shared: Option<String>,
    /// The first entry's backend for each locked version.
    by_version: HashMap<String, Option<String>>,
}

impl LockedTool {
    fn new(entries: &[&LockfileTool]) -> Self {
        let first = entries.first().and_then(|tool| tool.backend.clone());
        let shared = entries
            .iter()
            .all(|tool| tool.backend == first)
            .then(|| first.clone())
            .flatten();
        let mut by_version = HashMap::new();
        for tool in entries {
            by_version
                .entry(tool.version.clone())
                .or_insert_with(|| tool.backend.clone());
        }
        Self {
            first,
            shared,
            by_version,
        }
    }

    fn backend(&self, version: Option<&str>) -> Option<String> {
        let Some(version) = version else {
            return self.first.clone();
        };
        match self.by_version.get(version) {
            Some(backend) => backend.clone(),
            None => self.shared.clone(),
        }
    }
}

/// Counts [`invalidate_caches`] calls, so answers derived from cached lockfiles
/// are dropped with them.
static CACHE_GENERATION: AtomicU64 = AtomicU64::new(0);

const LOCKFILE_HEADER_PREFIX: &str = "# @generated - this file is auto-generated by `mise lock` ";
const DEFAULT_LOCKFILE_DOC_URL: &str = "https://mise.jdx.dev/dev-tools/mise-lock.html";

/// Invalidate all lockfile caches. Call this after modifying a lockfile.
pub fn invalidate_caches() {
    advance_generation_after(clear_lockfile_caches);
}

/// Runs `clear`, then advances [`CACHE_GENERATION`]. A lookup that read the
/// generation before the advance keeps its answer under the older generation,
/// which is dropped, whatever caches it read; one that reads it after finds the
/// caches already cleared.
fn advance_generation_after(clear: impl FnOnce()) {
    clear();
    CACHE_GENERATION.fetch_add(1, Ordering::SeqCst);
}

/// Parsed files first, then the shared views built from them. A view is built while
/// its cache's lock is held, so clearing it waits for a build in progress and
/// drops what that build stored, and a view built after the parsed files are
/// cleared reads the files again. The precedence view is stored while the
/// merged view's lock is held, so it is cleared after the merged view.
fn clear_lockfile_caches() {
    if let Ok(mut cache) = PARSED_LOCKFILE_CACHE.lock() {
        cache.clear();
    }
    if let Ok(mut cache) = LEGACY_LOCKFILE_PATHS_CACHE.lock() {
        cache.clear();
    }
    if let Ok(mut cache) = ALL_LOCKFILES_CACHE.lock() {
        cache.clear();
    }
    if let Ok(mut cache) = LOCKFILES_BY_PRECEDENCE_CACHE.lock() {
        cache.clear();
    }
}

/// A shorter lockfile parses faster than a cache file is opened and read.
const LOCKFILE_ENTRIES_CACHE_MIN_LEN: usize = 4096;

/// Bump this when [`CachedEntries`] changes shape or [`LockfileEntries::parse`]
/// changes what it returns. Each cache entry is also keyed by the build time,
/// but Cargo does not rerun `build.rs` for an edit to this file alone, so a
/// rebuilt dev binary can keep the build time of the one before it.
const LOCKFILE_ENTRIES_CACHE_REVISION: u32 = 4;

/// What a lockfile's text says on its own: its revision, each tool's entries,
/// and the sections [`Lockfile::read`] reads after them. Nothing here depends
/// on where the file is, on the settings, or on the registry, so two lockfiles
/// with the same text have the same entries. [`Lockfile::read`] does the rest
/// on every read: sidecar paths, backend names, the entries it warns about and
/// ignores, and the checks on the revision.
#[derive(Debug)]
struct LockfileEntries {
    /// The text holds no keys at all.
    empty: bool,
    lockfile_version: u32,
    /// Each tool's entries, in the parser's order.
    tools: Vec<(String, Vec<LockfileTool>)>,
    /// Every top-level key other than the revision and the tools.
    rest: toml::Table,
}

impl LockfileEntries {
    /// The entries `content` parses to. Reading a lockfile that covers every
    /// platform is mostly parsing its text and checking each entry, and every
    /// command reads it, so the entries are kept in the cache directory, in a
    /// file named by a hash of `content` and by this build of mise: a lockfile
    /// that changed in any way names another file, so no edit can be answered
    /// from an older parse, and another mise checks the text itself. Only
    /// entries that parsed are kept, so a lockfile with an error reports it on
    /// every read. `toml_err` turns a syntax error into the one to report.
    fn of(content: &str, toml_err: impl FnOnce(toml::de::Error) -> Report) -> Result<Self> {
        Self::of_under(&crate::dirs::CACHE.join("lockfiles"), content, toml_err)
    }

    /// [`Self::of`] with its cache entries in `cache_dir`.
    fn of_under(
        cache_dir: &Path,
        content: &str,
        toml_err: impl FnOnce(toml::de::Error) -> Report,
    ) -> Result<Self> {
        if content.len() < LOCKFILE_ENTRIES_CACHE_MIN_LEN {
            return Ok(Self::parse(content, toml_err, false)?.0);
        }
        let hash = blake3::hash(content.as_bytes()).to_hex();
        let name = format!("{hash}.entries.msgpack.z");
        Self::of_in(&cache_dir.join(name), content, toml_err)
    }

    fn of_in(
        cache_file: &Path,
        content: &str,
        toml_err: impl FnOnce(toml::de::Error) -> Report,
    ) -> Result<Self> {
        let cache = crate::cache::CacheManagerBuilder::new(cache_file)
            .with_cache_key(format!(
                "{LOCKFILE_ENTRIES_CACHE_REVISION}:{}",
                crate::build_time::built_info::BUILT_TIME_UTC
            ))
            .with_positional_fields()
            .build::<CachedEntries>();
        if cache.has_fresh_value() {
            match cache.get_cached().and_then(Self::try_from) {
                Ok(entries) => return Ok(entries),
                Err(err) => debug!("failed to read {}: {err:#}", display_path(cache_file)),
            }
        }
        let (entries, graph_sources) = Self::parse(content, toml_err, true)?;
        // A cache directory that cannot be written is not worth a warning on
        // every prompt.
        if let Err(err) = cache.write(&CachedEntries::new(&entries, graph_sources)) {
            debug!("failed to write {}: {err:#}", display_path(cache_file));
        }
        Ok(entries)
    }

    /// Parses `content`. With `keep_graph_sources`, also returns the parsed
    /// TOML of each entry that holds a dependency graph, in the order the
    /// entries appear: a graph is not kept in the cache in its typed form, so
    /// [`CachedEntries`] stores those entries as they were written.
    fn parse(
        content: &str,
        toml_err: impl FnOnce(toml::de::Error) -> Report,
        keep_graph_sources: bool,
    ) -> Result<(Self, Vec<toml::Value>)> {
        let mut table: toml::Table = toml::from_str(content).map_err(toml_err)?;
        if table.is_empty() {
            let entries = Self {
                empty: true,
                lockfile_version: 0,
                tools: vec![],
                rest: table,
            };
            return Ok((entries, vec![]));
        }
        let lockfile_version = table
            .remove("lockfile_version")
            .map(|value| value.try_into())
            .transpose()?
            .unwrap_or(0);
        if lockfile_version > BOOTSTRAP_PLUGINS_LOCKFILE_VERSION {
            bail!(
                "unsupported lockfile version {lockfile_version}; this mise supports up to version {BOOTSTRAP_PLUGINS_LOCKFILE_VERSION}"
            );
        }
        let tools_table = table
            .remove("tools")
            .map(into_table)
            .transpose()?
            .unwrap_or_default();
        let mut graph_sources = vec![];
        let mut tools = Vec::with_capacity(tools_table.len());
        for (short, value) in tools_table {
            let toml::Value::Array(arr) = value else {
                bail!(
                    "invalid lockfile format for tool {short}: expected array ([[tools.{short}]])"
                );
            };
            let mut versions = Vec::with_capacity(arr.len());
            for value in arr {
                let holds_graph = value.get("aube").is_some() || value.get("uv").is_some();
                let source = (keep_graph_sources && holds_graph).then(|| value.clone());
                versions.push(LockfileTool::try_from(value)?);
                graph_sources.extend(source);
            }
            tools.push((short, versions));
        }
        let entries = Self {
            empty: false,
            lockfile_version,
            tools,
            rest: table,
        };
        Ok((entries, graph_sources))
    }
}

/// [`LockfileEntries`] as the cache file holds them. The `Cached*` types
/// mirror the lockfile's own field for field, with nothing skipped or
/// defaulted, because the cache has to return every field the parser set: the
/// lockfile types' own serialization is the lockfile format, which leaves
/// fields out. Each conversion names every field, so a field added to a
/// lockfile type does not compile until it is added here.
#[derive(Clone, Serialize, Deserialize)]
struct CachedEntries {
    empty: bool,
    lockfile_version: u32,
    tools: Vec<(String, Vec<CachedToolEntry>)>,
    rest: Vec<(String, CachedValue)>,
}

#[derive(Clone, Serialize, Deserialize)]
enum CachedToolEntry {
    Typed(CachedTool),
    /// An entry with a dependency graph, as its parsed TOML: reading it back
    /// runs the same [`LockfileTool::try_from`] the lockfile's text went
    /// through.
    Source(CachedValue),
}

/// A TOML value. The cache file names no fields, and `toml::Value` tells a
/// date from a table by a field's name, so it is kept as this instead.
#[derive(Clone, Serialize, Deserialize)]
enum CachedValue {
    String(String),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    /// As TOML writes it.
    Datetime(String),
    Array(Vec<CachedValue>),
    Table(Vec<(String, CachedValue)>),
}

impl From<&toml::Value> for CachedValue {
    fn from(value: &toml::Value) -> Self {
        match value {
            toml::Value::String(s) => Self::String(s.clone()),
            toml::Value::Integer(i) => Self::Integer(*i),
            toml::Value::Float(f) => Self::Float(*f),
            toml::Value::Boolean(b) => Self::Boolean(*b),
            toml::Value::Datetime(date) => Self::Datetime(date.to_string()),
            toml::Value::Array(array) => Self::Array(array.iter().map(Into::into).collect()),
            toml::Value::Table(table) => Self::Table(cached_table(table)),
        }
    }
}

/// The value `cached` was made from. Not a `TryFrom`: `toml::Value::try_from`
/// is toml's own function, which serializes its argument.
fn value_from_cached(cached: CachedValue) -> Result<toml::Value> {
    Ok(match cached {
        CachedValue::String(s) => toml::Value::String(s),
        CachedValue::Integer(i) => toml::Value::Integer(i),
        CachedValue::Float(f) => toml::Value::Float(f),
        CachedValue::Boolean(b) => toml::Value::Boolean(b),
        CachedValue::Datetime(date) => toml::Value::Datetime(date.parse()?),
        CachedValue::Array(array) => toml::Value::Array(
            array
                .into_iter()
                .map(value_from_cached)
                .collect::<Result<_>>()?,
        ),
        CachedValue::Table(table) => toml::Value::Table(table_from_cached(table)?),
    })
}

fn cached_table(table: &toml::Table) -> Vec<(String, CachedValue)> {
    table
        .iter()
        .map(|(key, value)| (key.clone(), value.into()))
        .collect()
}

fn table_from_cached(table: Vec<(String, CachedValue)>) -> Result<toml::Table> {
    table
        .into_iter()
        .map(|(key, value)| Ok((key, value_from_cached(value)?)))
        .collect()
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedTool {
    version: String,
    backend: Option<String>,
    specifiers: Vec<String>,
    options: Vec<(String, String)>,
    platforms: Vec<(String, CachedPlatform)>,
    provenance_repository: Option<String>,
    unsupported_platforms: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedPlatform {
    install: Option<String>,
    checksum: Option<String>,
    checksum_source: Option<ChecksumSource>,
    size: Option<u64>,
    url: Option<String>,
    url_api: Option<String>,
    conda_deps: Option<Vec<String>>,
    provenance: Option<CachedProvenance>,
    provenance_verified: Option<bool>,
    github_attestations: Option<GithubAttestationsStatus>,
    signer: Option<String>,
    attested_by: Option<String>,
    repository_id: Option<String>,
    repository_owner_id: Option<String>,
    additional_artifacts: Vec<CachedArtifact>,
    tree: Option<String>,
    tree_source: Option<ChecksumSource>,
    nix_record: Option<String>,
    nix_man: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedArtifact {
    checksum: Option<String>,
    checksum_source: Option<ChecksumSource>,
    size: Option<u64>,
    url: String,
    url_api: Option<String>,
    provenance: Option<CachedProvenance>,
    provenance_verified: Option<bool>,
}

#[derive(Clone, Serialize, Deserialize)]
enum CachedProvenance {
    Minisign,
    Cosign,
    Slsa(Option<String>),
    GithubAttestations,
}

impl CachedEntries {
    /// `graph_sources` is what [`LockfileEntries::parse`] returned with
    /// `entries`: the parsed TOML of each entry that holds a graph, in order.
    fn new(entries: &LockfileEntries, graph_sources: Vec<toml::Value>) -> Self {
        let LockfileEntries {
            empty,
            lockfile_version,
            tools,
            rest,
        } = entries;
        let mut graph_sources = graph_sources.into_iter();
        let tools = tools
            .iter()
            .map(|(short, versions)| {
                let versions = versions
                    .iter()
                    .map(|tool| match CachedTool::without_graph(tool) {
                        Some(tool) => CachedToolEntry::Typed(tool),
                        None => CachedToolEntry::Source(
                            (&graph_sources
                                .next()
                                .expect("an entry with a graph has its source"))
                                .into(),
                        ),
                    })
                    .collect();
                (short.clone(), versions)
            })
            .collect();
        Self {
            empty: *empty,
            lockfile_version: *lockfile_version,
            tools,
            rest: cached_table(rest),
        }
    }
}

impl TryFrom<CachedEntries> for LockfileEntries {
    type Error = Report;
    fn try_from(cached: CachedEntries) -> Result<Self> {
        let CachedEntries {
            empty,
            lockfile_version,
            tools,
            rest,
        } = cached;
        let tools = tools
            .into_iter()
            .map(|(short, versions)| {
                let versions = versions
                    .into_iter()
                    .map(|entry| match entry {
                        CachedToolEntry::Typed(tool) => Ok(tool.into()),
                        CachedToolEntry::Source(value) => {
                            LockfileTool::try_from(value_from_cached(value)?)
                        }
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok((short, versions))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            empty,
            lockfile_version,
            tools,
            rest: table_from_cached(rest)?,
        })
    }
}

impl CachedTool {
    /// `None` for an entry that holds a dependency graph.
    fn without_graph(tool: &LockfileTool) -> Option<Self> {
        let LockfileTool {
            version,
            backend,
            specifiers,
            options,
            platforms,
            aube: None,
            uv: None,
            provenance,
            unsupported_platforms,
        } = tool
        else {
            return None;
        };
        Some(Self {
            version: version.clone(),
            backend: backend.clone(),
            specifiers: specifiers.iter().cloned().collect(),
            options: options.clone().into_iter().collect(),
            platforms: platforms
                .iter()
                .map(|(platform, info)| (platform.clone(), info.into()))
                .collect(),
            provenance_repository: provenance.as_ref().map(|provenance| {
                let PackageProvenance { repository } = provenance;
                repository.clone()
            }),
            unsupported_platforms: unsupported_platforms.iter().cloned().collect(),
        })
    }
}

impl From<CachedTool> for LockfileTool {
    fn from(cached: CachedTool) -> Self {
        let CachedTool {
            version,
            backend,
            specifiers,
            options,
            platforms,
            provenance_repository,
            unsupported_platforms,
        } = cached;
        Self {
            version,
            backend,
            specifiers: specifiers.into_iter().collect(),
            options: options.into_iter().collect(),
            platforms: platforms
                .into_iter()
                .map(|(platform, info)| (platform, info.into()))
                .collect(),
            aube: None,
            uv: None,
            provenance: provenance_repository.map(|repository| PackageProvenance { repository }),
            unsupported_platforms: unsupported_platforms.into_iter().collect(),
        }
    }
}

impl From<&PlatformInfo> for CachedPlatform {
    fn from(info: &PlatformInfo) -> Self {
        let PlatformInfo {
            install,
            checksum,
            checksum_source,
            size,
            url,
            url_api,
            // Set by a plugin that resolves a URL, never by a lockfile.
            download_headers: _,
            download_url: _,
            download_url_api: _,
            locked_download: _,
            conda_deps,
            provenance,
            provenance_verified,
            github_attestations,
            signer,
            attested_by,
            repository_id,
            repository_owner_id,
            additional_artifacts,
            tree,
            tree_source,
            nix_record,
            nix_man,
        } = info;
        Self {
            install: install.clone(),
            checksum: checksum.clone(),
            checksum_source: *checksum_source,
            size: *size,
            url: url.clone(),
            url_api: url_api.clone(),
            conda_deps: conda_deps.clone(),
            provenance: provenance.as_ref().map(Into::into),
            provenance_verified: *provenance_verified,
            github_attestations: *github_attestations,
            signer: signer.clone(),
            attested_by: attested_by.clone(),
            repository_id: repository_id.clone(),
            repository_owner_id: repository_owner_id.clone(),
            additional_artifacts: additional_artifacts.iter().map(Into::into).collect(),
            tree: tree.clone(),
            tree_source: *tree_source,
            nix_record: nix_record.clone(),
            nix_man: nix_man.clone(),
        }
    }
}

impl From<CachedPlatform> for PlatformInfo {
    fn from(cached: CachedPlatform) -> Self {
        let CachedPlatform {
            install,
            checksum,
            checksum_source,
            size,
            url,
            url_api,
            conda_deps,
            provenance,
            provenance_verified,
            github_attestations,
            signer,
            attested_by,
            repository_id,
            repository_owner_id,
            additional_artifacts,
            tree,
            tree_source,
            nix_record,
            nix_man,
        } = cached;
        Self {
            install,
            checksum,
            checksum_source,
            size,
            url,
            url_api,
            download_headers: None,
            download_url: None,
            download_url_api: None,
            locked_download: None,
            conda_deps,
            provenance: provenance.map(Into::into),
            provenance_verified,
            github_attestations,
            signer,
            attested_by,
            repository_id,
            repository_owner_id,
            additional_artifacts: additional_artifacts.into_iter().map(Into::into).collect(),
            tree,
            tree_source,
            nix_record,
            nix_man,
        }
    }
}

impl From<&ArtifactInfo> for CachedArtifact {
    fn from(artifact: &ArtifactInfo) -> Self {
        let ArtifactInfo {
            checksum,
            checksum_source,
            size,
            url,
            url_api,
            download_headers: _,
            download_url: _,
            download_url_api: _,
            locked_download: _,
            provenance,
            provenance_verified,
        } = artifact;
        Self {
            checksum: checksum.clone(),
            checksum_source: *checksum_source,
            size: *size,
            url: url.clone(),
            url_api: url_api.clone(),
            provenance: provenance.as_ref().map(Into::into),
            provenance_verified: *provenance_verified,
        }
    }
}

impl From<CachedArtifact> for ArtifactInfo {
    fn from(cached: CachedArtifact) -> Self {
        let CachedArtifact {
            checksum,
            checksum_source,
            size,
            url,
            url_api,
            provenance,
            provenance_verified,
        } = cached;
        Self {
            checksum,
            checksum_source,
            size,
            url,
            url_api,
            download_headers: None,
            download_url: None,
            download_url_api: None,
            locked_download: None,
            provenance: provenance.map(Into::into),
            provenance_verified,
        }
    }
}

impl From<&ProvenanceType> for CachedProvenance {
    fn from(provenance: &ProvenanceType) -> Self {
        match provenance {
            ProvenanceType::Minisign => Self::Minisign,
            ProvenanceType::Cosign => Self::Cosign,
            ProvenanceType::Slsa { url } => Self::Slsa(url.clone()),
            ProvenanceType::GithubAttestations => Self::GithubAttestations,
        }
    }
}

impl From<CachedProvenance> for ProvenanceType {
    fn from(cached: CachedProvenance) -> Self {
        match cached {
            CachedProvenance::Minisign => Self::Minisign,
            CachedProvenance::Cosign => Self::Cosign,
            CachedProvenance::Slsa(url) => Self::Slsa { url },
            CachedProvenance::GithubAttestations => Self::GithubAttestations,
        }
    }
}

/// [`Lockfile::read`], parsing a file again only once it has changed. A
/// symlinked lockfile is always read, since its target can change without the
/// link's stamp changing.
fn read_parsed_lockfile(path: &Path) -> Result<Arc<Lockfile>> {
    read_parsed_lockfile_in(&PARSED_LOCKFILE_CACHE, path, |path| Lockfile::read(path))
}

/// Parsed lockfiles by path, with a count of the times the cache was cleared.
/// A file is parsed outside the lock, so a parse that a clear overtook must not
/// store its result: the file may have changed after it was read.
#[derive(Default)]
struct ParsedLockfiles {
    clears: u64,
    files: HashMap<PathBuf, (FileStamp, Arc<Lockfile>)>,
}

impl ParsedLockfiles {
    fn clear(&mut self) {
        self.clears += 1;
        self.files.clear();
    }
}

fn read_parsed_lockfile_in(
    cache: &Mutex<ParsedLockfiles>,
    path: &Path,
    parse: impl FnOnce(&Path) -> Result<Lockfile>,
) -> Result<Arc<Lockfile>> {
    // `symlink_metadata` follows a link to a share in the folders above.
    if skip_config_on_share(path) {
        return Ok(Default::default());
    }
    let (clears, cached) = {
        let cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        (cache.clears, cache.files.get(path).cloned())
    };
    // Asked first, as a folder on the way can be a link to a network share. `parse` asks again.
    let stamp = (!skip_config_on_share(path))
        .then(|| fs::symlink_metadata(path).ok())
        .flatten()
        .filter(|meta| meta.is_file())
        .map(|meta| (meta.modified().ok(), meta.len()));
    let Some(stamp) = stamp else {
        return parse(path).map(Arc::new);
    };
    if let Some((_, lockfile)) = cached.filter(|(cached, _)| *cached == stamp) {
        return Ok(lockfile);
    }
    let lockfile = Arc::new(parse(path)?);
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    if cache.clears == clears {
        cache
            .files
            .insert(path.to_path_buf(), (stamp, Arc::clone(&lockfile)));
    }
    Ok(lockfile)
}

pub const CURRENT_LOCKFILE_VERSION: u32 = 5;
const FORGE_IDS_LOCKFILE_VERSION: u32 = 3;
const PACKAGE_PROVENANCE_LOCKFILE_VERSION: u32 = 4;
const PACKAGE_PINS_LOCKFILE_VERSION: u32 = 5;
/// A lockfile that records declared skills is written as this revision, so that
/// an older mise, which would drop them when it rewrites the file, refuses it
/// instead. It is not a newer format: in memory such a lockfile is
/// [`CURRENT_LOCKFILE_VERSION`], just like one with native packages.
const SKILLS_LOCKFILE_VERSION: u32 = 6;
/// Like skills, native packages need a revision older writers refuse to rewrite.
const NATIVE_PACKAGES_LOCKFILE_VERSION: u32 = 7;
/// And so do locked `[bootstrap.plugins]`.
const BOOTSTRAP_PLUGINS_LOCKFILE_VERSION: u32 = 8;
// Keep the dates format bumps entered mise here. An older format gets a
// warning six calendar months after the first newer format was introduced.
const LOCKFILE_VERSION_DATES: &[(u32, jiff::civil::Date)] = &[
    (1, jiff::civil::date(2026, 8, 23)),
    (2, jiff::civil::date(2026, 9, 13)),
    (3, jiff::civil::date(2026, 9, 27)),
    (4, jiff::civil::date(2026, 11, 3)),
    (5, jiff::civil::date(2026, 11, 28)),
];

/// Whether `version` is outdated today, in local time. `utc_today` is the
/// date in UTC, which costs nothing to get; `local_today` builds jiff's
/// time-zone database, which costs more than every other lockfile lookup of a
/// command. No time zone is a day from UTC, so the local date is only asked
/// for when the day before and the day after `utc_today` disagree.
fn outdated_lockfile_version_today(
    version: u32,
    utc_today: jiff::civil::Date,
    local_today: impl FnOnce() -> jiff::civil::Date,
) -> bool {
    match (utc_today.yesterday(), utc_today.tomorrow()) {
        (Ok(earliest), Ok(latest))
            if outdated_lockfile_version(version, earliest)
                == outdated_lockfile_version(version, latest) =>
        {
            outdated_lockfile_version(version, latest)
        }
        _ => outdated_lockfile_version(version, local_today()),
    }
}

fn outdated_lockfile_version(version: u32, today: jiff::civil::Date) -> bool {
    LOCKFILE_VERSION_DATES
        .iter()
        .any(|&(bumped_version, date)| {
            bumped_version > version
                && date
                    .checked_add(jiff::Span::new().months(6))
                    .is_ok_and(|deadline| today > deadline)
        })
}

/// Warn about active lockfiles whose format has been superseded for six months.
pub fn warn_outdated_lockfiles(config: &Config) {
    if !Settings::get().lockfile_enabled() {
        return;
    }
    let discovery = config.lockfile_discovery(|| derive_lockfile_discovery(config));
    if discovery
        .outdated_warning_checked
        .swap(true, Ordering::Relaxed)
    {
        return;
    }
    let monorepo_root = config.monorepo_lockfile_root();
    let mut targets = HashMap::new();
    let mut roots = HashSet::new();
    for (path, cf) in &config.config_files {
        if !cf.source().is_mise_toml() {
            continue;
        }
        let (target, _) = lockfile_path_for_config(path, monorepo_root.as_deref());
        let global = crate::config::is_global_config(path);
        if let Some(root) = target.parent() {
            roots.insert((root.to_path_buf(), global));
        }
        targets.insert(target, global);
    }
    let mut seen = HashSet::new();
    for (root, global) in roots {
        for candidate in active_lockfile_paths_in_dir(&root) {
            if !seen.insert(candidate.clone()) || !lockfile_exists(&candidate) {
                continue;
            }
            let remedy = match (targets.get(&candidate), global) {
                (Some(&true), _) => "run `mise lock --global --upgrade`",
                (Some(&false), _) => "run `mise lock --upgrade` from its config directory",
                (None, true) => {
                    "add a matching config and run `mise lock --global --upgrade`, or remove the lockfile if no longer needed"
                }
                (None, false) => {
                    "add a matching config and run `mise lock --upgrade`, or remove the lockfile if no longer needed"
                }
            };
            warn_outdated_lockfile(&candidate, remedy);
        }
    }
    for candidate in &discovery.legacy_lockfiles {
        if !seen.insert(candidate.clone()) || !lockfile_exists(candidate) {
            continue;
        }
        warn_outdated_lockfile(candidate, "run `mise lock --upgrade` at the monorepo root");
    }
}

/// `mise lock` already reports old formats and can upgrade them in this run.
pub fn suppress_outdated_lockfile_warning(config: &Config) {
    let discovery = config.lockfile_discovery(|| derive_lockfile_discovery(config));
    discovery
        .outdated_warning_suppressed
        .store(true, Ordering::Relaxed);
    discovery
        .outdated_warning_checked
        .store(true, Ordering::Relaxed);
}

fn warn_outdated_lockfile(path: &Path, remedy: &str) {
    if let Ok(version) = lockfile_version_at(path)
        // A current-format lockfile can never be outdated, so don't read the
        // clock for it.
        && LOCKFILE_VERSION_DATES
            .iter()
            .any(|&(bumped_version, _)| bumped_version > version)
        && outdated_lockfile_version_today(
            version,
            jiff::Timestamp::now()
                .to_zoned_datetime(jiff::tz::TimeZone::UTC)
                .date(),
            || jiff::ZonedDateTime::now().date(),
        )
    {
        warn_once!(
            "{} uses old lockfile format version {version}; {remedy}",
            display_path(path)
        );
    }
}

/// The format version of the lockfile at `path`, as [`Lockfile::read`] reads
/// it, without parsing its tools. TOML puts top-level keys before the first
/// table header, so the text before that header is parsed alone. When it does
/// not parse on its own (the cut fell inside a multi-line value) or does not
/// set the version, the whole lockfile is read instead.
fn lockfile_version_at(path: &Path) -> Result<u32> {
    // `Lockfile::read` decides what a path that is not a file holds.
    if path.is_file() {
        let content = file::read_config_to_string(path)?;
        let mut header = content.len();
        let mut offset = 0;
        for line in content.split_inclusive('\n') {
            if line.trim_start().starts_with('[') {
                header = offset;
                break;
            }
            offset += line.len();
        }
        if let Ok(mut table) = toml::from_str::<toml::Table>(&content[..header])
            && let Some(version) = table.remove("lockfile_version")
        {
            return Ok(version.try_into()?);
        }
    }
    Ok(Lockfile::read(path)?.lockfile_version())
}

pub(crate) fn active_lockfile_paths_in_dir(root: &Path) -> Vec<PathBuf> {
    lockfile_paths_in_dir_for(root, &env::MISE_ENV, &env::AUTO_ENV_NAMES)
}

/// Whether there is a lockfile at `path`. In safe mode one that leads to a network share does
/// not count, and is not looked at.
pub fn lockfile_exists(path: &Path) -> bool {
    !skip_config_on_share(path) && path.exists()
}

/// Fails when safe mode keeps mise from looking at the lockfile at `path` because it leads to a
/// network share. Writing it would follow the link.
fn ensure_off_network_share(path: &Path) -> Result<()> {
    if skip_config_on_share(path) {
        bail!(
            "refusing to write lockfile {}: it leads to a network share and safe mode (MISE_SAFE=1) is on",
            display_path_escaped(path)
        );
    }
    Ok(())
}

/// [`active_lockfile_paths_in_dir`] with `environments` as the selected ones and `auto` as
/// the platform ones.
fn lockfile_paths_in_dir_for(
    root: &Path,
    environments: &[String],
    auto: &[String],
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for env_name in environments.iter().chain(auto.iter().rev()) {
        paths.push(root.join(format!("mise.{env_name}.local.lock")));
    }
    paths.push(root.join("mise.local.lock"));
    for env_name in environments.iter().chain(auto.iter().rev()) {
        paths.push(root.join(format!("mise.{env_name}.lock")));
    }
    paths.push(root.join("mise.lock"));
    paths
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AubeLock {
    pub graph: toml::Table,
    #[serde(skip)]
    pub graph_text: String,
    #[serde(skip)]
    pub project: Option<String>,
}

impl PartialEq for AubeLock {
    fn eq(&self, other: &Self) -> bool {
        self.graph == other.graph
    }
}
impl Eq for AubeLock {}

impl AubeLock {
    pub(crate) fn from_yaml(contents: &str) -> Result<Self> {
        let value: yaml::Value = yaml::from_str(contents)?;
        let toml::Value::Table(graph) = yaml_to_toml(value)? else {
            bail!("aube lockfile must contain a mapping");
        };
        Ok(Self {
            graph,
            graph_text: contents.to_owned(),
            project: None,
        })
    }

    /// The sidecar text as it was read, which its digest in `mise.lock`
    /// covers. Never hand this to aube: see [`Self::to_install_yaml`].
    pub(crate) fn to_yaml(&self) -> Result<String> {
        if !self.graph_text.is_empty() {
            return Ok(self.graph_text.clone());
        }
        self.to_install_yaml()
    }

    /// The graph for aube to install: `graph` serialized again, never
    /// `graph_text`. Every check on a graph reads `graph`, mise's own parse
    /// of the text, while aube parses YAML by other rules (U+0085, U+2028 and
    /// U+2029 end a line, and so a comment, in its YAML 1.1 parser; its fast
    /// path splits lines on `\n` alone), so the original text can be a
    /// different graph to aube. The serializer escapes those characters in
    /// strings, so aube reads back the graph that was checked.
    pub(crate) fn to_install_yaml(&self) -> Result<String> {
        let value = toml_to_yaml(toml::Value::Table(self.graph.clone()));
        Ok(yaml::to_string(&value)?)
    }

    pub(crate) fn legacy_identity(&self) -> Result<String> {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hash_canonical_toml(&mut hasher, &toml::Value::Table(self.graph.clone()));
        Ok(hex::encode(hasher.finalize()))
    }
}

/// Lossless native uv lock plus the synthetic project used to resolve it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UvLock {
    pub project: toml::Table,
    pub graph: toml::Table,
    #[serde(skip)]
    pub graph_text: String,
}
impl PartialEq for UvLock {
    fn eq(&self, other: &Self) -> bool {
        self.project == other.project && self.graph == other.graph
    }
}
impl Eq for UvLock {}

fn hash_canonical_toml(hasher: &mut impl sha2::Digest, value: &toml::Value) {
    fn bytes(hasher: &mut impl sha2::Digest, tag: u8, value: &[u8]) {
        hasher.update([tag]);
        hasher.update((value.len() as u64).to_be_bytes());
        hasher.update(value);
    }

    match value {
        toml::Value::String(value) => bytes(hasher, b's', value.as_bytes()),
        toml::Value::Integer(value) => bytes(hasher, b'i', &value.to_be_bytes()),
        toml::Value::Float(value) => bytes(hasher, b'f', &value.to_bits().to_be_bytes()),
        toml::Value::Boolean(value) => bytes(hasher, b'b', &[*value as u8]),
        toml::Value::Datetime(value) => bytes(hasher, b'd', value.to_string().as_bytes()),
        toml::Value::Array(values) => {
            hasher.update(b"a");
            hasher.update((values.len() as u64).to_be_bytes());
            for value in values {
                hash_canonical_toml(hasher, value);
            }
        }
        toml::Value::Table(values) => {
            hasher.update(b"t");
            hasher.update((values.len() as u64).to_be_bytes());
            for key in values.keys().sorted() {
                bytes(hasher, b'k', key.as_bytes());
                hash_canonical_toml(hasher, &values[key]);
            }
        }
    }
}

fn yaml_to_toml(value: yaml::Value) -> Result<toml::Value> {
    use yaml::Value;
    Ok(match value {
        Value::Bool(value) => toml::Value::Boolean(value),
        Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                toml::Value::Integer(value)
            } else {
                let value = value.as_f64();
                if !value.is_finite() {
                    bail!("non-finite numbers cannot be represented in mise.lock")
                }
                toml::Value::Float(value)
            }
        }
        Value::String(value) => toml::Value::String(value),
        Value::Sequence(values) => toml::Value::Array(
            values
                .into_iter()
                .map(yaml_to_toml)
                .collect::<Result<_>>()?,
        ),
        Value::Mapping(values) => {
            let mut table = toml::Table::new();
            for (key, value) in values {
                let Value::String(key) = key else {
                    bail!("aube lockfile mapping keys must be strings")
                };
                table.insert(key, yaml_to_toml(value)?);
            }
            toml::Value::Table(table)
        }
        Value::Null => bail!("null values cannot be represented in mise.lock"),
    })
}

fn toml_to_yaml(value: toml::Value) -> yaml::Value {
    use yaml::{Mapping, Number, Value};
    match value {
        toml::Value::String(value) => Value::String(value),
        toml::Value::Integer(value) => Value::Number(Number::from(value)),
        toml::Value::Float(value) => Value::Number(Number::from(value)),
        toml::Value::Boolean(value) => Value::Bool(value),
        toml::Value::Datetime(value) => Value::String(value.to_string()),
        toml::Value::Array(values) => {
            Value::Sequence(values.into_iter().map(toml_to_yaml).collect())
        }
        toml::Value::Table(values) => {
            let mut mapping = Mapping::new();
            for (key, value) in values {
                mapping.insert(Value::String(key), toml_to_yaml(value));
            }
            Value::Mapping(mapping)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lockfile {
    #[serde(skip)]
    lockfile_version: u32,
    #[serde(skip)]
    generated_header_url: Option<String>,
    #[serde(skip)]
    tools: BTreeMap<String, Vec<LockfileTool>>,
    /// Shared conda packages: platform -> basename -> CondaPackageInfo
    /// Basename includes version+build (e.g., "ncurses-6.4-h7ea286d_0")
    #[serde(skip)]
    conda_packages: BTreeMap<String, BTreeMap<String, CondaPackageInfo>>,
    /// The repository each npm package, by its backend, stays pinned to after
    /// pruning removed every entry that named it: a version locked again at a
    /// release from before the package published provenance keeps no pin of
    /// its own, and the next upgrade is still checked against this one. No
    /// request resolves to it. See [`record_dropped_package_pins`].
    #[serde(skip)]
    package_pins: BTreeMap<String, PackageProvenance>,
    /// The repositories an npm package's entries pinned it to when they
    /// disagreed and `mise lock` replaced them, by backend. A version with no
    /// entry of its own has no repository to be checked against while this
    /// is recorded, so installing it is refused, as the entries refused it.
    /// No request resolves to it. See [`Lockfile::package_entries`].
    #[serde(skip)]
    package_pin_conflicts: BTreeMap<String, BTreeSet<String>>,
    /// Revision of the source lockfile for each entry in a merged lookup.
    #[serde(skip)]
    entry_lockfile_versions: BTreeMap<LockfileEntryKey, u32>,
    /// Tool stubs whose entries this lockfile holds, relative to its directory.
    /// A stub finds its lockfile by walking up from where it lives; this list
    /// is the reverse link that lets `mise lock` keep those entries current.
    #[serde(skip)]
    tool_stubs: BTreeSet<String>,
    /// What each skill `[skills]` declares is locked to, by name.
    #[serde(skip)]
    skills: skills::LockedSkills,
    /// What each `[bootstrap.plugins]` tag pin is locked to, by name.
    #[serde(skip)]
    bootstrap_plugins: bootstrap_plugins::LockedPlugins,
    /// Native dependency groups by platform and project or task scope.
    #[serde(skip)]
    native_packages: crate::packages::NativeLocks,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockfileTool {
    pub version: String,
    pub backend: Option<String>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty", default)]
    pub specifiers: BTreeSet<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub options: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub platforms: BTreeMap<String, PlatformInfo>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub aube: Option<GraphRef<AubeLock>>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub uv: Option<GraphRef<UvLock>>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub provenance: Option<PackageProvenance>,
    /// Platforms `mise lock` tried and the backend has no build of this
    /// version for. Recording them lets `mise lock --check` tell such a
    /// platform from an entry that went missing. A platform is never both
    /// listed here and in `platforms`.
    #[serde(skip_serializing_if = "BTreeSet::is_empty", default)]
    pub unsupported_platforms: BTreeSet<String>,
}

/// The source repository an `npm:` tool's package was built from, as the
/// Sigstore provenance npm published for it showed when it was installed with
/// `npm.provenance` on. A later install must show the same repository, so a
/// release published from somewhere else is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageProvenance {
    /// The repository qualified by its forge: `github.com/owner/repo` or
    /// `gitlab.com/group/project`. The forge fixes the OIDC issuer.
    pub repository: String,
}

/// A native dependency sidecar directory a lockfile entry refers to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarRef {
    pub short: String,
    pub version: String,
    /// The native graph kind: `aube` or `uv`.
    pub graph: &'static str,
    /// The names of the files the directory holds.
    pub files: &'static [&'static str],
    /// Absolute directory, beside the lockfile's symlink target.
    pub dir: PathBuf,
    pub digest: String,
    /// Whether the directory holds the native lockfile the digest covers.
    pub exists: bool,
}

impl Lockfile {
    /// The directories the entries' dependency graphs are recorded in,
    /// including those of graphs resolved again in place of a recorded one.
    fn sidecar_dirs(&self) -> impl Iterator<Item = &Path> {
        self.tools.values().flatten().flat_map(|entry| {
            let uv = entry.uv.as_ref().and_then(|graph| graph.dir());
            let aube = entry.aube.as_ref().and_then(|graph| graph.dir());
            uv.into_iter().chain(aube)
        })
    }

    /// Sidecar directories the entries reference, in lockfile order. Legacy
    /// inline graphs have no directory yet and are not listed.
    pub fn sidecar_refs(&self) -> Vec<SidecarRef> {
        fn reference<T: NativeGraph>(
            short: &str,
            entry: &LockfileTool,
            kind: &'static str,
            graph: &GraphRef<T>,
        ) -> Option<SidecarRef> {
            let dir = graph.dir()?;
            Some(SidecarRef {
                short: short.to_string(),
                version: entry.version.clone(),
                graph: kind,
                files: T::SIDECAR_FILES,
                dir: dir.to_path_buf(),
                digest: graph.identity(),
                exists: {
                    let file = dir.join(T::GRAPH_FILE);
                    !graph.skip_on_share(&file) && file.is_file()
                },
            })
        }
        self.tools
            .iter()
            .flat_map(|(short, entries)| entries.iter().map(move |entry| (short, entry)))
            .flat_map(|(short, entry)| {
                let aube = entry
                    .aube
                    .as_ref()
                    .and_then(|graph| reference(short, entry, "aube", graph));
                let uv = entry
                    .uv
                    .as_ref()
                    .and_then(|graph| reference(short, entry, "uv", graph));
                aube.into_iter().chain(uv)
            })
            .collect()
    }
}

/// Where mise keeps the sidecars of the lockfile at `target`, which is not
/// followed if it is a symlink: the directory its entries record, or
/// [`sidecar_root`] for a lockfile that records none.
pub fn recorded_sidecar_dir(target: &Path) -> PathBuf {
    match Lockfile::read(target) {
        Ok(lockfile) => graph::recorded_sidecar_root(target, lockfile.sidecar_dirs()),
        Err(_) => sidecar_root(target),
    }
}

/// The directory holding the graphs of the lockfile at `source`, which a
/// monorepo migration empties once they are merged into the root lockfile, or
/// `None` when they are in a directory another lockfile uses by default.
fn migrated_sidecar_dir(source: &Path) -> Option<PathBuf> {
    match Lockfile::read(source) {
        Ok(lockfile) => graph::owned_sidecar_root(source, lockfile.sidecar_dirs()),
        Err(_) => Some(sidecar_root(source)),
    }
}

/// Where mise keeps the sidecars of a lockfile. A symlinked lockfile keeps
/// them beside its target, as [`Lockfile::read`] does.
pub fn sidecar_dir_for(lockfile: &Path) -> Result<PathBuf> {
    Ok(sidecar_dir_and_link(lockfile)?.0)
}

/// [`sidecar_dir_for`], or `None` when the directory is reached through a
/// symlink below the lockfile's directory. mise neither reads nor writes
/// graphs through such a link, so nothing there belongs to the lockfile.
pub fn contained_sidecar_dir_for(lockfile: &Path) -> Result<Option<PathBuf>> {
    let (root, linked) = sidecar_dir_and_link(lockfile)?;
    Ok((!linked).then_some(root))
}

fn sidecar_dir_and_link(lockfile: &Path) -> Result<(PathBuf, bool)> {
    let target = if lockfile.is_symlink() {
        fs::canonicalize(lockfile)?
    } else {
        lockfile.to_path_buf()
    };
    let root = recorded_sidecar_dir(&target);
    let linked = symlink_below(target.parent().unwrap_or(Path::new(".")), &root).is_some();
    let root = if root.is_absolute() {
        root
    } else {
        env::current_dir()?.join(root)
    };
    Ok((root, linked))
}

impl Default for Lockfile {
    fn default() -> Self {
        Self {
            lockfile_version: CURRENT_LOCKFILE_VERSION,
            generated_header_url: None,
            tools: BTreeMap::new(),
            conda_packages: BTreeMap::new(),
            package_pins: BTreeMap::new(),
            package_pin_conflicts: BTreeMap::new(),
            entry_lockfile_versions: BTreeMap::new(),
            tool_stubs: BTreeSet::new(),
            skills: BTreeMap::new(),
            bootstrap_plugins: BTreeMap::new(),
            native_packages: BTreeMap::new(),
        }
    }
}

type LockfileToolKey = (String, BTreeMap<String, String>);
type LockfileEntryKey = (String, String, Option<String>, BTreeMap<String, String>);
type MergeToolEntriesResult = (Vec<LockfileTool>, HashSet<LockfileToolKey>);

/// Type of detected or verified provenance, ordered by priority (lowest to highest).
/// The ordering is significant: during verification, higher-priority mechanisms
/// are tried first. Lockfile artifact entries separately record whether the
/// provenance was verified or only detected.
/// SLSA carries an optional URL for the provenance file (.intoto.jsonl).
///
/// If adding or reordering verified attestation variants, also update
/// `VerifiedAttestation` in `crates/vfox/src/hooks/pre_install.rs`.
#[derive(Debug, Clone, strum::Display, strum::EnumIs)]
#[strum(serialize_all = "kebab-case")]
pub enum ProvenanceType {
    Minisign,
    Cosign,
    #[strum(serialize = "slsa")]
    Slsa {
        url: Option<String>,
    },
    GithubAttestations,
}

impl std::str::FromStr for ProvenanceType {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "minisign" => Ok(Self::Minisign),
            "cosign" => Ok(Self::Cosign),
            "slsa" => Ok(Self::Slsa { url: None }),
            "github-attestations" => Ok(Self::GithubAttestations),
            other => Err(format!("unknown provenance type: {other}")),
        }
    }
}

/// PartialEq, Eq, Hash, and Ord all compare by ordinal (variant priority) only.
/// `Slsa { url: None } == Slsa { url: Some("x") }` — this is intentional so that
/// variant priority determines equality and ordering, not inner data.
/// Do NOT use `ProvenanceType` as a `BTreeMap`/`HashSet` key for this reason.
/// Use `merge()` instead of `max()` when both values may carry data to preserve.
impl PartialEq for ProvenanceType {
    fn eq(&self, other: &Self) -> bool {
        self.ordinal() == other.ordinal()
    }
}

impl Eq for ProvenanceType {}

impl std::hash::Hash for ProvenanceType {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.ordinal().hash(state);
    }
}

impl ProvenanceType {
    /// Discriminant for ordering (lowest = lowest priority)
    fn ordinal(&self) -> u8 {
        match self {
            Self::Minisign => 1,
            Self::Cosign => 2,
            Self::Slsa { .. } => 3,
            Self::GithubAttestations => 4,
        }
    }

    /// Merge two provenance values, keeping the higher-priority variant.
    /// When both are `Slsa`, preserves the URL from whichever has one.
    fn merge(self, other: Self) -> Self {
        match (&self, &other) {
            (Self::Slsa { url: a }, Self::Slsa { url: b }) => Self::Slsa {
                url: a.clone().or_else(|| b.clone()),
            },
            _ => std::cmp::max(self, other),
        }
    }
}

impl PartialOrd for ProvenanceType {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ProvenanceType {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.ordinal().cmp(&other.ordinal())
    }
}

impl serde::Serialize for ProvenanceType {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Slsa { url: Some(u) } => {
                // Serialize as { slsa = { url = "..." } } only when URL is present
                use serde::ser::SerializeMap;
                let mut slsa_map = std::collections::BTreeMap::new();
                slsa_map.insert("url", u.as_str());
                let mut outer = serializer.serialize_map(Some(1))?;
                outer.serialize_entry("slsa", &slsa_map)?;
                outer.end()
            }
            // Slsa without URL serializes as plain string, like other variants
            _ => serializer.serialize_str(&self.to_string()),
        }
    }
}

impl<'de> serde::Deserialize<'de> for ProvenanceType {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        use serde::de;

        struct ProvenanceVisitor;
        impl<'de> de::Visitor<'de> for ProvenanceVisitor {
            type Value = ProvenanceType;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                write!(f, "a provenance string or table")
            }
            fn visit_str<E: de::Error>(self, s: &str) -> std::result::Result<Self::Value, E> {
                s.parse().map_err(de::Error::custom)
            }
            fn visit_map<A: de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let key: String = map
                    .next_key()?
                    .ok_or_else(|| de::Error::custom("empty provenance table"))?;
                let result = match key.as_str() {
                    "slsa" => {
                        #[derive(serde::Deserialize)]
                        struct SlsaInner {
                            url: Option<String>,
                        }
                        let inner: SlsaInner = map.next_value()?;
                        Ok(ProvenanceType::Slsa { url: inner.url })
                    }
                    other => Err(de::Error::custom(format!(
                        "unknown provenance table key: {other}"
                    ))),
                }?;
                // Drain any remaining entries to satisfy strict deserializers
                while map.next_entry::<String, de::IgnoredAny>()?.is_some() {}
                Ok(result)
            }
        }
        deserializer.deserialize_any(ProvenanceVisitor)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, strum::Display)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum GithubAttestationsStatus {
    Unavailable,
}

/// Where a lockfile checksum came from, when not from the artifact itself.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, strum::Display)]
pub enum ChecksumSource {
    /// The release metadata mise-versions served to `mise lock`, which records
    /// it without downloading. It is compared with the file after a real
    /// download, and never used to reuse a kept download: that would let
    /// mise-versions choose which kept file is installed.
    #[serde(rename = "mise-versions")]
    #[strum(serialize = "mise-versions")]
    VersionsHost,
}

/// When two entries being merged hold the same checksum, its source in the
/// result: unmarked if either copy is, since one of them was confirmed by a
/// download. `None` when the checksums differ, so the caller keeps the source
/// of whichever checksum it chose.
fn same_checksum_source(
    a: &Option<String>,
    a_source: Option<ChecksumSource>,
    b: &Option<String>,
    b_source: Option<ChecksumSource>,
) -> Option<Option<ChecksumSource>> {
    (a.is_some() && a == b).then(|| a_source.and(b_source))
}

/// True when both checksums use the same algorithm and name different bytes.
/// Provenance vouches for the bytes a checksum names, not for the URL they were
/// fetched from, so it must not carry over across such a change. Digests of
/// different algorithms (blake3 from an install, sha256 from a release API)
/// cannot be compared and are not treated as a change.
fn checksum_changed(old: Option<&str>, new: Option<&str>) -> bool {
    match (
        old.and_then(|c| c.split_once(':')),
        new.and_then(|c| c.split_once(':')),
    ) {
        (Some((old_algo, old_hash)), Some((new_algo, new_hash))) => {
            old_algo.eq_ignore_ascii_case(new_algo) && !old_hash.eq_ignore_ascii_case(new_hash)
        }
        _ => false,
    }
}

/// `platform_info`, a record resolved again, merged with `existing`, the one
/// the lockfile has: new values are preferred where present. When the URL
/// changes, the existing checksum, size and API URL are dropped: those fields
/// describe a specific artifact and are stale once the URL points elsewhere.
fn merge_platform_info(existing: &PlatformInfo, platform_info: PlatformInfo) -> PlatformInfo {
    let url_changed = platform_info.replaces_url(existing);
    let install_changed =
        platform_info.install.is_some() && platform_info.install != existing.install;
    let source_to_url = platform_info.url.is_some()
        && platform_info.install.is_none()
        && existing.install.as_deref() == Some("source");
    let preserve_artifact_fields = !url_changed && !install_changed && !source_to_url;
    // Provenance vouches for the bytes the checksum names, not for the
    // URL: other bytes under the same URL do not inherit it.
    let same_bytes = !checksum_changed(
        existing.checksum.as_deref(),
        platform_info.checksum.as_deref(),
    );
    // The tree digest is of what these exact artifacts unpack to, so it stays
    // only while none of them changed.
    let keeps_tree = preserve_artifact_fields
        && same_bytes
        && !additional_artifacts_changed(
            &existing.additional_artifacts,
            &platform_info.additional_artifacts,
        );
    let (tree, tree_source) = merge_tree(
        (platform_info.tree.as_deref(), platform_info.tree_source),
        keeps_tree.then_some((existing.tree.as_deref(), existing.tree_source)),
    );
    let (provenance, provenance_verified) = if preserve_artifact_fields && same_bytes {
        merge_provenance_state(
            platform_info.provenance.clone(),
            platform_info.provenance_verified,
            existing.provenance.clone(),
            existing.provenance_verified,
        )
    } else {
        (
            platform_info.provenance.clone(),
            platform_info.provenance_verified,
        )
    };
    PlatformInfo {
        download_headers: None,
        download_url: None,
        download_url_api: None,
        locked_download: None,
        install: platform_info.install.or_else(|| {
            if platform_info.url.is_some() {
                None
            } else {
                existing.install.clone()
            }
        }),
        // The source follows whichever checksum is kept, and a
        // checksum both sides hold stays unmarked if either is.
        checksum_source: if platform_info.checksum.is_some() {
            same_checksum_source(
                &platform_info.checksum,
                platform_info.checksum_source,
                &existing.checksum,
                existing.checksum_source,
            )
            .filter(|_| preserve_artifact_fields)
            .unwrap_or(platform_info.checksum_source)
        } else if preserve_artifact_fields {
            existing.checksum_source
        } else {
            None
        },
        checksum: platform_info.checksum.or_else(|| {
            if preserve_artifact_fields {
                existing.checksum.clone()
            } else {
                None
            }
        }),
        size: platform_info.size.or(if preserve_artifact_fields {
            existing.size
        } else {
            None
        }),
        url: platform_info.url.or_else(|| {
            if preserve_artifact_fields {
                existing.url.clone()
            } else {
                None
            }
        }),
        url_api: platform_info.url_api.or_else(|| {
            if preserve_artifact_fields {
                existing.url_api.clone()
            } else {
                None
            }
        }),
        // For dependency lists, always use the new value - None means "no dependencies"
        // rather than "not computed", so we shouldn't preserve stale deps
        conda_deps: platform_info.conda_deps,
        provenance,
        provenance_verified,
        github_attestations: None,
        attested_by: if platform_info.signer.is_some() {
            platform_info.attested_by
        } else {
            existing.attested_by.clone()
        },
        repository_id: if platform_info.signer.is_some() {
            platform_info.repository_id
        } else {
            existing.repository_id.clone()
        },
        repository_owner_id: if platform_info.signer.is_some() {
            platform_info.repository_owner_id
        } else {
            existing.repository_owner_id.clone()
        },
        signer: platform_info.signer.or_else(|| existing.signer.clone()),
        additional_artifacts: if preserve_artifact_fields {
            merge_additional_artifacts(
                &platform_info.additional_artifacts,
                &existing.additional_artifacts,
            )
        } else {
            platform_info.additional_artifacts
        },
        tree,
        tree_source,
        nix_man: match &platform_info.nix_record {
            Some(_) => platform_info.nix_man,
            None => (preserve_artifact_fields && same_bytes)
                .then(|| existing.nix_man.clone())
                .flatten(),
        },
        nix_record: platform_info.nix_record.or_else(|| {
            (preserve_artifact_fields && same_bytes)
                .then(|| existing.nix_record.clone())
                .flatten()
        }),
    }
}

/// `existing`, the record a lockfile that vouches for nothing has, with only
/// the URLs `resolved` names too. Merged with `resolved` by
/// [`merge_platform_info`], it gives a record whose every URL the resolution
/// gave, and which keeps the pins `existing` has for them. Also returns what
/// it left out that the merge would have kept. That names no URL, since a
/// secret in the path of one would not be redacted.
fn without_unresolved_urls(
    existing: &PlatformInfo,
    resolved: &PlatformInfo,
) -> (PlatformInfo, Vec<&'static str>) {
    let mut left_out = Vec::new();
    let mut kept = existing.clone();
    if resolved.url.is_none() && existing.url.is_some() {
        left_out.push("the URL");
        kept = PlatformInfo {
            additional_artifacts: existing.additional_artifacts.clone(),
            nix_record: existing.nix_record.clone(),
            nix_man: existing.nix_man.clone(),
            url_api: existing.url_api.clone(),
            ..existing.without_artifact_data()
        };
    }
    if resolved.url_api.is_none() && kept.url_api.take().is_some() {
        left_out.push("the API URL");
    }
    // Paired by position when merged, so in the order `resolved` has them.
    kept.additional_artifacts = resolved
        .additional_artifacts
        .iter()
        .map(|fresh| {
            let mut artifact = existing
                .additional_artifacts
                .iter()
                .find(|old| old.url == fresh.url)
                .unwrap_or(fresh)
                .clone();
            if fresh.url_api.is_none() && artifact.url_api.take().is_some() {
                left_out.push("the API URL of an additional artifact");
            }
            artifact
        })
        .collect();
    // The ones past those a merge pairs, which it would keep.
    let unpaired = (existing.additional_artifacts.iter()).skip(resolved.additional_artifacts.len());
    for artifact in unpaired {
        let named = |fresh: &ArtifactInfo| fresh.url == artifact.url;
        if !resolved.additional_artifacts.iter().any(named) {
            left_out.push("an additional artifact");
        }
    }
    // The tree digest is also of the artifacts left out.
    if existing.additional_artifacts.len() > resolved.additional_artifacts.len()
        || additional_artifacts_changed(
            &existing.additional_artifacts,
            &resolved.additional_artifacts,
        )
    {
        kept.tree = None;
        kept.tree_source = None;
    }
    (kept, left_out)
}

/// The tree digest a merge keeps, and where it came from: `ours`, or
/// `theirs` when that describes the same artifacts. A digest mise computed
/// itself wins over one from mise-versions ([`ChecksumSource::VersionsHost`])
/// taken with the same tool options: the same digest from both loses the
/// mark, and a different one is replaced. Taken with other options, the
/// computed one describes another layout, so `ours`, the side resolved for
/// the current options when locking, stays.
fn merge_tree(
    ours: (Option<&str>, Option<ChecksumSource>),
    theirs: Option<(Option<&str>, Option<ChecksumSource>)>,
) -> (Option<String>, Option<ChecksumSource>) {
    let keep = |(tree, source): (Option<&str>, Option<ChecksumSource>)| {
        (tree.map(str::to_owned), tree.and(source))
    };
    match (ours, theirs) {
        ((None, _), Some(theirs)) => keep(theirs),
        (ours, None) | (ours, Some((None, _))) => keep(ours),
        ((Some(a), a_source), Some((Some(b), b_source))) if a == b => {
            (Some(a.to_owned()), a_source.and(b_source))
        }
        ((Some(a), Some(_)), Some((Some(b), None)))
            if crate::install_tree::recorded_options(a)
                == crate::install_tree::recorded_options(b) =>
        {
            debug!("mise.lock: tree {b} replaces {a}, which came from mise-versions");
            (Some(b.to_owned()), None)
        }
        (ours, Some(_)) => keep(ours),
    }
}

/// Whether `new`, the additional artifacts resolved again, name other bytes
/// than `existing`, the ones the lockfile has. An empty `new` resolved none,
/// and the merge keeps the existing ones.
fn additional_artifacts_changed(existing: &[ArtifactInfo], new: &[ArtifactInfo]) -> bool {
    !new.is_empty()
        && (new.len() != existing.len()
            || existing.iter().zip(new).any(|(old, new)| {
                old.url != new.url
                    || checksum_changed(old.checksum.as_deref(), new.checksum.as_deref())
            }))
}

fn merge_provenance_state(
    current: Option<ProvenanceType>,
    current_verified: Option<bool>,
    other: Option<ProvenanceType>,
    other_verified: Option<bool>,
) -> (Option<ProvenanceType>, Option<bool>) {
    match (current, other) {
        (Some(current), Some(other)) => (
            Some(current.merge(other)),
            current_verified.or(other_verified),
        ),
        (Some(current), None) => (Some(current), current_verified),
        (None, Some(other)) => (Some(other), other_verified),
        (None, None) => (None, current_verified.or(other_verified)),
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    /// Set when `checksum` was not confirmed by a download (see [`ChecksumSource`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum_source: Option<ChecksumSource>,
    /// Size in bytes (read-only field, preserved from existing lockfiles but not written)
    #[serde(skip_serializing, default)]
    pub size: Option<u64>,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url_api: Option<String>,
    /// Request headers `url` needs, as [`PlatformInfo::download_headers`]: used
    /// only to download the artifact for its checksum; never written.
    #[serde(skip)]
    pub download_headers: Option<DownloadHeaders>,
    /// `url` and `url_api` with the logins they are recorded without, as
    /// [`PlatformInfo::download_url`] and [`PlatformInfo::download_url_api`].
    #[serde(skip)]
    pub download_url: Option<LoginUrl>,
    #[serde(skip)]
    pub download_url_api: Option<LoginUrl>,
    /// As [`PlatformInfo::locked_download`], for this artifact.
    #[serde(skip)]
    pub locked_download: Option<LockedDownload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ProvenanceType>,
    /// Opaque legacy metadata, preserved only to avoid churn with older clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance_verified: Option<bool>,
}

impl ArtifactInfo {
    pub(crate) fn has_checksum_and_provenance(&self) -> bool {
        self.checksum.is_some() && self.provenance.is_some()
    }

    /// See [`PlatformInfo::has_vouched_checksum`].
    pub(crate) fn has_vouched_checksum(&self) -> bool {
        self.checksum.is_some() && !self.url.is_empty()
    }

    fn merge_with(&self, other: &ArtifactInfo) -> ArtifactInfo {
        if self.url != other.url {
            return self.clone();
        }
        // The source follows whichever side's checksum is kept.
        let (checksum, checksum_source) = match (&self.checksum, &other.checksum) {
            (Some(self_checksum), Some(other_checksum)) => {
                if other_checksum.starts_with("sha256:") && !self_checksum.starts_with("sha256:") {
                    (Some(other_checksum.clone()), other.checksum_source)
                } else {
                    (Some(self_checksum.clone()), self.checksum_source)
                }
            }
            (Some(checksum), None) => (Some(checksum.clone()), self.checksum_source),
            (None, Some(checksum)) => (Some(checksum.clone()), other.checksum_source),
            (None, None) => (None, None),
        };
        let checksum_source = same_checksum_source(
            &self.checksum,
            self.checksum_source,
            &other.checksum,
            other.checksum_source,
        )
        .unwrap_or(checksum_source);
        // Other bytes under the same URL do not inherit the other side's provenance.
        let (provenance, provenance_verified) =
            if checksum_changed(other.checksum.as_deref(), self.checksum.as_deref()) {
                (self.provenance.clone(), self.provenance_verified)
            } else {
                merge_provenance_state(
                    self.provenance.clone(),
                    self.provenance_verified,
                    other.provenance.clone(),
                    other.provenance_verified,
                )
            };
        ArtifactInfo {
            checksum,
            checksum_source,
            size: self.size.or(other.size),
            url: self.url.clone(),
            url_api: self.url_api.clone().or_else(|| other.url_api.clone()),
            download_headers: None,
            download_url: None,
            download_url_api: None,
            locked_download: None,
            provenance,
            provenance_verified,
        }
    }
}

fn merge_additional_artifacts(
    current: &[ArtifactInfo],
    other: &[ArtifactInfo],
) -> Vec<ArtifactInfo> {
    let shared_len = current.len().min(other.len());
    let mut merged = current
        .iter()
        .zip(other)
        .map(|(current, other)| current.merge_with(other))
        .collect::<Vec<_>>();
    if current.len() > shared_len {
        merged.extend_from_slice(&current[shared_len..]);
    } else if other.len() > shared_len {
        merged.extend_from_slice(&other[shared_len..]);
    }
    merged
}

/// A URL `mise lock` downloads an artifact from in place of the one
/// `mise.lock` records: one that holds a login `mise.lock` leaves out, or the
/// URL the install downloads the artifact from. Its `Debug` output leaves the
/// login out.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginUrl(String);

impl LoginUrl {
    /// `url`, when it holds a login.
    pub(crate) fn of(url: &str) -> Option<Self> {
        (crate::backend::static_helpers::lock_url(url) != url).then(|| Self(url.to_string()))
    }

    /// `url`, with or without a login.
    pub(crate) fn new(url: &str) -> Self {
        Self(url.to_string())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Request headers an artifact is downloaded with, and the downloader that
/// sends them, the one its install uses, so `mise lock` fetches the artifact
/// as the install does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadHeaders {
    /// Sent by mise's HTTP client, as an http or forge backend install sends
    /// them: `headers_forward` rules apply, and credentials (headers and a
    /// login) are dropped when a URL replacement or redirect changes the host.
    Client(reqwest::header::HeaderMap),
    /// A vfox plugin's `PreInstall` headers, sent by the vfox downloader only
    /// to the origin of the plugin's URL, as a vfox install sends them.
    Plugin(reqwest::header::HeaderMap),
}

impl std::fmt::Debug for LoginUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("LoginUrl")
            .field(&crate::backend::static_helpers::lock_url(&self.0))
            .finish()
    }
}

/// What a locked install downloads for an artifact whose install sent a login
/// the release gave ([`PlatformInfo::locked_download`]): the release asset's
/// `url` and `url_api` with only the logins of the `api_url` and `url`
/// options, and the `forge` and `api_url` that select the token sent with
/// them. Nothing is requested until the lockfile update writes the entry
/// ([`crate::backend::github::locked_download_request`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockedDownload {
    /// The release asset's name, for the error.
    pub(crate) name: String,
    pub(crate) url: LoginUrl,
    /// Empty when the asset has no API URL.
    pub(crate) url_api: LoginUrl,
    pub(crate) api_url: LoginUrl,
    pub(crate) forge: crate::backend::backend_type::BackendType,
}

/// Before the entry `info` of `short@version` is written: make the download a
/// locked install of it makes, for each artifact whose install sent a login
/// the release gave ([`PlatformInfo::locked_download`]). The bytes must match
/// the checksum the install pinned; an artifact with no strong pin is pinned
/// by the sha256 of what the download served. When the download fails, the
/// entry is not written: a locked install could not fetch the URL it records.
/// The tool is installed by then, so the error says so.
pub(crate) async fn check_locked_downloads(
    short: &str,
    version: &str,
    info: &mut PlatformInfo,
) -> Result<()> {
    let artifacts = std::iter::once((
        &mut info.locked_download,
        &mut info.checksum,
        &mut info.checksum_source,
    ))
    .chain(info.additional_artifacts.iter_mut().map(|artifact| {
        (
            &mut artifact.locked_download,
            &mut artifact.checksum,
            &mut artifact.checksum_source,
        )
    }));
    for (download, checksum, checksum_source) in artifacts {
        let Some(download) = download.take() else {
            continue;
        };
        locked_download_checksum(&download, checksum, checksum_source)
            .await
            .wrap_err_with(|| {
                format!("{short}@{version} is installed, but mise.lock was not updated for it")
            })?;
    }
    Ok(())
}

/// Download `download` and check it against `checksum`, which becomes its
/// sha256 when it is missing, md5 or sha1, or names no algorithm mise checks.
async fn locked_download_checksum(
    download: &LockedDownload,
    checksum: &mut Option<String>,
    checksum_source: &mut Option<ChecksumSource>,
) -> Result<()> {
    // Before the request: finding a forge token can refresh it over the
    // network.
    jdx_err::ensure!(!Settings::get().offline(), "offline mode is enabled");
    let (url, headers) = crate::backend::github::locked_download_request(download).await?;
    let dir = crate::backend::lock_scratch::download_dir()?;
    let path = dir.path().join("artifact");
    let fetched = async {
        crate::http::HTTP
            .download_file_with_headers(&url, &path, &headers, None)
            .await?;
        if let Some((algorithm, hash)) = checksum.as_deref().and_then(|c| c.split_once(':')) {
            crate::hash::ensure_checksum(&path, hash, None, algorithm)?;
        }
        jdx_err::Ok(())
    };
    fetched
        .await
        .wrap_err_with(|| crate::backend::github::lost_login_error(&download.name, &url))?;
    if !checksum
        .as_deref()
        .is_some_and(crate::backend::static_helpers::is_strong_pin)
    {
        *checksum = Some(format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&path, None)?
        ));
        *checksum_source = None;
    }
    Ok(())
}

#[derive(Debug, Default, Clone, Serialize, PartialEq, Eq)]
pub struct PlatformInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    /// Set when `checksum` was not confirmed by a download (see [`ChecksumSource`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum_source: Option<ChecksumSource>,
    /// Size in bytes (read-only field, preserved from existing lockfiles but not written)
    #[serde(skip_serializing, default)]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url_api: Option<String>,
    /// Request headers `url` needs, from the backend that resolved it. Used
    /// only to download the artifact for its checksum; never written.
    #[serde(skip)]
    pub download_headers: Option<DownloadHeaders>,
    /// `url` with the login it is recorded without, from the config that
    /// resolved it, or the URL the install downloads the artifact from instead
    /// (a forge on a custom API downloads from `url_api`). Used only to
    /// download the artifact for its checksum; never written.
    #[serde(skip)]
    pub download_url: Option<LoginUrl>,
    /// `url_api` with the login it is recorded without, as `download_url` is
    /// for `url`: a login only the configured API URL holds. Used only to
    /// download the artifact for its checksum; never written.
    #[serde(skip)]
    pub download_url_api: Option<LoginUrl>,
    /// Set by an install that downloaded the artifact through a login the
    /// release gave, which `mise.lock` does not record and no config puts
    /// back: the download a locked install of the entry makes instead. The
    /// lockfile update makes it before it writes the entry
    /// ([`check_locked_downloads`]). Never written.
    #[serde(skip)]
    pub locked_download: Option<LockedDownload>,
    /// References to conda packages in the shared conda-packages section (by basename)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conda_deps: Option<Vec<String>>,
    /// Type of provenance detected or verified (SLSA carries its URL).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ProvenanceType>,
    /// Opaque legacy metadata, preserved only to avoid churn with older clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance_verified: Option<bool>,
    /// GitHub attestation probe status when no provenance was verified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github_attestations: Option<GithubAttestationsStatus>,
    /// Who signed the packslip this entry came from, as `scheme:signer`
    /// (a workflow path without its ref, or a key id). Another signer on
    /// a later install is refused: the project committed to this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signer: Option<String>,
    /// `repackager` when the packslip was a repackager's, not the vendor's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attested_by: Option<String>,
    /// For a GitHub or GitLab packslip, the forge's repository ID from the
    /// signing certificate. A rename or a transfer keeps it, so the
    /// commitment follows the repository; a new repository under the same
    /// name has another.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    /// The forge's ID of the repository's owner, as an older mise recorded
    /// it. Read and kept while the repository ID is unchanged, so existing
    /// lockfiles are not rewritten, but ignored: the owner is not part of a
    /// forge project's identity, and mise no longer records a new one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_owner_id: Option<String>,
    /// Ordered release artifacts extracted into the primary artifact's install directory.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub additional_artifacts: Vec<ArtifactInfo>,
    /// The digest of the files an install of these artifacts unpacks, before
    /// any `postinstall` hook (see [`crate::install_tree`]). Recorded with
    /// `verify_installs`, and checked against installed tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// Set when `tree` came from mise-versions, not from unpacking the
    /// artifacts here (see [`ChecksumSource`]). An install that unpacks them
    /// confirms it, which clears this, or reports that it differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_source: Option<ChecksumSource>,
    /// Digest of the signed catalog row or evaluated Nix selection.
    /// The checksum pins the narinfo or nixpkgs source, respectively.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nix_record: Option<String>,
    /// Digest of the output with the man pages that belongs to `nix_record`, if they are
    /// installed too. An entry without it, such as one from an earlier mise, has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nix_man: Option<String>,
}

// Re-export CondaPackageInfo from conda backend for lockfile serialization
pub(crate) use crate::backend::conda::CondaPackageInfo;

impl<'de> Deserialize<'de> for PlatformInfo {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = toml::Value::deserialize(deserializer)?;
        PlatformInfo::try_from(value).map_err(serde::de::Error::custom)
    }
}

impl PlatformInfo {
    /// Returns true if this PlatformInfo has no meaningful data (for serde skip)
    pub(crate) fn is_empty(&self) -> bool {
        self.install.is_none()
            && self.checksum.is_none()
            && self.checksum_source.is_none()
            && self.url.is_none()
            && self.url_api.is_none()
            && self.conda_deps.is_none()
            && self.provenance.is_none()
            && self.provenance_verified.is_none()
            && self.signer.is_none()
            && self.attested_by.is_none()
            && self.repository_id.is_none()
            && self.repository_owner_id.is_none()
            && self.additional_artifacts.is_empty()
            && self.tree.is_none()
            && self.tree_source.is_none()
            && self.nix_record.is_none()
    }

    /// Whether both describe the same persisted data. Ignores `size`, which is
    /// read from existing lockfiles but never written, `download_headers`,
    /// `download_url`, `download_url_api` and `locked_download`.
    pub fn same_persisted_data(&self, other: &PlatformInfo) -> bool {
        fn persisted(info: &PlatformInfo) -> PlatformInfo {
            let mut info = info.clone();
            info.size = None;
            info.download_headers = None;
            info.download_url = None;
            info.download_url_api = None;
            info.locked_download = None;
            for artifact in &mut info.additional_artifacts {
                artifact.size = None;
                artifact.download_headers = None;
                artifact.download_url = None;
                artifact.download_url_api = None;
                artifact.locked_download = None;
            }
            info
        }
        persisted(self) == persisted(other)
    }

    /// Drop the fields that describe one specific downloaded artifact, keeping
    /// the fields that describe how the tool is built or what it depends on.
    /// Used when an entry is known to be for the right tool version but not
    /// necessarily the right artifact.
    pub(crate) fn without_artifact_data(&self) -> Self {
        PlatformInfo {
            install: self.install.clone(),
            conda_deps: self.conda_deps.clone(),
            checksum: None,
            checksum_source: None,
            size: None,
            url: None,
            url_api: None,
            download_headers: None,
            download_url: None,
            download_url_api: None,
            locked_download: None,
            provenance: None,
            provenance_verified: None,
            github_attestations: None,
            // The signer describes the release, not the artifact, so it stays.
            signer: self.signer.clone(),
            attested_by: self.attested_by.clone(),
            repository_id: self.repository_id.clone(),
            repository_owner_id: self.repository_owner_id.clone(),
            additional_artifacts: Default::default(),
            tree: None,
            tree_source: None,
            nix_record: None,
            nix_man: None,
        }
    }

    /// True when the lockfile has checksum-backed, successfully verified provenance.
    pub(crate) fn has_checksum_and_provenance(&self) -> bool {
        self.checksum.is_some() && self.provenance.is_some()
    }

    /// True when the checksum may stand in for verifying the download again:
    /// the entry still has the URL it was recorded with. A checksum without
    /// one ([`Self::is_pinned_without_url`]) pins the bytes, but a lockfile
    /// that is not trusted does not get to say they were verified, so an
    /// install checks them as it would with no lockfile.
    pub(crate) fn has_vouched_checksum(&self) -> bool {
        self.checksum.is_some() && self.url.is_some()
    }

    /// True for an entry that pins the artifact by checksum alone, which is
    /// what a lockfile that is not trusted keeps (see
    /// [`Lockfile::drop_what_needs_trust`]). Locked mode may resolve its URL
    /// from the backend, since the download is still checked against the
    /// checksum.
    pub(crate) fn is_pinned_without_url(&self) -> bool {
        self.url.is_none() && self.checksum.is_some()
    }

    /// The checksum when it may serve as a download pin, which reuses a kept
    /// file with no request: not when no download has confirmed it
    /// ([`ChecksumSource`]). It is still compared after the download.
    pub(crate) fn pin_checksum(&self) -> Option<&String> {
        self.checksum
            .as_ref()
            .filter(|_| self.checksum_source.is_none())
    }

    // A freshly resolved local Nix selection intentionally has no URL.
    // Carrying a previous origin over would invalidate the new lock.
    fn replaces_url(&self, previous: &Self) -> bool {
        previous.url.is_some()
            && self.url != previous.url
            && (self.url.is_some() || self.nix_record.is_some())
    }

    /// Merge this PlatformInfo with another, preserving important data.
    /// - Prefers sha256 checksums over blake3 (more portable/verifiable)
    /// - Preserves a missing URL unless the new Nix record omits it deliberately
    /// - Preserves url_api if missing in self
    /// - Drops the other side's checksum/size/url_api when URLs disagree, since
    ///   those fields describe a specific artifact and become stale if the URL
    ///   changes.
    /// - Drops the other side's provenance when the checksums disagree, since
    ///   provenance describes the bytes the checksum names.
    pub(crate) fn merge_with(&self, other: &PlatformInfo) -> PlatformInfo {
        let url_changed = self.replaces_url(other);
        let install_changed = self.install.is_some() && self.install != other.install;
        let artifact_changed = url_changed
            || install_changed
            || (self.url.is_some() && other.install.as_deref() == Some("source"));

        // For checksums, prefer sha256 over blake3 since sha256 comes from
        // official releases and is more portable/verifiable. If artifacts disagree,
        // ignore the other side's artifact-bound fields entirely.
        // The checksum's source follows whichever side's checksum is kept.
        let (checksum, checksum_source) = if artifact_changed {
            (self.checksum.clone(), self.checksum_source)
        } else {
            match (&self.checksum, &other.checksum) {
                (Some(self_cs), Some(other_cs)) => {
                    let self_is_sha256 = self_cs.starts_with("sha256:");
                    let other_is_sha256 = other_cs.starts_with("sha256:");
                    match (self_is_sha256, other_is_sha256) {
                        (true, _) => (Some(self_cs.clone()), self.checksum_source),
                        (false, true) => (Some(other_cs.clone()), other.checksum_source),
                        // both blake3, use self
                        (false, false) => (Some(self_cs.clone()), self.checksum_source),
                    }
                }
                (Some(cs), None) => (Some(cs.clone()), self.checksum_source),
                (None, Some(cs)) => (Some(cs.clone()), other.checksum_source),
                (None, None) => (None, None),
            }
        };
        let checksum_source = if artifact_changed {
            checksum_source
        } else {
            same_checksum_source(
                &self.checksum,
                self.checksum_source,
                &other.checksum,
                other.checksum_source,
            )
            .unwrap_or(checksum_source)
        };

        let size = if artifact_changed {
            self.size
        } else {
            self.size.or(other.size)
        };

        let url_api = if artifact_changed {
            self.url_api.clone()
        } else {
            self.url_api.clone().or_else(|| other.url_api.clone())
        };

        // Other bytes under the same URL do not inherit the other side's provenance.
        let (provenance, provenance_verified) = if artifact_changed
            || checksum_changed(other.checksum.as_deref(), self.checksum.as_deref())
        {
            (self.provenance.clone(), self.provenance_verified)
        } else {
            merge_provenance_state(
                self.provenance.clone(),
                self.provenance_verified,
                other.provenance.clone(),
                other.provenance_verified,
            )
        };
        // What the artifacts unpack to: the other side's only while they are
        // the same bytes.
        let same_artifacts = !artifact_changed
            && !checksum_changed(other.checksum.as_deref(), self.checksum.as_deref())
            && !additional_artifacts_changed(
                &other.additional_artifacts,
                &self.additional_artifacts,
            );
        let (tree, tree_source) = merge_tree(
            (self.tree.as_deref(), self.tree_source),
            same_artifacts.then_some((other.tree.as_deref(), other.tree_source)),
        );
        PlatformInfo {
            download_headers: None,
            download_url: None,
            download_url_api: None,
            locked_download: None,
            install: self.install.clone().or_else(|| {
                if self.url.is_some() {
                    None
                } else {
                    other.install.clone()
                }
            }),
            checksum,
            checksum_source,
            size,
            url: if artifact_changed {
                self.url.clone()
            } else {
                self.url.clone().or_else(|| other.url.clone())
            },
            url_api,
            conda_deps: self.conda_deps.clone().or_else(|| other.conda_deps.clone()),
            provenance,
            provenance_verified,
            github_attestations: None,
            signer: self.signer.clone().or_else(|| other.signer.clone()),
            // Follows the signer: an entry that names one says who attested,
            // and an absent attested_by then means the vendor.
            attested_by: if self.signer.is_some() {
                self.attested_by.clone()
            } else {
                other.attested_by.clone()
            },
            // The forge IDs come from the same certificate as the signer.
            repository_id: if self.signer.is_some() {
                self.repository_id.clone()
            } else {
                other.repository_id.clone()
            },
            repository_owner_id: if self.signer.is_some() {
                self.repository_owner_id.clone()
            } else {
                other.repository_owner_id.clone()
            },
            tree,
            tree_source,
            // Only from the entry that the record is from.
            nix_man: match &self.nix_record {
                Some(_) => self.nix_man.clone(),
                None => (!artifact_changed
                    && !checksum_changed(other.checksum.as_deref(), self.checksum.as_deref()))
                .then(|| other.nix_man.clone())
                .flatten(),
            },
            nix_record: self.nix_record.clone().or_else(|| {
                (!artifact_changed
                    && !checksum_changed(other.checksum.as_deref(), self.checksum.as_deref()))
                .then(|| other.nix_record.clone())
                .flatten()
            }),
            additional_artifacts: if artifact_changed {
                self.additional_artifacts.clone()
            } else {
                merge_additional_artifacts(&self.additional_artifacts, &other.additional_artifacts)
            },
        }
    }
}

/// A lockfile table being taken apart key by key. An entry has a handful of
/// keys and its reader asks for every key it knows, most of them absent, so
/// comparing the names in order is cheaper than hashing each one asked for.
struct Fields(Vec<(String, toml::Value)>);

impl From<toml::Table> for Fields {
    fn from(table: toml::Table) -> Self {
        Self(table.into_iter().collect())
    }
}

impl Fields {
    fn remove(&mut self, key: &str) -> Option<toml::Value> {
        let index = self.0.iter().position(|(name, _)| name == key)?;
        Some(self.0.remove(index).1)
    }

    fn contains_key(&self, key: &str) -> bool {
        self.0.iter().any(|(name, _)| name == key)
    }
}

impl TryFrom<toml::Value> for PlatformInfo {
    type Error = Report;
    fn try_from(value: toml::Value) -> Result<Self> {
        match value {
            toml::Value::String(checksum) => Ok(PlatformInfo {
                checksum: Some(checksum),
                ..Default::default()
            }),
            toml::Value::Table(t) => {
                let mut t = Fields::from(t);
                let install = match t.remove("install") {
                    Some(toml::Value::String(s)) if s == "source" => Some(s),
                    Some(toml::Value::String(s)) => {
                        bail!("unrecognized install {s:?} in lockfile")
                    }
                    _ => None,
                };
                let checksum = match t.remove("checksum") {
                    Some(toml::Value::String(s)) => Some(s),
                    _ => None,
                };
                let checksum_source = match t.remove("checksum_source") {
                    Some(value) => Some(
                        ChecksumSource::deserialize(value)
                            .map_err(|e| err!("unrecognized checksum_source in lockfile: {e}"))?,
                    ),
                    None => None,
                };
                let size = t
                    .remove("size")
                    .and_then(|v| v.as_integer())
                    .map(|i| i.try_into())
                    .transpose()?;
                let url = match t.remove("url") {
                    Some(toml::Value::String(s)) => Some(s),
                    _ => None,
                };
                let url_api = match t.remove("url_api") {
                    Some(toml::Value::String(s)) => Some(s),
                    _ => None,
                };
                let conda_deps = match t.remove("conda_deps") {
                    Some(toml::Value::Array(arr)) => Some(
                        arr.into_iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect(),
                    ),
                    _ => None,
                };
                let github_attestations = match t.remove("github_attestations") {
                    Some(toml::Value::String(s)) if s == "unavailable" => {
                        Some(GithubAttestationsStatus::Unavailable)
                    }
                    Some(toml::Value::String(s)) => {
                        bail!("unrecognized github_attestations status {s:?} in lockfile")
                    }
                    _ => None,
                };
                // Legacy: read provenance_url for backwards compat with old lockfiles
                let legacy_provenance_url = match t.remove("provenance_url") {
                    Some(toml::Value::String(s)) => Some(s),
                    _ => None,
                };
                let provenance = match t.remove("provenance") {
                    Some(toml::Value::String(s)) => {
                        let mut prov: ProvenanceType = s
                            .parse()
                            .map_err(|_| err!("unrecognized provenance type {s:?} in lockfile"))?;
                        // Attach legacy provenance_url to SLSA if present
                        if let ProvenanceType::Slsa { ref mut url } = prov {
                            *url = legacy_provenance_url;
                        }
                        Some(prov)
                    }
                    Some(toml::Value::Table(mut prov_table)) => {
                        if let Some(slsa_val) = prov_table.remove("slsa") {
                            let slsa_url = match slsa_val {
                                toml::Value::Table(mut st) => match st.remove("url") {
                                    Some(toml::Value::String(u)) => Some(u),
                                    _ => None,
                                },
                                _ => None,
                            };
                            Some(ProvenanceType::Slsa { url: slsa_url })
                        } else {
                            // Unknown table variant
                            let keys: Vec<_> = prov_table.keys().cloned().collect();
                            bail!(
                                "unrecognized provenance table format in lockfile: {:?}",
                                keys
                            );
                        }
                    }
                    _ => None,
                };
                let provenance_verified = t
                    .remove("provenance_verified")
                    .and_then(|value| value.as_bool());
                let github_attestations = if provenance.is_some() {
                    None
                } else {
                    github_attestations
                };
                let signer = match t.remove("signer") {
                    Some(toml::Value::String(s)) => Some(s),
                    _ => None,
                };
                let attested_by = match t.remove("attested_by") {
                    Some(toml::Value::String(s)) if s == "repackager" => Some(s),
                    Some(toml::Value::String(s)) => {
                        bail!("unrecognized attested_by {s:?} in lockfile")
                    }
                    _ => None,
                };
                if t.contains_key("repository_id") || t.contains_key("repository_owner_id") {
                    bail!(
                        "flat repository_id and repository_owner_id lockfile fields are unsupported; use repository_ids in lockfile revision 3"
                    );
                }
                let (repository_id, repository_owner_id) = match t.remove("repository_ids") {
                    Some(toml::Value::Table(mut ids)) => {
                        let repository_id = ids
                            .remove("repository")
                            .map(|value| value.try_into())
                            .transpose()?;
                        let repository_owner_id = ids
                            .remove("owner")
                            .map(|value| value.try_into())
                            .transpose()?;
                        if !ids.is_empty() {
                            bail!(
                                "unrecognized repository_ids fields in lockfile: {:?}",
                                ids.keys().collect::<Vec<_>>()
                            );
                        }
                        if repository_id.is_none() {
                            bail!("repository_ids requires a repository ID");
                        }
                        (repository_id, repository_owner_id)
                    }
                    Some(_) => bail!("repository_ids must be a table in lockfile"),
                    None => (None, None),
                };
                let additional_artifacts = match t.remove("additional_artifacts") {
                    Some(toml::Value::Array(values)) => values
                        .into_iter()
                        .map(|value| value.try_into().map_err(Report::from))
                        .collect::<Result<Vec<ArtifactInfo>>>()?,
                    Some(_) => bail!("additional_artifacts must be an array in lockfile"),
                    None => Vec::new(),
                };
                let nix_record = match t.remove("nix_record") {
                    Some(toml::Value::String(s)) => Some(s),
                    Some(_) => bail!("nix_record must be a string in lockfile"),
                    None => None,
                };
                let nix_man = match t.remove("nix_man") {
                    Some(toml::Value::String(s)) => Some(s),
                    Some(_) => bail!("nix_man must be a string in lockfile"),
                    None => None,
                };
                let tree = match t.remove("tree") {
                    Some(toml::Value::String(s)) => Some(s),
                    Some(_) => bail!("tree must be a string in lockfile"),
                    None => None,
                };
                let tree_source = match t.remove("tree_source") {
                    Some(value) => Some(
                        ChecksumSource::deserialize(value)
                            .map_err(|e| err!("unrecognized tree_source in lockfile: {e}"))?,
                    ),
                    None => None,
                };
                Ok(PlatformInfo {
                    download_headers: None,
                    download_url: None,
                    download_url_api: None,
                    locked_download: None,
                    install,
                    checksum,
                    checksum_source,
                    size,
                    url,
                    url_api,
                    conda_deps,
                    provenance,
                    provenance_verified,
                    github_attestations,
                    signer,
                    attested_by,
                    repository_id,
                    repository_owner_id,
                    additional_artifacts,
                    tree_source: tree.as_ref().and(tree_source),
                    tree,
                    nix_man: nix_record.as_ref().and(nix_man),
                    nix_record,
                })
            }
            _ => bail!("unsupported asset info format"),
        }
    }
}

impl From<PlatformInfo> for toml::Value {
    fn from(platform_info: PlatformInfo) -> Self {
        let mut table = toml::Table::new();
        if let Some(install) = platform_info.install {
            table.insert("install".to_string(), install.into());
        }
        if let Some(checksum) = platform_info.checksum {
            table.insert("checksum".to_string(), checksum.into());
        }
        if let Some(source) = platform_info.checksum_source {
            table.insert("checksum_source".to_string(), source.to_string().into());
        }
        if let Some(url) = platform_info.url {
            table.insert("url".to_string(), url.into());
        }
        if let Some(url_api) = platform_info.url_api {
            table.insert("url_api".to_string(), url_api.into());
        }
        if let Some(conda_deps) = platform_info.conda_deps {
            let deps: toml::Value = conda_deps
                .into_iter()
                .map(toml::Value::String)
                .collect::<Vec<_>>()
                .into();
            table.insert("conda_deps".to_string(), deps);
        }
        if !platform_info.additional_artifacts.is_empty() {
            let artifacts = platform_info
                .additional_artifacts
                .into_iter()
                .map(|artifact| {
                    toml::Value::try_from(artifact)
                        .expect("ArtifactInfo should always serialize to TOML")
                })
                .collect::<Vec<_>>();
            table.insert(
                "additional_artifacts".to_string(),
                toml::Value::Array(artifacts),
            );
        }
        if let Some(ref provenance) = platform_info.provenance {
            match provenance {
                ProvenanceType::Slsa { url: Some(url) } => {
                    let mut slsa_table = toml::Table::new();
                    slsa_table.insert("url".to_string(), url.clone().into());
                    let mut prov_table = toml::Table::new();
                    prov_table.insert("slsa".to_string(), toml::Value::Table(slsa_table));
                    table.insert("provenance".to_string(), toml::Value::Table(prov_table));
                }
                // Slsa without URL and all other variants serialize as plain string
                _ => {
                    table.insert("provenance".to_string(), provenance.to_string().into());
                }
            }
        }
        if let Some(value) = platform_info.provenance_verified {
            table.insert("provenance_verified".to_string(), value.into());
        }
        if let Some(signer) = platform_info.signer {
            table.insert("signer".to_string(), signer.into());
        }
        if let Some(attested_by) = platform_info.attested_by {
            table.insert("attested_by".to_string(), attested_by.into());
        }
        if let Some(repository_id) = platform_info.repository_id {
            let mut ids = toml::Table::new();
            ids.insert("repository".to_string(), repository_id.into());
            if let Some(owner_id) = platform_info.repository_owner_id {
                ids.insert("owner".to_string(), owner_id.into());
            }
            table.insert("repository_ids".to_string(), ids.into());
        }
        if let Some(record) = platform_info.nix_record {
            table.insert("nix_record".to_string(), record.into());
            if let Some(man) = platform_info.nix_man {
                table.insert("nix_man".to_string(), man.into());
            }
        }
        if let Some(tree) = platform_info.tree {
            table.insert("tree".to_string(), tree.into());
            if let Some(source) = platform_info.tree_source {
                table.insert("tree_source".to_string(), source.to_string().into());
            }
        }
        toml::Value::Table(table)
    }
}

#[cfg(test)]
mod tree_digest {
    use super::*;

    const TREE: &str = "v1-sha256:0123";

    fn entry(url: &str, checksum: &str) -> PlatformInfo {
        PlatformInfo {
            url: Some(url.into()),
            checksum: Some(checksum.into()),
            ..Default::default()
        }
    }

    #[test]
    fn nix_record_is_bound_to_the_artifact() {
        let url = "https://cache.nixos.org/example.narinfo";
        let info = PlatformInfo {
            nix_record: Some(TREE.into()),
            nix_man: Some("v1-sha256:4567".into()),
            ..entry(url, "sha256:aa")
        };
        let parsed = PlatformInfo::try_from(toml::Value::from(info.clone())).unwrap();
        assert_eq!(parsed, info);
        assert_eq!(PlatformInfo::from(CachedPlatform::from(&parsed)), info);
        assert_eq!(parsed.without_artifact_data().nix_record, None);
        for new in [
            entry(url, "sha256:bb"),
            entry("https://example.invalid/", "sha256:aa"),
        ] {
            assert_eq!(new.merge_with(&info).nix_record, None);
            assert_eq!(new.merge_with(&info).nix_man, None);
            let merged = merge_platform_info(&info, new);
            assert_eq!((merged.nix_record, merged.nix_man), (None, None));
        }
        let unchanged = merge_platform_info(&info, entry(url, "sha256:aa"));
        assert_eq!(unchanged.nix_man, info.nix_man);
        // A selection without man pages does not take those of the previous entry.
        let without = PlatformInfo {
            nix_man: None,
            ..info.clone()
        };
        assert_eq!(without.merge_with(&info), without);
        assert_eq!(merge_platform_info(&info, without.clone()), without);
        assert_eq!(
            merge_platform_info(&info, entry(url, "sha256:aa"))
                .nix_record
                .as_deref(),
            Some(TREE)
        );
    }

    #[test]
    fn local_nix_selection_clears_the_previous_origin() {
        let previous = entry("https://example.invalid/old", "sha256:aa");
        let local = PlatformInfo {
            checksum: previous.checksum.clone(),
            nix_record: Some(TREE.into()),
            ..Default::default()
        };
        assert_eq!(local.merge_with(&previous), local);
        assert_eq!(merge_platform_info(&previous, local.clone()), local);
        let partial = PlatformInfo {
            nix_record: None,
            ..local
        };
        assert_eq!(partial.merge_with(&previous).url, previous.url);
        assert_eq!(merge_platform_info(&previous, partial).url, previous.url);
    }

    #[test]
    fn tree_survives_toml() {
        let info = PlatformInfo {
            tree: Some(TREE.into()),
            ..entry("https://example.com/a.tar.gz", "sha256:aa")
        };
        let value: toml::Value = info.clone().into();
        assert_eq!(value.get("tree").and_then(|v| v.as_str()), Some(TREE));
        assert_eq!(PlatformInfo::try_from(value).unwrap(), info);
        assert!(
            !PlatformInfo {
                tree: Some(TREE.into()),
                ..Default::default()
            }
            .is_empty()
        );
        assert_eq!(info.without_artifact_data().tree, None);
        let bad = toml::Value::Table(toml::toml! { tree = 1 });
        assert!(PlatformInfo::try_from(bad).is_err());
    }

    /// The digest describes what the artifacts unpack to, so a merge keeps the
    /// recorded one only while they are the same bytes.
    #[test]
    fn a_merge_keeps_the_tree_only_for_the_same_artifacts() {
        let url = "https://example.com/a.tar.gz";
        let existing = PlatformInfo {
            tree: Some(TREE.into()),
            ..entry(url, "sha256:aa")
        };
        let same = merge_platform_info(&existing, entry(url, "sha256:aa"));
        assert_eq!(same.tree.as_deref(), Some(TREE));
        let rebuilt = merge_platform_info(&existing, entry(url, "sha256:bb"));
        assert_eq!(rebuilt.tree, None);
        let moved = merge_platform_info(
            &existing,
            entry("https://example.com/b.tar.gz", "sha256:aa"),
        );
        assert_eq!(moved.tree, None);
        let mut overlay = entry(url, "sha256:aa");
        overlay.additional_artifacts.push(ArtifactInfo {
            url: "https://example.com/extra.tar.gz".into(),
            checksum: Some("sha256:cc".into()),
            ..Default::default()
        });
        assert_eq!(merge_platform_info(&existing, overlay).tree, None);
        let fresh = PlatformInfo {
            tree: Some("v1-sha256:4567".into()),
            ..entry(url, "sha256:aa")
        };
        assert_eq!(
            merge_platform_info(&existing, fresh).tree.as_deref(),
            Some("v1-sha256:4567")
        );

        assert_eq!(
            entry(url, "sha256:aa")
                .merge_with(&existing)
                .tree
                .as_deref(),
            Some(TREE)
        );
        assert_eq!(entry(url, "sha256:bb").merge_with(&existing).tree, None);
    }

    fn listed(tree: &str) -> PlatformInfo {
        PlatformInfo {
            tree: Some(tree.into()),
            tree_source: Some(ChecksumSource::VersionsHost),
            ..entry("https://example.com/a.tar.gz", "sha256:aa")
        }
    }

    fn computed(tree: &str) -> PlatformInfo {
        PlatformInfo {
            tree: Some(tree.into()),
            ..entry("https://example.com/a.tar.gz", "sha256:aa")
        }
    }

    #[test]
    fn tree_source_survives_toml() {
        let info = listed(TREE);
        let value: toml::Value = info.clone().into();
        assert_eq!(
            value.get("tree_source").and_then(|v| v.as_str()),
            Some("mise-versions")
        );
        assert_eq!(PlatformInfo::try_from(value).unwrap(), info);
        // Without a tree it means nothing, and is dropped.
        let orphan = toml::Value::Table(toml::toml! { tree_source = "mise-versions" });
        assert_eq!(PlatformInfo::try_from(orphan).unwrap().tree_source, None);
        let bad =
            toml::Value::Table(toml::toml! { tree = "v1-sha256:00" tree_source = "elsewhere" });
        assert!(PlatformInfo::try_from(bad).is_err());
        assert_eq!(info.without_artifact_data().tree_source, None);
    }

    /// A digest computed here from the artifacts wins over one mise-versions
    /// gave, and confirms it when the two agree.
    #[test]
    fn a_computed_tree_wins_over_a_listed_one() {
        let from_lists = listed(TREE);
        let other = "v1-sha256:4567";
        for (merged, tree, source) in [
            // Resolving again with a fresh local digest.
            (merge_platform_info(&from_lists, computed(TREE)), TREE, None),
            (
                merge_platform_info(&from_lists, computed(other)),
                other,
                None,
            ),
            (
                merge_platform_info(&computed(TREE), listed(other)),
                TREE,
                None,
            ),
            (
                merge_platform_info(
                    &from_lists,
                    entry("https://example.com/a.tar.gz", "sha256:aa"),
                ),
                TREE,
                Some(ChecksumSource::VersionsHost),
            ),
            // Two lockfiles merged, either way round.
            (computed(other).merge_with(&from_lists), other, None),
            (from_lists.merge_with(&computed(other)), other, None),
            (from_lists.merge_with(&computed(TREE)), TREE, None),
            (
                from_lists.merge_with(&listed(TREE)),
                TREE,
                Some(ChecksumSource::VersionsHost),
            ),
        ] {
            assert_eq!(merged.tree.as_deref(), Some(tree));
            assert_eq!(merged.tree_source, source);
        }
    }

    /// A computed digest taken with other tool options (say an old `bin`)
    /// does not replace a listed one resolved for the current options: it
    /// describes another layout, and keeping it would leave installs
    /// unverified however often `mise lock` ran.
    #[test]
    fn a_computed_tree_for_other_options_does_not_win() {
        let old = "v1-sha256:4567;options=0123456789abcdef";
        let current = format!("{TREE};options=fedcba9876543210");
        let merged = merge_platform_info(&computed(old), listed(&current));
        assert_eq!(merged.tree.as_deref(), Some(current.as_str()));
        assert_eq!(merged.tree_source, Some(ChecksumSource::VersionsHost));
        // With the same options, the computed one still wins.
        let same = "v1-sha256:4567;options=fedcba9876543210";
        let merged = merge_platform_info(&computed(same), listed(&current));
        assert_eq!(merged.tree.as_deref(), Some(same));
        assert_eq!(merged.tree_source, None);
    }
}

#[cfg(test)]
mod signer_round_trip {
    use super::*;

    #[test]
    fn signer_and_attestor_survive_toml() {
        let info = PlatformInfo {
            checksum: Some("sha256:ab".into()),
            signer: Some("sigstore-oidc:https://github.com/o/r/.github/workflows/r.yml".into()),
            attested_by: Some("repackager".into()),
            repository_id: Some("922514152".into()),
            repository_owner_id: Some("216188".into()),
            ..Default::default()
        };
        let value: toml::Value = info.clone().into();
        assert_eq!(PlatformInfo::try_from(value).unwrap(), info);
        let repository_only = PlatformInfo {
            repository_owner_id: None,
            ..info.clone()
        };
        let value: toml::Value = repository_only.clone().into();
        assert_eq!(PlatformInfo::try_from(value).unwrap(), repository_only);
        for invalid in [
            toml::Value::Table(toml::toml! { repository_ids = { owner = "216188" } }),
            toml::Value::Table(toml::toml! { repository_ids = "922514152" }),
            toml::Value::Table(toml::toml! { repository_ids = { repository = 922514152 } }),
            toml::Value::Table(toml::toml! { repository_id = "922514152" }),
            toml::Value::Table(toml::toml! { repository_owner_id = "216188" }),
        ] {
            assert!(PlatformInfo::try_from(invalid).is_err());
        }
        assert_eq!(
            info.without_artifact_data().repository_id,
            info.repository_id,
            "the forge IDs describe the release, like the signer"
        );
        // An entry written before mise recorded forge IDs still reads.
        let legacy = toml::Value::Table(toml::toml! {
            checksum = "sha256:ab"
            signer = "sigstore-oidc:https://github.com/o/r/.github/workflows/r.yml"
        });
        let legacy = PlatformInfo::try_from(legacy).unwrap();
        assert_eq!(legacy.signer, info.signer);
        assert_eq!(legacy.repository_id, None);
        assert_eq!(legacy.repository_owner_id, None);
        assert!(!info.is_empty());
        assert_eq!(info.without_artifact_data().signer, info.signer);
        let bad = toml::Value::Table(toml::toml! { attested_by = "someone" });
        assert!(PlatformInfo::try_from(bad).is_err());

        // A vendor-signed entry merged over a repackager's clears attested_by:
        // the mark follows the signer rather than surviving as a floor.
        let vendor = PlatformInfo {
            signer: Some("sigstore-oidc:w".into()),
            ..Default::default()
        };
        assert_eq!(vendor.merge_with(&info).attested_by, None);
        assert_eq!(
            vendor.merge_with(&info).repository_id,
            None,
            "the forge IDs follow the signer they were signed with"
        );
        assert_eq!(
            vendor.merge_with(&info).signer.as_deref(),
            Some("sigstore-oidc:w")
        );
        let unsigned = PlatformInfo::default();
        assert_eq!(
            unsigned.merge_with(&info).attested_by.as_deref(),
            Some("repackager"),
            "an entry naming no signer inherits both"
        );
        assert_eq!(
            unsigned.merge_with(&info).repository_id.as_deref(),
            Some("922514152")
        );
    }
}

impl TryFrom<toml::Value> for CondaPackageInfo {
    type Error = Report;
    fn try_from(value: toml::Value) -> Result<Self> {
        match value {
            toml::Value::Table(mut t) => {
                let url = t
                    .remove("url")
                    .and_then(|v| match v {
                        toml::Value::String(s) => Some(s),
                        _ => None,
                    })
                    .ok_or_else(|| jdx_err::err!("missing url in conda package info"))?;
                let checksum = match t.remove("checksum") {
                    Some(toml::Value::String(s)) => Some(s),
                    _ => None,
                };
                Ok(CondaPackageInfo {
                    url,
                    checksum,
                    computed: false,
                })
            }
            _ => bail!("unsupported conda package info format"),
        }
    }
}

fn existing_lockfile_doc_url(content: &str) -> Option<String> {
    content
        .lines()
        .next()?
        .strip_prefix(LOCKFILE_HEADER_PREFIX)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string)
}

fn existing_lockfile_doc_url_from_path(path: &Path) -> Option<String> {
    file::read_config_to_string(path)
        .ok()
        .and_then(|content| existing_lockfile_doc_url(&content))
}

impl Lockfile {
    pub fn lockfile_version(&self) -> u32 {
        self.lockfile_version
    }

    pub fn upgrade(&mut self) {
        self.lockfile_version = CURRENT_LOCKFILE_VERSION;
    }

    pub fn needs_upgrade(&self) -> bool {
        self.lockfile_version < CURRENT_LOCKFILE_VERSION
    }

    pub fn uses_request_bindings(&self) -> bool {
        self.lockfile_version > 0
    }

    /// The key `short`'s entries are recorded under: its spelling without the
    /// credentials of a URL in it, so a credentialed request finds them.
    fn tool_key(&self, short: &str) -> Option<&String> {
        self.tools
            .get_key_value(&*crate::toolset::install_state::state_short(short))
            .map(|(key, _)| key)
    }

    pub fn tools_for(&self, short: &str) -> Option<&Vec<LockfileTool>> {
        self.tool_key(short).and_then(|key| self.tools.get(key))
    }

    /// The backend this lockfile locks `short` under; see [`locked_backend`].
    pub fn locked_backend(&self, short: &str, version: Option<&str>) -> Option<String> {
        let entries = self.tools_for(short)?.iter().collect::<Vec<_>>();
        locked_backend(&entries, version)
    }

    /// The version and recorded backend of each of `short`'s entries that
    /// names a backend.
    pub fn locked_backends(&self, short: &str) -> Vec<(String, String)> {
        self.tools_for(short)
            .into_iter()
            .flatten()
            .filter_map(|entry| Some((entry.version.clone(), entry.backend.clone()?)))
            .collect()
    }

    /// Whether any of `short`'s entries records artifact data for any platform.
    pub fn tool_has_platforms(&self, short: &str) -> bool {
        self.tools_for(short).is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry.platforms.values().any(|p| !p.is_empty()))
        })
    }

    /// Put back the entries `previous` holds for `short` that this lockfile no
    /// longer has. For a tool whose new pin was withheld, this keeps what the
    /// lockfile recorded, which generation dropped because the tool was still
    /// selected. An entry is its version and options, the key the lockfile
    /// keeps entries apart by, so a variant of a version that is still locked
    /// with other options comes back too.
    ///
    /// The requests a previous entry is bound to come back with it, except
    /// those this lockfile binds again, maybe to another version. They also
    /// come back to an entry this lockfile still has: a request only a skipped
    /// task makes can share a version with one this run locked.
    ///
    /// The platforms in `excluded` were left out on purpose (see
    /// [`ExcludedPlatforms`]), so their records do not come back, and neither does an
    /// entry that had nothing else. An entry still bound to a request the run did not
    /// make, or bound to any request while a task file is skipped, comes back whole: that
    /// request may need what the exclusion names.
    pub fn restore_missing_versions(
        &mut self,
        previous: &Lockfile,
        short: &str,
        excluded: &ExcludedPlatforms,
    ) {
        let Some(entries) = previous.tools_for(short) else {
            return;
        };
        let key = crate::toolset::install_state::state_short(short).into_owned();
        let have = self.tools.get(&key).map(Vec::as_slice).unwrap_or_default();
        let present: BTreeSet<(String, BTreeMap<String, String>)> = have
            .iter()
            .map(|entry| (entry.version.clone(), entry.options.clone()))
            .collect();
        let rebound: BTreeSet<(String, BTreeMap<String, String>)> = have
            .iter()
            .flat_map(|entry| {
                entry
                    .specifiers
                    .iter()
                    .map(|specifier| (specifier.clone(), entry.options.clone()))
            })
            .collect();
        for previous_entry in entries {
            let mut entry = previous_entry.clone();
            let was_bound = !entry.specifiers.is_empty();
            entry
                .specifiers
                .retain(|specifier| !rebound.contains(&(specifier.clone(), entry.options.clone())));
            // A request this run did not make, such as one only a skipped task makes, can share
            // the entry with a request whose `os` option excludes a platform. Its own selector
            // may still need that platform, so the exclusion leaves the entry whole. A request
            // the run made either is bound again or excluded the entry on some platform. While
            // a task file is skipped, a skipped task can make the same request as one the run
            // made, with another `os`, and the entry does not record `os`, so a bound entry
            // stays whole then too.
            let unseen = (excluded.task_file_skipped && was_bound)
                || entry
                    .specifiers
                    .iter()
                    .any(|specifier| !excluded.made(&key, previous_entry, specifier));
            let is_excluded =
                |platform: &String| !unseen && excluded.excludes(&key, previous_entry, platform);
            let recorded = entry.platforms.len() + entry.unsupported_platforms.len();
            let platforms = std::mem::take(&mut entry.platforms)
                .into_iter()
                .filter(|(platform, _)| !is_excluded(platform))
                .collect();
            let unsupported = std::mem::take(&mut entry.unsupported_platforms)
                .into_iter()
                .filter(|platform| !is_excluded(platform))
                .collect();
            entry.platforms = platforms;
            entry.unsupported_platforms = unsupported;
            let left_out = recorded != entry.platforms.len() + entry.unsupported_platforms.len();
            let is_present = present.contains(&(entry.version.clone(), entry.options.clone()));
            // Every request this entry was bound to now resolves to another version, so no
            // request needs it. Back with no specifiers it would read as a legacy entry, which
            // lookups match by version prefix, so a version the run moved away from could be
            // picked again.
            if was_bound && entry.specifiers.is_empty() && !is_present {
                continue;
            }
            if is_present {
                let mut restored = BTreeMap::new();
                if let Some(kept) = self.tools.get_mut(&key).and_then(|have| {
                    have.iter_mut()
                        .find(|kept| kept.version == entry.version && kept.options == entry.options)
                }) {
                    kept.specifiers.extend(entry.specifiers);
                    // This run may have locked the entry for fewer platforms than the requests
                    // it did not see use. The platforms it no longer records come back, with
                    // their downloads or as found unsupported, and the ones it locked, or found
                    // unsupported, stay as it left them. Only from the same backend, though: what
                    // another backend downloaded, or found no build of, says nothing about this
                    // one, and `mise lock --check` would take its marker as this backend's.
                    if kept.backend != entry.backend {
                        continue;
                    }
                    for (platform, info) in entry.platforms {
                        if !kept.platforms.contains_key(&platform)
                            && !kept.unsupported_platforms.contains(&platform)
                        {
                            kept.platforms.insert(platform.clone(), info.clone());
                            restored.insert(platform, info);
                        }
                    }
                    for platform in entry.unsupported_platforms {
                        if !kept.platforms.contains_key(&platform) {
                            kept.unsupported_platforms.insert(platform);
                        }
                    }
                }
                self.restore_conda_packages(previous, &restored);
                continue;
            }
            // Generation wrote nothing for this version because its `os` option excludes every
            // platform it had, as it would with the skipped task file read.
            if left_out && entry.platforms.is_empty() && entry.unsupported_platforms.is_empty() {
                continue;
            }
            self.restore_conda_packages(previous, &entry.platforms);
            self.tools.entry(key.clone()).or_default().push(entry);
        }
    }

    /// Order `short`'s entries as `previous` had them, followed by the ones it
    /// did not have. Restoring entries would otherwise move them, rewriting a
    /// lockfile whose content did not change.
    pub fn follow_entry_order(&mut self, previous: &Lockfile, short: &str) {
        let key = crate::toolset::install_state::state_short(short);
        let (Some(old), Some(entries)) = (previous.tools_for(short), self.tools.get_mut(&*key))
        else {
            return;
        };
        entries.sort_by_key(|entry| {
            old.iter()
                .position(|o| o.version == entry.version && o.options == entry.options)
                .unwrap_or(old.len())
        });
    }

    /// Generation dropped the shared package records that the conda_deps of `platforms`, an
    /// entry's restored platforms, name along with them, so bring them back from `previous`.
    /// Only the missing ones: a record this run wrote for the same package file was resolved
    /// now, so it stays, and a different old one is reported rather than written over it.
    fn restore_conda_packages(
        &mut self,
        previous: &Lockfile,
        platforms: &BTreeMap<String, PlatformInfo>,
    ) {
        for (platform, info) in platforms {
            for dep in info.conda_deps.iter().flatten() {
                let Some(package) = previous.get_conda_package(platform, dep) else {
                    continue;
                };
                match self.get_conda_package(platform, dep) {
                    None => self.set_conda_package(platform, dep, package.clone()),
                    Some(fresh) if fresh == package => {}
                    Some(fresh) => warn!(
                        "conda package {dep} for {platform} was locked from {} now and from {} before; keeping the new record",
                        fresh.url, package.url
                    ),
                }
            }
        }
    }

    /// Whether `short`'s entry at `version` records artifact data for any platform.
    pub fn has_platforms(&self, short: &str, version: &str) -> bool {
        self.tools_for(short).is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry.version == version && entry.platforms.values().any(|p| !p.is_empty())
            })
        })
    }

    fn tools_for_mut(&mut self, short: &str) -> Option<&mut Vec<LockfileTool>> {
        let key = self.tool_key(short)?.clone();
        self.tools.get_mut(&key)
    }

    /// Move `short`'s entries at `versions` locked under `from` to the backend
    /// `to` returns for their version, keeping the version and dropping the
    /// artifact data and dependency graphs recorded for the old backend so the
    /// next lock records the new one's. Returns each moved version with its new
    /// backend and whether the old entry carried artifact data.
    pub fn switch_backend(
        &mut self,
        short: &str,
        from: &str,
        versions: &BTreeSet<String>,
        to: impl Fn(&str) -> Option<String>,
    ) -> Vec<(String, String, bool)> {
        let Some(entries) = self.tools_for_mut(short) else {
            return vec![];
        };
        let mut moved = vec![];
        for entry in entries.iter_mut().filter(|entry| {
            entry.backend.as_deref() == Some(from) && versions.contains(&entry.version)
        }) {
            if let Some(backend) = to(&entry.version) {
                // Only artifacts count: a platform the new backend also has no
                // build for is not a failed switch. The relock still tries the
                // marked platforms, which are among the lockfile's platforms.
                let had_platforms = entry.platforms.values().any(|p| !p.is_empty());
                entry.backend = Some(backend.clone());
                entry.platforms.clear();
                // The old backend having no build says nothing about the new one.
                entry.unsupported_platforms.clear();
                // Dependency graphs are recorded per backend too.
                entry.aube = None;
                entry.uv = None;
                moved.push((entry.version.clone(), backend, had_platforms));
            }
        }
        moved
    }

    /// Drop `specifier` from the entries of `short` locked with `options`.
    pub fn unbind_request(
        &mut self,
        short: &str,
        specifier: &str,
        options: &BTreeMap<String, String>,
    ) {
        if let Some(tools) = self.tools_for_mut(short) {
            for tool in tools.iter_mut().filter(|tool| &tool.options == options) {
                tool.specifiers.remove(specifier);
            }
        }
    }

    pub fn bind_request(
        &mut self,
        short: &str,
        specifier: &str,
        version: &str,
        options: &BTreeMap<String, String>,
    ) -> bool {
        if !self.uses_request_bindings() {
            return false;
        }
        let Some(tools) = self.tools_for_mut(short) else {
            return false;
        };
        let Some(target_idx) = tools
            .iter()
            .position(|tool| tool.version == version && &tool.options == options)
        else {
            return false;
        };
        for tool in tools.iter_mut().filter(|tool| &tool.options == options) {
            tool.specifiers.remove(specifier);
        }
        tools[target_idx].specifiers.insert(specifier.to_string());
        true
    }

    /// Drop the entries that every request they had in `previous` has moved
    /// off. Left with no specifiers they would read as legacy entries, which
    /// lookups match by version prefix. An entry whose request was only unbound
    /// stays, as do those of a package pinned to more than one repository, and
    /// a repository that only dropped entries named stays pinned.
    pub fn remove_moved_entries(&mut self, previous: &Lockfile) {
        let disagreeing = self.disagreeing_packages();
        for (short, entries) in &mut self.tools {
            let Some(previous) = previous.tools.get(short) else {
                continue;
            };
            let moved = entries
                .iter()
                .map(|entry| {
                    entry.specifiers.is_empty()
                        && !entry
                            .backend
                            .as_ref()
                            .is_some_and(|backend| disagreeing.contains(backend))
                        && previous.iter().any(|old| {
                            old.version == entry.version
                                && old.options == entry.options
                                && !old.specifiers.is_empty()
                                && old.specifiers.iter().all(|specifier| {
                                    entries.iter().any(|other| {
                                        other.options == entry.options
                                            && other.specifiers.contains(specifier)
                                    })
                                })
                        })
                })
                .collect_vec();
            let mut moved = moved.into_iter();
            entries.retain(|_| !moved.next().unwrap_or_default());
        }
        self.keep_package_pins_of(previous);
    }

    pub fn read<P: AsRef<Path>>(path: P) -> Result<Self> {
        Ok(Self::read_if_present(path)?.unwrap_or_default())
    }

    fn read_if_present<P: AsRef<Path>>(path: P) -> Result<Option<Self>> {
        let path = path.as_ref();
        if skip_config_on_share(path) {
            return Ok(None);
        }
        // A lockfile name that is a pipe or links to a device is not a
        // lockfile, and reading one whole would never end.
        match fs::metadata(path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Ok(Some(Lockfile::default())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        trace!("reading lockfile {}", path.display_user());
        // Sidecars belong to the lockfile target, including when only the
        // lockfile (and not its sidecar files) has been symlinked elsewhere.
        let target = match path
            .is_symlink()
            .then(|| fs::canonicalize(path))
            .transpose()
        {
            Ok(target) => target,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        match Self::read_from(path, target.as_deref().unwrap_or(path)) {
            Ok(lockfile) => Ok(Some(lockfile)),
            Err(err)
                if err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    fn read_from(link: &Path, path: &Path) -> Result<Self> {
        let content = file::read_config_to_string(path)?;
        let generated_header_url = existing_lockfile_doc_url(&content);
        // Named by the link, not its target: the link decides whether to quote.
        let LockfileEntries {
            empty,
            lockfile_version,
            tools,
            rest: mut table,
        } = LockfileEntries::of(&content, |err| {
            crate::config::config_file::diagnostic::hide_linked_source(err, &content, link)
        })?;
        if empty {
            return Ok(Lockfile {
                generated_header_url,
                ..Default::default()
            });
        }

        let mut lockfile = Lockfile {
            lockfile_version: lockfile_version.min(CURRENT_LOCKFILE_VERSION),
            generated_header_url,
            ..Default::default()
        };

        for (short, versions) in tools {
            let versions = versions
                .into_iter()
                .map(|mut entry| -> Result<_> {
                    if let Some(graph) = &mut entry.uv {
                        graph.resolve_path(path)?;
                    }
                    if let Some(graph) = &mut entry.aube {
                        graph.resolve_path(path)?;
                    }
                    // A lockfile records a URL-named tool without its credentials.
                    if let Some(backend) = &mut entry.backend {
                        *backend = crate::toolset::install_state::state_short(backend).into_owned();
                    }
                    Ok(entry)
                })
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .filter(|entry| {
                    let Some(full) = entry.backend.as_deref() else {
                        return true;
                    };
                    if !backend_names_no_tool(full) {
                        return true;
                    }
                    warn_once!(
                        "{} locks {short}@{} to the backend {full:?}, which names no tool; ignoring the entry",
                        display_path(path),
                        entry.version,
                    );
                    false
                })
                .collect_vec();
            if versions.is_empty() {
                continue;
            }
            lockfile
                .tools
                .entry(crate::toolset::install_state::state_short(&short).into_owned())
                .or_default()
                .extend(versions);
        }

        // A lockfile does not record whether GitHub or mise-versions chose a
        // locked asset ID, so have each one confirmed before it is downloaded.
        for info in lockfile
            .tools
            .values()
            .flatten()
            .flat_map(|tool| tool.platforms.values())
        {
            let additional = info.additional_artifacts.iter().map(|a| &a.url_api);
            for url_api in std::iter::once(&info.url_api).chain(additional).flatten() {
                crate::versions_host::remember_locked_asset_api_url(url_api);
            }
        }

        if lockfile_version < FORGE_IDS_LOCKFILE_VERSION
            && lockfile.tools.values().flatten().any(|tool| {
                tool.platforms
                    .values()
                    .any(|info| info.repository_id.is_some() || info.repository_owner_id.is_some())
            })
        {
            bail!(
                "forge repository IDs require lockfile revision {FORGE_IDS_LOCKFILE_VERSION}; run `mise lock --upgrade`"
            );
        }

        if lockfile_version < PACKAGE_PROVENANCE_LOCKFILE_VERSION
            && lockfile
                .tools
                .values()
                .flatten()
                .any(|tool| tool.provenance.is_some())
        {
            bail!(
                "npm package provenance requires lockfile revision {PACKAGE_PROVENANCE_LOCKFILE_VERSION}; run `mise lock --upgrade`"
            );
        }

        if let Some(package_pins) = table.remove("package-pins") {
            if lockfile_version < PACKAGE_PINS_LOCKFILE_VERSION {
                bail!(
                    "npm package pins require lockfile revision {PACKAGE_PINS_LOCKFILE_VERSION}; run `mise lock --upgrade`"
                );
            }
            lockfile.package_pins = package_pins.try_into()?;
        }
        if let Some(conflicts) = table.remove("package-pin-conflicts") {
            if lockfile_version < PACKAGE_PINS_LOCKFILE_VERSION {
                bail!(
                    "npm package pin conflicts require lockfile revision {PACKAGE_PINS_LOCKFILE_VERSION}; run `mise lock --upgrade`"
                );
            }
            lockfile.package_pin_conflicts = conflicts.try_into()?;
        }

        if lockfile_version < 2
            && lockfile
                .tools
                .values()
                .flatten()
                .any(|tool| tool.uv.is_some())
        {
            bail!(
                "Python dependency graphs require lockfile revision 2; run `mise lock --upgrade`"
            );
        }

        if let Some(locked) = table.remove("skills") {
            lockfile.skills = skills::parse(locked)?;
        }

        if let Some(locked) = table.remove("bootstrap-plugins") {
            lockfile.bootstrap_plugins = bootstrap_plugins::parse(locked)?;
        }

        if let Some(locked) = table.remove("native-packages") {
            if lockfile_version < NATIVE_PACKAGES_LOCKFILE_VERSION {
                bail!(
                    "native packages require lockfile revision {NATIVE_PACKAGES_LOCKFILE_VERSION}"
                );
            }
            lockfile.native_packages = locked.try_into().wrap_err("invalid [native-packages]")?;
            native_packages::validate(&lockfile.native_packages)?;
        }

        if let Some(tool_stubs) = table.remove("tool-stubs") {
            let tool_stubs: Vec<String> = tool_stubs.try_into()?;
            lockfile.tool_stubs = tool_stubs.into_iter().collect();
        }

        // Parse conda-packages section: platform -> basename -> CondaPackageInfo
        if let Some(conda_packages) = table.remove("conda-packages") {
            let platforms: toml::Table = conda_packages.try_into()?;
            for (platform, packages) in platforms {
                let packages_table: toml::Table = packages.try_into()?;
                for (basename, info) in packages_table {
                    let info: CondaPackageInfo = info.try_into()?;
                    lockfile
                        .conda_packages
                        .entry(platform.clone())
                        .or_default()
                        .insert(basename, info);
                }
            }
        }

        Ok(lockfile)
    }

    fn save<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        if let Some(prepared) = self.prepare_write(path.as_ref())? {
            prepared.publish()?;
        }
        Ok(())
    }

    pub fn prepare_write(&self, path: &Path) -> Result<Option<PreparedWrite>> {
        self.ensure_no_credential_queries()?;
        ensure_off_network_share(path)?;
        // Checked before the lockfile's own link is followed: below a directory link that leaves
        // the project, a lockfile that is itself a link to a file beside it stays in its own
        // directory and would pass the check on that link.
        if let Some(project) =
            crate::config::config_file::config_root::linked_lockfile_project(path)
            && leads_out_of(path, &project)
            && !project_vouches_for_linked_lockfile(path, &project)
        {
            bail!(
                "refusing to write lockfile {}: it is reached through a symlink inside {}, which leads out of that project, and a link out is only followed for global config, or for trusted config outside safe mode. Run `mise trust` in {} if the link is yours",
                display_path_escaped(path),
                display_path_escaped(&project),
                display_path_escaped(&project)
            );
        }
        // Resolve the lockfile target before choosing sidecar locations and pointers.
        let mut source_symlink = None;
        let target = if path.is_symlink() {
            // If the existing lockfile is a symlink, resolve it and update the target instead
            // of replacing the symlink
            trace!(
                "lockfile {} is a symlink, updating target instead of replacing",
                display_path(path)
            );

            match fs::canonicalize(path) {
                Ok(link_target) => {
                    let link = graph::absolute(path);
                    if !may_write_through_symlink(&link, &link_target) {
                        bail!(
                            "refusing to write lockfile {} through its symlink to {}: a link out of the lockfile's directory is only followed for global config, or for trusted config outside safe mode",
                            display_path_escaped(path),
                            display_path_escaped(&link_target)
                        );
                    }
                    source_symlink = Some(link);
                    trace!(
                        "resolved lockfile symlink {} to {}",
                        display_path(path),
                        display_path(&link_target)
                    );
                    link_target
                }
                Err(e) => {
                    // Dangling symlink – fall back to overwriting the symlink itself
                    // TODO: Maybe instead of overwriting, we should create the new lockfile at
                    // the symlink's target path?
                    warn!(
                        "lockfile {} is a dangling symlink ({}), overwriting the symlink itself",
                        display_path(path),
                        e
                    );
                    path.to_path_buf()
                }
            }
        } else {
            path.to_path_buf()
        };
        let path = target.as_path();

        let mut lockfile = toml::Table::new();
        if self.lockfile_version < FORGE_IDS_LOCKFILE_VERSION
            && self.tools.values().flatten().any(|tool| {
                tool.platforms
                    .values()
                    .any(|info| info.repository_id.is_some() || info.repository_owner_id.is_some())
            })
        {
            warn!(
                "forge repository IDs require lockfile revision {FORGE_IDS_LOCKFILE_VERSION}; omitting them from revision {}. Run `mise lock --upgrade` to record them",
                self.lockfile_version
            );
        }

        if self.lockfile_version < PACKAGE_PROVENANCE_LOCKFILE_VERSION
            && self
                .tools
                .values()
                .flatten()
                .any(|tool| tool.provenance.is_some())
        {
            // npm provenance is verified by default, so most lockfiles that hit
            // this never asked for a pin; only the paranoid category warns.
            let message = format!(
                "npm package provenance requires lockfile revision {PACKAGE_PROVENANCE_LOCKFILE_VERSION}; omitting it from revision {}. Run `mise lock --upgrade` to verify and record it",
                self.lockfile_version
            );
            if Settings::get().paranoid.provenance() {
                warn!("{message}");
            } else {
                debug!("{message}");
            }
        }

        let package_pins = self.package_pins_to_write();
        let package_pin_conflicts = self.package_pin_conflicts_to_write();
        if self.lockfile_version < PACKAGE_PINS_LOCKFILE_VERSION
            && !package_pin_conflicts.is_empty()
        {
            let message = format!(
                "recording that an npm package's pins disagree requires lockfile revision {PACKAGE_PINS_LOCKFILE_VERSION}; omitting it from revision {}. Run `mise lock --upgrade` to record it",
                self.lockfile_version
            );
            if Settings::get().paranoid.provenance() {
                warn!("{message}");
            } else {
                debug!("{message}");
            }
        }
        if self.lockfile_version < PACKAGE_PINS_LOCKFILE_VERSION && !package_pins.is_empty() {
            let message = format!(
                "keeping an npm package's pin after its pinned entries are pruned requires lockfile revision {PACKAGE_PINS_LOCKFILE_VERSION}; omitting it from revision {}. Run `mise lock --upgrade` to record it",
                self.lockfile_version
            );
            if Settings::get().paranoid.provenance() {
                warn!("{message}");
            } else {
                debug!("{message}");
            }
        }

        let write_skills = !self.skills.is_empty() && self.can_record_skills();
        if !self.skills.is_empty() && !write_skills {
            warn!(
                "locking skills requires lockfile revision {CURRENT_LOCKFILE_VERSION}; omitting them from revision {}. Run `mise lock --upgrade` to record them",
                self.lockfile_version
            );
        }

        let write_plugins = !self.bootstrap_plugins.is_empty() && self.can_record_plugins();
        if !self.bootstrap_plugins.is_empty() && !write_plugins {
            warn!(
                "locking plugins requires lockfile revision {CURRENT_LOCKFILE_VERSION}; omitting them from revision {}. Run `mise lock --upgrade` to record them",
                self.lockfile_version
            );
        }

        if self.lockfile_version > 0 {
            let version = if write_plugins {
                BOOTSTRAP_PLUGINS_LOCKFILE_VERSION
            } else if !self.native_packages.is_empty() {
                NATIVE_PACKAGES_LOCKFILE_VERSION
            } else if write_skills {
                SKILLS_LOCKFILE_VERSION
            } else {
                self.lockfile_version
            };
            lockfile.insert("lockfile_version".to_string(), i64::from(version).into());
        }

        if !self.tool_stubs.is_empty() {
            lockfile.insert(
                "tool-stubs".to_string(),
                self.tool_stubs.iter().cloned().collect::<Vec<_>>().into(),
            );
        }

        if write_skills {
            lockfile.insert("skills".to_string(), toml::Value::try_from(&self.skills)?);
        }

        if write_plugins {
            let value = toml::Value::try_from(&self.bootstrap_plugins)?;
            lockfile.insert("bootstrap-plugins".to_string(), value);
        }

        if !self.native_packages.is_empty() {
            if self.lockfile_version < CURRENT_LOCKFILE_VERSION {
                bail!("locking native packages requires `mise lock --upgrade`");
            }
            native_packages::validate(&self.native_packages)?;
            let value = toml::Value::try_from(&self.native_packages)?;
            if let Some((field, param)) = find_credential_query(&value, "native-packages".into()) {
                bail!(
                    "refusing to record {field} in mise.lock because URL parameter `{param}` looks like a credential"
                );
            }
            lockfile.insert("native-packages".into(), value);
        }

        // Write conda-packages section first (before tools for nicer ordering)
        if !self.conda_packages.is_empty() {
            let mut conda_packages = toml::Table::new();
            for (platform, packages) in &self.conda_packages {
                let mut platform_table = toml::Table::new();
                for (basename, info) in packages {
                    let mut pkg_table = toml::Table::new();
                    // A locked conda install takes the login back from the
                    // configured channel, so none is recorded, including in
                    // an entry kept from an earlier lockfile.
                    pkg_table.insert(
                        "url".to_string(),
                        crate::backend::static_helpers::lock_url(&info.url).into(),
                    );
                    if let Some(checksum) = &info.checksum {
                        pkg_table.insert("checksum".to_string(), checksum.clone().into());
                    }
                    platform_table.insert(basename.clone(), pkg_table.into());
                }
                conda_packages.insert(platform.clone(), platform_table.into());
            }
            lockfile.insert("conda-packages".to_string(), conda_packages.into());
        }

        if self.lockfile_version >= PACKAGE_PINS_LOCKFILE_VERSION && !package_pins.is_empty() {
            lockfile.insert(
                "package-pins".to_string(),
                toml::Value::try_from(package_pins)?,
            );
        }
        if self.lockfile_version >= PACKAGE_PINS_LOCKFILE_VERSION
            && !package_pin_conflicts.is_empty()
        {
            lockfile.insert(
                "package-pin-conflicts".to_string(),
                toml::Value::try_from(package_pin_conflicts)?,
            );
        }

        // Write tools section
        let mut tools = toml::Table::new();
        // The lockfile on disk also says where its graphs are kept: a version
        // bump drops the only entry that recorded the layout.
        let on_disk = Lockfile::read(path).unwrap_or_default();
        let mut sidecars =
            graph::SidecarWrites::keeping(path, self.sidecar_dirs().chain(on_disk.sidecar_dirs()));
        sidecars.reserve_neighbours(path);
        for entry in self.tools.values().flatten() {
            if let Some(graph) = &entry.uv {
                sidecars.reserve(graph);
            }
            if let Some(graph) = &entry.aube {
                sidecars.reserve(graph);
            }
        }
        for (short, versions) in &self.tools {
            // Always write Multi-Version format (array format) for consistency
            let value: toml::Value = versions
                .iter()
                .cloned()
                .map(|mut version| -> Result<toml::Value> {
                    if let Some(graph) = &version.uv {
                        version.uv = Some(sidecars.prepare(
                            graph,
                            short,
                            &version.version,
                            version.backend.as_deref(),
                            &version.options,
                        )?);
                    }
                    if let Some(graph) = &version.aube {
                        version.aube = Some(sidecars.prepare(
                            graph,
                            short,
                            &version.version,
                            version.backend.as_deref(),
                            &version.options,
                        )?);
                    }
                    let uv = version
                        .uv
                        .as_ref()
                        .map(|g| g.pointer(path.parent().unwrap_or(Path::new("."))))
                        .transpose()?;
                    let aube = version
                        .aube
                        .as_ref()
                        .map(|g| g.pointer(path.parent().unwrap_or(Path::new("."))))
                        .transpose()?;
                    // Forge IDs belong to revision 3. Preserve the existing
                    // revision on ordinary writes; `mise lock --upgrade` opts in.
                    if self.lockfile_version < FORGE_IDS_LOCKFILE_VERSION {
                        for platform in version.platforms.values_mut() {
                            platform.repository_id = None;
                            platform.repository_owner_id = None;
                        }
                    }
                    if self.lockfile_version < PACKAGE_PROVENANCE_LOCKFILE_VERSION {
                        version.provenance = None;
                    }
                    let mut value = version.into_toml_value(self.lockfile_version > 0);
                    if let Some(uv) = uv {
                        value.as_table_mut().unwrap().insert("uv".into(), uv);
                    }
                    if let Some(aube) = aube {
                        value.as_table_mut().unwrap().insert("aube".into(), aube);
                    }
                    Ok(value)
                })
                .collect::<Result<Vec<toml::Value>>>()?
                .into();
            tools.insert(short.clone(), value);
        }
        lockfile.insert("tools".to_string(), tools.into());

        let content = toml::to_string_pretty(&toml::Value::Table(lockfile))?;
        let content = format(content.parse()?);
        let doc_url = self
            .generated_header_url
            .clone()
            .or_else(|| existing_lockfile_doc_url_from_path(path))
            .unwrap_or_else(|| DEFAULT_LOCKFILE_DOC_URL.to_string());
        let content = format!("{LOCKFILE_HEADER_PREFIX}{doc_url}\n\n{content}");
        sidecars.collect_garbage();
        // Bounded and non-blocking: a pipe or oversized file at the lockfile's
        // path reads as different, so it is replaced rather than read.
        if file::read_config_to_string(path).ok().as_deref() == Some(content.as_str()) {
            if !sidecars.has_changes() {
                return Ok(None);
            }
            return Ok(Some(PreparedWrite {
                tmp: None,
                target: path.to_path_buf(),
                source_symlink,
                sidecars,
            }));
        }

        // Use atomic write: write to a uniquely-named temp file, then persist.
        // - Prevents partial writes from corrupting the lockfile.
        // - Unique temp name prevents races when multiple mise processes update
        //   the same lockfile concurrently (e.g. parallel linters each triggering
        //   `install_missing_bin`). A fixed `mise.lock.tmp` collided here and the
        //   loser of the rename race got ENOENT.
        // Write alongside the real target so the rename stays on the same filesystem.
        let parent = target
            .parent()
            .ok_or_else(|| err!("lockfile path has no parent: {}", display_path(&target)))?;
        let mut tmp = lockfile_tmp(parent, &target)?;
        tmp.as_file_mut().write_all(content.as_bytes())?;
        tmp.as_file().sync_all()?;
        Ok(Some(PreparedWrite {
            tmp: Some(tmp),
            target,
            source_symlink,
            sidecars,
        }))
    }

    /// Add or update a conda package in the shared section
    /// `basename` is without extension, e.g., "ncurses-6.4-h7ea286d_0"
    pub(crate) fn set_conda_package(
        &mut self,
        platform: &str,
        basename: &str,
        info: CondaPackageInfo,
    ) {
        self.conda_packages
            .entry(platform.to_string())
            .or_default()
            .insert(basename.to_string(), info);
    }

    /// Get a conda package from the shared section by basename
    pub fn get_conda_package(&self, platform: &str, basename: &str) -> Option<&CondaPackageInfo> {
        self.conda_packages.get(platform)?.get(basename)
    }

    /// Remove unreferenced conda packages from the shared section.
    /// A package is unreferenced if no tool's conda_deps references it.
    fn cleanup_unreferenced_conda_packages(&mut self) {
        // Collect all referenced conda packages (platform -> set of basenames)
        let mut referenced: HashMap<String, HashSet<String>> = HashMap::new();
        for tools in self.tools.values() {
            for tool in tools {
                for (platform, info) in &tool.platforms {
                    if let Some(deps) = &info.conda_deps {
                        for dep in deps {
                            referenced
                                .entry(platform.clone())
                                .or_default()
                                .insert(dep.clone());
                        }
                    }
                }
            }
        }

        // Remove unreferenced packages
        for (platform, packages) in &mut self.conda_packages {
            let referenced_for_platform = referenced.get(platform);
            packages.retain(|basename, _| {
                referenced_for_platform
                    .map(|refs| refs.contains(basename))
                    .unwrap_or(false)
            });
        }

        // Remove empty platform entries
        self.conda_packages
            .retain(|_, packages| !packages.is_empty());
    }

    /// Get all platform keys present in the lockfile
    pub fn all_platform_keys(&self) -> BTreeSet<String> {
        let mut platforms = BTreeSet::new();
        for tools in self.tools.values() {
            for tool in tools {
                for platform_key in tool.platforms.keys().chain(&tool.unsupported_platforms) {
                    platforms.insert(platform_key.clone());
                }
            }
        }
        platforms
    }

    /// `platforms`, those being locked, and the others this lockfile may have entries for. An
    /// entry with a dependency graph does not name its platforms, so the common ones are there.
    pub fn known_platforms(&self, platforms: &[Platform]) -> Vec<Platform> {
        platforms
            .iter()
            .cloned()
            .chain([Platform::current()])
            .chain(Platform::common_platforms())
            .chain(
                self.all_platform_keys()
                    .iter()
                    .filter_map(|key| Platform::parse(key).ok()),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn retain_graph_entries(&mut self, mut keep: impl FnMut(&str, &LockfileTool) -> bool) {
        for (short, entries) in &mut self.tools {
            let previous = entries.clone();
            entries
                .retain(|entry| (entry.uv.is_none() && entry.aube.is_none()) || keep(short, entry));
            record_dropped_package_pins(&mut self.package_pins, &previous, entries);
        }
    }

    /// Drop unbound (no specifiers) entries that a bound entry of the same
    /// version and backend supersedes. An unbound entry with platform data the
    /// bound entry lacks or records differently (checksum, URL), or with an
    /// `unsupported_platforms` entry the bound entry does not account for, is
    /// kept, as is any unbound entry with no bound sibling.
    /// `in_scope` limits the pruning to tools the caller resolved.
    pub fn retain_unsuperseded_unbound_entries(
        &mut self,
        mut in_scope: impl FnMut(&str, &LockfileTool) -> bool,
    ) {
        for (short, entries) in &mut self.tools {
            let superseded = |entry: &LockfileTool, all: &[LockfileTool]| {
                entry.specifiers.is_empty()
                    && entry.uv.is_none()
                    && entry.aube.is_none()
                    && all.iter().any(|bound| {
                        !bound.specifiers.is_empty()
                            && bound.version == entry.version
                            && bound.backend == entry.backend
                            && entry.platforms.iter().all(|(key, info)| {
                                bound
                                    .platforms
                                    .get(key)
                                    .is_some_and(|b| b.same_persisted_data(info))
                            })
                            && entry.unsupported_platforms.iter().all(|key| {
                                bound.platforms.contains_key(key)
                                    || bound.unsupported_platforms.contains(key)
                            })
                    })
            };
            let drop = entries
                .iter()
                .map(|entry| in_scope(short, entry) && superseded(entry, entries))
                .collect_vec();
            let previous = entries.clone();
            let mut drop = drop.into_iter();
            entries.retain(|_| !drop.next().unwrap_or(false));
            record_dropped_package_pins(&mut self.package_pins, &previous, entries);
        }
    }

    pub fn tool_stubs(&self) -> &BTreeSet<String> {
        &self.tool_stubs
    }

    /// Record that `stub` reads its entries from the lockfile at `lockfile_path`.
    pub fn add_tool_stub(&mut self, lockfile_path: &Path, stub: &Path) -> Result<()> {
        self.tool_stubs
            .insert(tool_stub_reference(lockfile_path, stub)?);
        Ok(())
    }

    /// Drop references to stubs that were deleted, that now find a different
    /// lockfile, or that lead out of the checkout holding the lockfile.
    /// Returns whether any reference was dropped.
    pub fn retain_live_tool_stubs(&mut self, lockfile_path: &Path) -> bool {
        let before = self.tool_stubs.len();
        let checkout = checkout_root(lockfile_path);
        self.tool_stubs.retain(|reference| {
            let stub = tool_stub_path(lockfile_path, reference);
            // Not looked at, so it may still be there.
            if skip_config_on_share(&stub) {
                return true;
            }
            stub.is_file()
                && checkout.as_ref().is_none_or(|root| {
                    dunce::canonicalize(&stub).is_ok_and(|stub| stub.starts_with(root))
                })
                && lockfile_path_for_tool_stub(&stub)
                    .is_some_and(|(path, _)| same_file_path(&path, lockfile_path))
        });
        self.tool_stubs.len() != before
    }

    pub fn tools(&self) -> &BTreeMap<String, Vec<LockfileTool>> {
        &self.tools
    }

    /// The pin kept for `backend`'s package after its pinned entries were
    /// pruned; see [`record_dropped_package_pins`].
    pub(crate) fn package_pin(&self, backend: Option<&str>) -> Option<&PackageProvenance> {
        self.package_pins.get(backend?)
    }

    /// Keeps the pins `previous` had kept, and records those its entries held
    /// for packages that `self` still locks but no longer pins, as
    /// [`record_dropped_package_pins`] does.
    pub(crate) fn keep_package_pins_of(&mut self, previous: &Lockfile) {
        for (backend, pin) in &previous.package_pins {
            self.package_pins
                .entry(backend.clone())
                .or_insert_with(|| pin.clone());
        }
        // By package, not by tool key: a pinned alias can go while an
        // unpinned alias of the same package stays.
        let current = self.all_entries();
        record_dropped_package_pins(&mut self.package_pins, &previous.all_entries(), &current);
    }

    /// Every entry of every tool key.
    fn all_entries(&self) -> Vec<LockfileTool> {
        self.tools.values().flatten().cloned().collect()
    }

    /// The backends whose locked package is pinned to more than one
    /// repository, by its entries under every alias or by a recorded conflict,
    /// found in one pass over the entries.
    pub fn disagreeing_packages(&self) -> BTreeSet<String> {
        let mut repositories: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for tool in self.tools.values().flatten() {
            if let (Some(backend), Some(provenance)) = (&tool.backend, &tool.provenance) {
                repositories
                    .entry(backend)
                    .or_default()
                    .insert(&provenance.repository);
            }
        }
        for (backend, recorded) in &self.package_pin_conflicts {
            if let Some(pinned) = repositories.get_mut(backend.as_str()) {
                pinned.extend(recorded.iter().map(String::as_str));
            } else if self
                .tools
                .values()
                .flatten()
                .any(|tool| tool.backend.as_deref() == Some(backend.as_str()))
            {
                repositories.insert(backend, recorded.iter().map(String::as_str).collect());
            }
        }
        repositories
            .into_iter()
            .filter(|(_, repositories)| repositories.len() > 1)
            .map(|(backend, _)| backend.to_string())
            .collect()
    }

    /// The entries of `backend`'s package under every tool key. Aliases of one
    /// package share its repository pin, so a new release under any of them
    /// takes the pin the package's entries hold, wherever they are keyed.
    ///
    /// A recorded conflict (see [`Lockfile::package_pin_conflicts`]) comes
    /// back as one versionless entry per repository, so the pins disagree for
    /// every version without an entry of its own, as they did before.
    pub fn package_entries(&self, backend: Option<&str>) -> Option<Vec<LockfileTool>> {
        let backend = backend?;
        Some(
            self.tools
                .values()
                .flatten()
                .filter(|tool| tool.backend.as_deref() == Some(backend))
                .cloned()
                .chain(self.package_pin_conflict_entries(backend))
                .collect(),
        )
    }

    /// The versionless entries that stand for `backend`'s recorded conflict.
    /// They only answer which repositories the package is pinned to; nothing
    /// writes them or resolves a request to them.
    pub(crate) fn package_pin_conflict_entries(&self, backend: &str) -> Vec<LockfileTool> {
        self.package_pin_conflicts
            .get(backend)
            .into_iter()
            .flatten()
            .map(|repository| LockfileTool {
                version: String::new(),
                backend: Some(backend.to_string()),
                specifiers: BTreeSet::new(),
                options: BTreeMap::new(),
                platforms: BTreeMap::new(),
                aube: None,
                uv: None,
                provenance: Some(PackageProvenance {
                    repository: repository.clone(),
                }),
                unsupported_platforms: BTreeSet::new(),
            })
            .collect()
    }

    /// Records that `backend`'s package is pinned to each of `repositories`,
    /// which disagree, so a version without an entry of its own stays refused
    /// after `mise lock` replaces the entries that named them.
    pub(crate) fn record_package_pin_conflict(
        &mut self,
        backend: &str,
        repositories: BTreeSet<String>,
    ) {
        self.package_pin_conflicts
            .entry(backend.to_string())
            .or_default()
            .extend(repositories);
    }

    /// The recorded conflicts of packages the lockfile still locks.
    fn package_pin_conflicts_to_write(&self) -> BTreeMap<&str, &BTreeSet<String>> {
        self.package_pin_conflicts
            .iter()
            .filter(|(backend, repositories)| {
                repositories.len() > 1
                    && self
                        .tools
                        .values()
                        .flatten()
                        .any(|tool| tool.backend.as_deref() == Some(backend.as_str()))
            })
            .map(|(backend, repositories)| (backend.as_str(), repositories))
            .collect()
    }

    /// The kept pins still needed: those of a package that the lockfile locks
    /// and whose entries name no repository.
    fn package_pins_to_write(&self) -> BTreeMap<&str, &PackageProvenance> {
        self.package_pins
            .iter()
            .filter(|(backend, _)| {
                let mut package = self
                    .tools
                    .values()
                    .flatten()
                    .filter(|tool| tool.backend.as_deref() == Some(backend.as_str()))
                    .peekable();
                package.peek().is_some() && package.all(|tool| tool.provenance.is_none())
            })
            .map(|(backend, pin)| (backend.as_str(), pin))
            .collect()
    }

    /// Keep only tools matching configured short names or backend identifiers.
    /// Also removes conda packages that become unreferenced.
    pub fn retain_tools_by_short_or_backend(
        &mut self,
        keep_shorts: &BTreeSet<String>,
        keep_backends: &BTreeSet<String>,
    ) {
        let (keep_shorts, keep_backends) = (stored_form(keep_shorts), stored_form(keep_backends));
        let previous = self.all_entries();
        self.tools.retain(|short, versions| {
            Self::should_keep_tool(short, versions, &keep_shorts, &keep_backends)
        });
        let current = self.all_entries();
        record_dropped_package_pins(&mut self.package_pins, &previous, &current);
        self.cleanup_unreferenced_conda_packages();
    }

    /// Remove entries for a tool whose version is not in the given set.
    /// Used to prune stale version entries during filtered `mise lock <tool>` runs.
    pub fn retain_tool_versions(&mut self, short: &str, keep_versions: &BTreeSet<String>) {
        if let Some(key) = self.tool_key(short).cloned()
            && let Some(tools) = self.tools.get_mut(&key)
        {
            let previous = tools.clone();
            tools.retain(|t| keep_versions.contains(&t.version));
            record_dropped_package_pins(&mut self.package_pins, &previous, tools);
            if tools.is_empty() {
                self.tools.remove(&key);
            }
        }
        self.cleanup_unreferenced_conda_packages();
    }

    /// Return versions of a tool that would be removed by `retain_tool_versions`.
    pub fn stale_tool_versions(
        &self,
        short: &str,
        keep_versions: &BTreeSet<String>,
    ) -> Vec<String> {
        self.tools_for(short)
            .map(|tools| {
                tools
                    .iter()
                    .filter(|t| !keep_versions.contains(&t.version))
                    .map(|t| t.version.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Return tool keys that would be removed by `retain_tools_by_short_or_backend`.
    pub fn stale_tool_shorts(
        &self,
        keep_shorts: &BTreeSet<String>,
        keep_backends: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let (keep_shorts, keep_backends) = (stored_form(keep_shorts), stored_form(keep_backends));
        self.tools
            .iter()
            .filter_map(|(short, versions)| {
                (!Self::should_keep_tool(short, versions, &keep_shorts, &keep_backends))
                    .then_some(short.clone())
            })
            .collect()
    }

    fn should_keep_tool(
        short: &str,
        versions: &[LockfileTool],
        keep_shorts: &BTreeSet<String>,
        keep_backends: &BTreeSet<String>,
    ) -> bool {
        if short.starts_with("pypi:") || short.starts_with("pipx:") {
            return keep_shorts.contains(short);
        }
        keep_shorts.contains(short)
            || versions
                .iter()
                .filter_map(|v| v.backend.as_ref())
                .any(|backend| keep_backends.contains(backend))
    }

    /// Update or add platform info for a tool version
    /// Merges with existing info, preserving fields we don't have new values for
    pub fn set_platform_info(
        &mut self,
        short: &str,
        version: &str,
        backend: Option<&str>,
        options: &BTreeMap<String, String>,
        platform_key: &str,
        platform_info: PlatformInfo,
    ) {
        let merged =
            self.platform_info_to_write(short, version, options, platform_key, platform_info);
        self.put_platform_info(short, version, backend, options, platform_key, merged);
    }

    /// The record of `short@version` with `options` on `platform_key`, if
    /// the lockfile has one.
    pub(crate) fn platform_info(
        &self,
        short: &str,
        version: &str,
        options: &BTreeMap<String, String>,
        platform_key: &str,
    ) -> Option<&PlatformInfo> {
        self.tools_for(short)?
            .iter()
            .find(|t| t.version == version && &t.options == options)?
            .platforms
            .get(platform_key)
    }

    /// The record [`Self::set_platform_info`] writes for `platform_info`: it
    /// merged with the record the lockfile has, which keeps the fields
    /// `platform_info` has no value for (see [`merge_platform_info`]).
    pub(crate) fn platform_info_to_write(
        &self,
        short: &str,
        version: &str,
        options: &BTreeMap<String, String>,
        platform_key: &str,
        platform_info: PlatformInfo,
    ) -> PlatformInfo {
        match self.platform_info(short, version, options, platform_key) {
            Some(existing) => merge_platform_info(existing, platform_info),
            None => platform_info,
        }
    }

    /// [`Self::platform_info_to_write`] for a lockfile that does not get to
    /// name a place to download from ([`names_no_downloads`]): a record that
    /// changes keeps no URL that `platform_info` does not have, since the pins
    /// it keeps are checked by downloading. Also returns what was left out.
    pub(crate) fn resolved_platform_info_to_write(
        &self,
        short: &str,
        version: &str,
        options: &BTreeMap<String, String>,
        platform_key: &str,
        platform_info: PlatformInfo,
    ) -> (PlatformInfo, Vec<&'static str>) {
        let Some(existing) = self.platform_info(short, version, options, platform_key) else {
            return (platform_info, Vec::new());
        };
        let merged = merge_platform_info(existing, platform_info.clone());
        if existing.same_persisted_data(&merged) {
            return (merged, Vec::new());
        }
        let (existing, left_out) = without_unresolved_urls(existing, &platform_info);
        (merge_platform_info(&existing, platform_info), left_out)
    }

    /// Write `info`, the record [`Self::platform_info_to_write`] gave, as it is.
    pub(crate) fn put_platform_info(
        &mut self,
        short: &str,
        version: &str,
        backend: Option<&str>,
        options: &BTreeMap<String, String>,
        platform_key: &str,
        info: PlatformInfo,
    ) {
        let key = self
            .tool_key(short)
            .cloned()
            .unwrap_or_else(|| crate::toolset::install_state::state_short(short).into_owned());
        let package = self.package_entries(backend);
        let tools = self.tools.entry(key).or_default();
        // Platform option migration is handled while merging freshly resolved
        // entries. Writes here always target the exact resolved option variant.
        let idx = tools
            .iter()
            .position(|t| t.version == version && &t.options == options);
        if let Some(idx) = idx {
            let tool = &mut tools[idx];
            // Only insert non-empty platform info to avoid `"platforms.linux-x64" = {}`
            if !info.is_empty() {
                tool.unsupported_platforms.remove(platform_key);
                tool.platforms.insert(platform_key.to_string(), info);
            }
        } else {
            let mut platforms = BTreeMap::new();
            // Only insert non-empty platform info
            if !info.is_empty() {
                platforms.insert(platform_key.to_string(), info);
            }
            // The package's repository pin follows it into an entry for a version or
            // options not locked before, as `merge_tool_entries` does, so pruning the
            // old entries does not drop it. When the package's entries pin it to more
            // than one repository, no entry is written: an unpinned one would let the
            // version install unverified.
            let recorded = backend.and_then(|backend| self.package_pins.get(backend));
            let Some(provenance) = new_entry_provenance(
                package.as_deref().unwrap_or(tools),
                recorded,
                version,
                backend,
            ) else {
                return;
            };
            tools.push(LockfileTool {
                version: version.to_string(),
                backend: backend.map(|s| s.to_string()),
                specifiers: BTreeSet::new(),
                options: options.clone(),
                platforms,
                aube: None,
                uv: None,
                provenance,
                unsupported_platforms: BTreeSet::new(),
            });
        }

        // Do not remove this platform from sibling option variants. A monorepo
        // root lockfile can legitimately contain the same version and platform
        // for multiple requests with different options. Legacy migration is
        // handled by the consensus-based merge pass, where all contributing
        // requests are available.
    }

    /// Record that the backend has no build of `short@version` for
    /// `platform_key`, in the entry `set_platform_info` would write. A
    /// platform that already has an entry keeps it.
    pub fn set_unsupported_platform(
        &mut self,
        short: &str,
        version: &str,
        backend: Option<&str>,
        options: &BTreeMap<String, String>,
        platform_key: &str,
    ) {
        let key = self
            .tool_key(short)
            .cloned()
            .unwrap_or_else(|| crate::toolset::install_state::state_short(short).into_owned());
        let package = self.package_entries(backend);
        let tools = self.tools.entry(key).or_default();
        // Find the entry without merging into it: `set_platform_info` would
        // replace an existing platform's `conda_deps`.
        if let Some(tool) = tools
            .iter_mut()
            .find(|t| t.version == version && &t.options == options)
        {
            if !tool.platforms.contains_key(platform_key) {
                tool.unsupported_platforms.insert(platform_key.to_string());
            }
        } else {
            // A new entry takes the package's pin, as in `set_platform_info`.
            let recorded = backend.and_then(|backend| self.package_pins.get(backend));
            let Some(provenance) = new_entry_provenance(
                package.as_deref().unwrap_or(tools),
                recorded,
                version,
                backend,
            ) else {
                return;
            };
            tools.push(LockfileTool {
                version: version.to_string(),
                backend: backend.map(|s| s.to_string()),
                specifiers: BTreeSet::new(),
                options: options.clone(),
                platforms: BTreeMap::new(),
                aube: None,
                uv: None,
                provenance,
                unsupported_platforms: BTreeSet::from([platform_key.to_string()]),
            });
        }
    }

    /// Drops the embedded-aube dependency graph of `short@version` with `options` for
    /// `backend`, and of a legacy entry of that version and options with no backend.
    /// Other versions keep theirs, and so do variants with other options, such as one a
    /// task file safe mode skipped still pins.
    pub(crate) fn clear_aube_locks(
        &mut self,
        short: &str,
        version: &str,
        backend: &str,
        options: &BTreeMap<String, String>,
    ) {
        let Some(entries) = self.tools_for_mut(short) else {
            return;
        };
        entries
            .iter_mut()
            .filter(|entry| {
                entry.version == version
                    && &entry.options == options
                    && entry.backend.as_deref().is_none_or(|b| b == backend)
            })
            .for_each(|entry| entry.aube = None);
    }

    pub(crate) fn set_aube_lock(
        &mut self,
        short: &str,
        version: &str,
        backend: &str,
        options: &BTreeMap<String, String>,
        lock: GraphRef<AubeLock>,
    ) -> Result<()> {
        let entry = self
            .tools_for_mut(short)
            .and_then(|entries| {
                let index = entries
                    .iter()
                    .position(|entry| {
                        entry.version == version
                            && entry.backend.as_deref() == Some(backend)
                            && &entry.options == options
                    })
                    .or_else(|| {
                        entries.iter().position(|entry| {
                            entry.version == version
                                && entry.backend.is_none()
                                && &entry.options == options
                        })
                    })?;
                entries.get_mut(index)
            })
            .ok_or_else(|| err!("missing lockfile entry for {short}@{version}"))?;
        let mut lock = lock;
        if let Some(old) = &entry.aube {
            lock.keep_path_from(old);
        }
        entry.aube = Some(lock);
        Ok(())
    }

    pub(crate) fn set_uv_lock(
        &mut self,
        short: &str,
        version: &str,
        backend: &str,
        options: &BTreeMap<String, String>,
        lock: GraphRef<UvLock>,
    ) -> Result<()> {
        let entry = self
            .tools_for_mut(short)
            .and_then(|entries| {
                let index = entries
                    .iter()
                    .position(|entry| {
                        entry.version == version
                            && entry.backend.as_deref() == Some(backend)
                            && &entry.options == options
                    })
                    .or_else(|| {
                        entries.iter().position(|entry| {
                            entry.version == version
                                && entry.backend.is_none()
                                && &entry.options == options
                        })
                    })?;
                entries.get_mut(index)
            })
            .ok_or_else(|| err!("missing lockfile entry for {short}@{version}"))?;
        let mut lock = lock;
        if let Some(old) = &entry.uv {
            lock.keep_path_from(old);
        }
        entry.uv = Some(lock);
        Ok(())
    }

    fn record_entry_lockfile_versions(&mut self) {
        for (short, entries) in &self.tools {
            for entry in entries {
                self.entry_lockfile_versions
                    .entry(lockfile_entry_key(short, entry))
                    .or_insert(self.lockfile_version);
            }
        }
    }

    pub(crate) fn entry_lockfile_version(&self, short: &str, entry: &LockfileTool) -> u32 {
        self.entry_lockfile_versions
            .get(&lockfile_entry_key(short, entry))
            .copied()
            .or_else(|| {
                self.entry_lockfile_versions
                    .iter()
                    .find(|((key_short, version, backend, options), _)| {
                        *key_short == crate::toolset::install_state::state_short(short)
                            && version == &entry.version
                            && backend == &entry.backend
                            && options.is_empty()
                    })
                    .map(|(_, version)| *version)
            })
            .unwrap_or(self.lockfile_version)
    }

    /// Refuse to record a URL whose query string carries a credential, in a
    /// platform's `url`/`url_api` or in a lock option. The lockfile is meant to
    /// be committed, and a token in a query (`?token={{ env.TOKEN }}`) is
    /// rendered into the value before it gets here.
    fn ensure_no_credential_queries(&self) -> Result<()> {
        let refuse = |what: &str, field: &str, param: &str| {
            err!(
                "{what}: mise.lock does not record {field}, because the query string of its \
                 URL carries `{param}`, which looks like a credential. Send the credential \
                 with the tool's `headers` option or a netrc entry instead of the URL."
            )
        };
        // Every string an entry is written with: platform URLs, additional
        // artifacts, provenance, options.
        for (short, entries) in &self.tools {
            for entry in entries {
                let value = entry.clone().into_toml_value(true);
                if let Some((field, param)) = find_credential_query(&value, String::new()) {
                    return Err(refuse(
                        &format!("{short}@{}", entry.version),
                        &field,
                        &param,
                    ));
                }
            }
        }
        for (platform, packages) in &self.conda_packages {
            for (basename, info) in packages {
                if let Some(param) = credential_query_param(&info.url) {
                    return Err(refuse(
                        &format!("conda package {basename} on {platform}"),
                        "url",
                        &param,
                    ));
                }
            }
        }
        Ok(())
    }

    /// Save the lockfile to disk (public for mise lock command)
    pub fn write<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        self.save(path)
    }
}

/// The dotted path and parameter name of the first string in `value` with a
/// URL whose query carries a credential.
fn find_credential_query(value: &toml::Value, path: String) -> Option<(String, String)> {
    match value {
        toml::Value::String(s) => credential_query_param(s).map(|param| (path, param)),
        toml::Value::Array(values) => values
            .iter()
            .enumerate()
            .find_map(|(i, v)| find_credential_query(v, format!("{path}[{i}]"))),
        toml::Value::Table(table) => table.iter().find_map(|(key, v)| {
            let path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            find_credential_query(v, path)
        }),
        _ => None,
    }
}

/// Tool selectors or backends from config in the form a lockfile records them
/// in: without the credentials of a URL in them.
pub(crate) fn stored_form(selectors: &BTreeSet<String>) -> BTreeSet<String> {
    selectors
        .iter()
        .map(|s| crate::toolset::install_state::state_short(s).into_owned())
        .collect()
}

fn lockfile_entry_key(short: &str, entry: &LockfileTool) -> LockfileEntryKey {
    (
        crate::toolset::install_state::state_short(short).into_owned(),
        entry.version.clone(),
        entry.backend.clone(),
        entry.options.clone(),
    )
}

pub struct PreparedWrite {
    tmp: Option<tempfile::NamedTempFile>,
    target: PathBuf,
    source_symlink: Option<PathBuf>,
    sidecars: graph::SidecarWrites,
}

pub struct GraphCleanup(graph::SidecarWrites);
impl GraphCleanup {
    /// The transaction already committed. Failure to remove an obsolete
    /// graph must not tell callers that publication failed.
    pub fn prune_after_commit(self) {
        if let Err(err) = self.0.prune() {
            warn!(
                "lockfile committed but could not prune dependency graphs in {}: {err:#}",
                display_path(&self.0.root)
            );
        }
    }
    pub fn prune(self) -> Result<()> {
        self.0.prune()
    }
}
impl PreparedWrite {
    pub fn mutation_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.sidecars.files.iter().map(|(path, _)| path)
    }
    /// A migration may relocate graphs that were not in the initial set
    /// of staged writes. Save each destination before this write touches it.
    pub fn publish_in_transaction(
        self,
        rollback: &mut Vec<transaction::PreparedLockfileRollback>,
    ) -> Result<GraphCleanup> {
        let snapshots = self
            .mutation_paths()
            .map(|path| {
                if symlink_below(&self.sidecars.dir, path).is_some() {
                    bail!(
                        "refusing to snapshot a linked dependency graph at {}",
                        display_path(path)
                    );
                }
                let content = match fs::symlink_metadata(path) {
                    Ok(meta) if meta.is_file() => Some(fs::read(path)?),
                    Ok(_) => bail!(
                        "expected a regular dependency graph at {}",
                        display_path(path)
                    ),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                    Err(err) => return Err(err.into()),
                };
                Ok(transaction::LockfileSnapshot {
                    path: path.clone(),
                    content,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        rollback.extend(transaction::prepare_lockfile_rollback(&snapshots)?);
        self.publish_deferred()
    }

    pub fn publish_deferred(self) -> Result<GraphCleanup> {
        // Detect a deployment switch during preparation before publishing any
        // sidecars. This is a recheck, not a lock against external symlink edits.
        if let Some(path) = &self.source_symlink
            && (!path.is_symlink()
                || !fs::canonicalize(path).is_ok_and(|target| target == self.target))
        {
            bail!(
                "lockfile symlink {} changed during preparation; retry the command",
                display_path(path)
            );
        }
        self.sidecars.publish_files()?;
        if let Some(tmp) = self.tmp {
            persist_lockfile_tmp(tmp, &self.target)?;
        }
        invalidate_caches();
        Ok(GraphCleanup(self.sidecars))
    }
    pub(crate) fn publish(self) -> Result<()> {
        self.publish_deferred()?.prune()
    }
}

/// Determines the lockfile path for a given config file path
/// Returns (lockfile_path, is_local)
///
/// Lockfiles are placed alongside their config files:
/// - `mise.toml` -> `mise.lock`
/// - `.config/mise.toml` -> `.config/mise.lock`
/// - `.mise/config.toml` -> `.mise/mise.lock`
/// - `.mise/conf.d/foo.toml` -> `.mise/mise.lock` (conf.d files share parent's lockfile)
/// - `mise/conf.d/foo.toml` -> `mise/mise.lock`
/// - `mise/conf.d/foo/mise.toml` -> `mise/mise.lock` (so do conf.d folder fragments)
pub fn lockfile_path_for_config(
    config_path: &Path,
    monorepo_root: Option<&Path>,
) -> (PathBuf, bool) {
    // The global override files share the global lockfile. Their tools are resolved
    // from it, never from a project's mise.lock.
    if crate::config::is_override_config(config_path) {
        let dir = config_path.parent().unwrap_or(Path::new("."));
        return (dir.join("mise.lock"), false);
    }
    let is_local = is_local_config(config_path);
    let env = extract_env_from_config_path(config_path);
    let lockfile_name = match (&env, is_local) {
        (Some(e), true) => format!("mise.{e}.local.lock"),
        (Some(e), false) => format!("mise.{e}.lock"),
        (None, true) => "mise.local.lock".to_string(),
        (None, false) => "mise.lock".to_string(),
    };

    let parent = config_path.parent().unwrap_or(Path::new("."));
    let parent_name = parent
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();

    // For conf.d files, place lockfile at parent of conf.d so all conf.d files share one lockfile
    let owner = crate::config::conf_d::owner(config_path);
    let lockfile_dir = if let Some(owner) = owner.as_deref() {
        owner
    } else if parent_name == "conf.d" {
        parent.parent().unwrap_or(parent)
    } else if crate::config::is_conf_d_folder_file(config_path) {
        parent.parent().and_then(Path::parent).unwrap_or(parent)
    } else {
        parent
    };

    let monorepo_dir_holder;
    let lockfile_dir = if let Some(root) = monorepo_root
        && owner.as_deref().unwrap_or(config_path).starts_with(root)
        && lockfile_dir != crate::config::monorepo_lockfile_dir(root)
    {
        // Held in a local so the borrow outlives the match arm.
        monorepo_dir_holder = crate::config::monorepo_lockfile_dir(root);
        &monorepo_dir_holder
    } else {
        lockfile_dir
    };

    (lockfile_dir.join(lockfile_name), is_local)
}

/// Determines the lockfile path for a tool source.
///
/// Idiomatic version files are not config files themselves, so their lock entries
/// belong to the nearest active mise config root that contains the version file.
/// If multiple base configs share that root, the later entry in config_files wins
/// so colocated configs have a deterministic lockfile target, such as
/// .mise/config.toml mapping .dummy-version to .mise/mise.lock instead of mise.lock.
pub fn lockfile_path_for_tool_source(
    config: &Config,
    source: &ToolSource,
) -> Option<(PathBuf, bool)> {
    let monorepo_root = config.monorepo_lockfile_root();
    lockfile_path_for_tool_source_with_root(config, source, monorepo_root.as_deref())
}

fn lockfile_path_for_tool_source_with_root(
    config: &Config,
    source: &ToolSource,
    monorepo_root: Option<&Path>,
) -> Option<(PathBuf, bool)> {
    match source {
        ToolSource::MiseToml(path) | ToolSource::MiseTomlDaemon(path) => {
            Some(lockfile_path_for_config(path, monorepo_root))
        }
        // Opted out: the version file is the pin, so no lockfile holds one.
        ToolSource::IdiomaticVersionFile(_)
            if !Settings::get().lockfile_idiomatic_version_files =>
        {
            None
        }
        ToolSource::IdiomaticVersionFile(path) => {
            lockfile_path_for_version_file(config, path, monorepo_root)
        }
        // The current directory's monorepo root does not apply to a stub
        // that lives elsewhere; it derives its own.
        ToolSource::ToolStub(path) => lockfile_path_for_tool_stub(path),
        _ => None,
    }
}

/// The lockfile a version file's tools belong to, whether or not
/// `lockfile_idiomatic_version_files` lets them into it.
pub fn lockfile_path_for_version_file(
    config: &Config,
    path: &Path,
    monorepo_root: Option<&Path>,
) -> Option<(PathBuf, bool)> {
    let loaded = config
        .config_files
        .iter()
        .enumerate()
        .filter(|(_, (_, cf))| cf.source().is_mise_toml())
        .filter_map(|(idx, (config_path, cf))| {
            let root = cf.project_root().unwrap_or_else(|| cf.config_root());
            let is_base = !is_local_config(config_path)
                && extract_env_from_config_path(config_path).is_none();
            path.starts_with(&root).then(|| {
                (
                    root.components().count(),
                    is_base,
                    // Tie-break same-root base configs by config_files order.
                    idx,
                    lockfile_path_for_config(config_path, monorepo_root),
                )
            })
        })
        .max_by_key(|(root_depth, is_base, idx, _)| (*root_depth, *is_base, *idx));
    // From a monorepo root, a sub-project's mise.toml is not loaded, but its
    // lockfile still owns the version files beneath it.
    let unloaded = config.monorepo_root().and_then(|root| {
        let (config_path, depth) = unloaded_monorepo_config(path, &root)?;
        Some((depth, lockfile_path_for_config(&config_path, monorepo_root)))
    });
    match (loaded, unloaded) {
        (Some((depth, _, _, _)), Some((unloaded_depth, lockfile))) if unloaded_depth > depth => {
            Some(lockfile)
        }
        (Some((_, _, _, lockfile)), _) => Some(lockfile),
        (None, Some((_, lockfile))) => Some(lockfile),
        (None, None) => None,
    }
}

/// The nearest base mise.toml above `version_file` and below `monorepo_root`,
/// with the depth of its directory.
fn unloaded_monorepo_config(version_file: &Path, monorepo_root: &Path) -> Option<(PathBuf, usize)> {
    version_file
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != monorepo_root && dir.starts_with(monorepo_root))
        .find_map(|dir| {
            // The last one wins, as among loaded configs sharing a root.
            let config_path =
                crate::config::config_paths_in_dir(dir)
                    .into_iter()
                    .rfind(|path| {
                        path.extension().is_some_and(|ext| ext == "toml")
                            && !is_local_config(path)
                            && extract_env_from_config_path(path).is_none()
                            && !crate::config::config_file::is_config_ignored_via_setting(path)
                    })?;
            Some((config_path, dir.components().count()))
        })
}

/// The mise.lock a tool stub reads from: the lockfile of the nearest project
/// config above where the stub lives. Symlinks in the stub's path are resolved
/// first, so a stub linked onto PATH still finds its project's lockfile, and
/// the directory it is invoked from never matters. Local and environment
/// configs are skipped: a committed stub resolves the same way everywhere.
pub fn lockfile_path_for_tool_stub(stub: &Path) -> Option<(PathBuf, bool)> {
    let (config_path, monorepo_root) = tool_stub_config(stub)?;
    Some(lockfile_path_for_config(
        &config_path,
        monorepo_root.as_deref(),
    ))
}

/// The project config whose lockfile a tool stub reads from (see
/// [`lockfile_path_for_tool_stub`]), with its monorepo lockfile root.
pub fn tool_stub_config(stub: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let stub = resolve_tool_stub_path(stub)?;
    let monorepo_root = crate::config::monorepo_lockfile_root_from_dir(stub.parent()?);
    let dirs = file::all_dirs(stub.parent()?, &env::MISE_CEILING_PATHS).ok()?;
    dirs.iter().find_map(|dir| {
        crate::config::config_paths_in_dir(dir)
            .into_iter()
            .find(|path| {
                path.extension().is_some_and(|ext| ext == "toml")
                    && !is_local_config(path)
                    && extract_env_from_config_path(path).is_none()
                    && !crate::config::is_global_config(path)
                    && !crate::config::is_system_config(path)
                    // A config discovery ignores never loads, so it owns no lockfile: the
                    // stub's is the next one that loads.
                    && !crate::config::config_path_is_ignored(path, false)
            })
            .map(|config_path| (config_path, monorepo_root.clone()))
    })
}

/// The configs that must be trusted before a stub's lock data is written to the lockfile of
/// `config_path` (from [`tool_stub_config`]): every base config that writes that lockfile.
/// Those are `config_path`, the other base configs of its project (a `mise.toml` beside a
/// `.mise.toml`), and when it shares its monorepo root's lockfile, the root's base configs.
/// That holds for a stub at the root too, whose own config is one of them. A config that
/// discovery ignores (see [`crate::config::config_path_is_ignored`]) is not one of them: it
/// never loads, and the monorepo root is found without it.
pub fn tool_stub_lockfile_owners(config_path: &Path, monorepo_root: Option<&Path>) -> Vec<PathBuf> {
    let mut owners = vec![config_path.to_path_buf()];
    let (lockfile, _) = lockfile_path_for_config(config_path, monorepo_root);
    let project = crate::config::config_file::config_root::spelled_project(config_path);
    let mut dirs = vec![project.as_path()];
    dirs.extend(monorepo_root.filter(|root| *root != project));
    for dir in dirs {
        for path in crate::config::config_paths_in_dir(dir) {
            if !owners.contains(&path)
                && path.extension().is_some_and(|ext| ext == "toml")
                && !is_local_config(&path)
                && extract_env_from_config_path(&path).is_none()
                && !crate::config::is_global_config(&path)
                && !crate::config::is_system_config(&path)
                && !crate::config::config_path_is_ignored(&path, false)
                && lockfile_path_for_config(&path, monorepo_root).0 == lockfile
            {
                owners.push(path);
            }
        }
    }
    owners
}

fn resolve_tool_stub_path(stub: &Path) -> Option<PathBuf> {
    // The whole path, not only its last component: a stub reached through a
    // symlinked directory lives where that directory leads. Otherwise a
    // `tool-stubs` reference through a committed link such as
    // `proc -> /proc/self` would count as a stub of this project and be read.
    dunce::canonicalize(stub).ok()
}

/// The git checkout that holds the lockfile at `lockfile_path`, if any.
///
/// A config in a `mise/` or `.config/` directory covers the directory above
/// it, so `tool-stubs` references may climb out of the lockfile's directory
/// with `..`. When that directory is itself a checkout (a repository cloned
/// as `mise`), the directory above is not part of it, and a reference there
/// would name a file next to the checkout.
fn checkout_root(lockfile_path: &Path) -> Option<PathBuf> {
    let dir = dunce::canonicalize(lockfile_path.parent()?).ok()?;
    dir.ancestors()
        .find(|dir| crate::git::has_dot_git(dir))
        .map(Path::to_path_buf)
}

/// A tool stub registered in the lockfile at `lockfile_path` that Git's sparse
/// checkout left out, which unlike a deleted one is still in the project. The
/// path is relative to the checkout.
pub fn tool_stub_not_checked_out(lockfile_path: &Path) -> Option<PathBuf> {
    let lockfile = Lockfile::read(lockfile_path).ok()?;
    if lockfile.tool_stubs().is_empty() {
        return None;
    }
    let dir = dunce::canonicalize(lockfile_path.parent()?).ok()?;
    let lockfile_path = dir.join(lockfile_path.file_name()?);
    let missing = lockfile
        .tool_stubs()
        .iter()
        .map(|reference| tool_stub_path(&lockfile_path, reference))
        .filter(|stub| !skip_config_on_share(stub) && !stub.is_file())
        .collect_vec();
    if missing.is_empty() {
        return None;
    }
    let checkout = checkout_root(&lockfile_path)?;
    let skipped = crate::config::sparse_checkout_skipped_files(&checkout);
    missing.iter().find_map(|stub| {
        let stub = stub.absolutize().ok()?;
        let stub = stub.strip_prefix(&checkout).ok()?;
        skipped.iter().find(|file| *file == stub).cloned()
    })
}

/// A stub's path relative to its lockfile's directory, with `/` separators so
/// the reference is the same on every platform.
fn tool_stub_reference(lockfile_path: &Path, stub: &Path) -> Result<String> {
    let dir = lockfile_path.parent().unwrap_or(Path::new("."));
    let dir = fs::canonicalize(dir)?;
    let stub = resolve_off_share(stub)?;
    // A shared monorepo lockfile may sit beside the root config (`.config/`)
    // while a stub lives in a sibling project, so climb out with `..`.
    let common = dir
        .ancestors()
        .find(|ancestor| stub.starts_with(ancestor))
        .ok_or_else(|| {
            err!(
                "tool stub {} is outside the directory of {}",
                display_path(&stub),
                display_path(lockfile_path)
            )
        })?;
    let ups = dir.strip_prefix(common)?.components().map(|_| "..");
    let down = stub
        .strip_prefix(common)?
        .components()
        .map(|c| c.as_os_str().to_string_lossy());
    Ok(ups.map(std::borrow::Cow::Borrowed).chain(down).join("/"))
}

/// `path` resolved, but from the first link to a network share on as written when safe mode must
/// not contact the server.
fn resolve_off_share(path: &Path) -> Result<PathBuf> {
    if !config_is_on_share(path) {
        return Ok(fs::canonicalize(path)?);
    }
    let path = std::path::absolute(path)?;
    let dir = path
        .ancestors()
        .find(|dir| !config_is_on_share(dir))
        .ok_or_else(|| err!("{} is on a network share", display_path(&path)))?;
    Ok(fs::canonicalize(dir)?.join(path.strip_prefix(dir)?))
}

pub fn tool_stub_path(lockfile_path: &Path, reference: &str) -> PathBuf {
    let dir = lockfile_path.parent().unwrap_or(Path::new("."));
    reference
        .split('/')
        .fold(dir.to_path_buf(), |p, c| p.join(c))
}

/// Compare lockfile paths that may differ only by symlinked directories.
pub fn same_file_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let canonical_dir = |p: &Path| p.parent().and_then(|d| fs::canonicalize(d).ok());
    a.file_name() == b.file_name()
        && canonical_dir(a).is_some()
        && canonical_dir(a) == canonical_dir(b)
}

/// Whether `lockfile` is where global or system config keeps its lockfile.
/// Matched by where the file sits, not by what it resolves to: a project's
/// lockfile or config linked to the global one is still project content.
fn is_global_lockfile(lockfile: &Path) -> bool {
    crate::config::global_config_files()
        .iter()
        .chain(&crate::config::override_config_files())
        .chain(&crate::config::system_config_files())
        .any(|config| same_path_as_written(&lockfile_path_for_config(config, None).0, lockfile))
}

/// Whether `a` and `b` are the same path once made absolute, without following links.
/// [`same_file_path`] resolves the directories, so a project directory linked to the global
/// config directory would match the global lockfile.
fn same_path_as_written(a: &Path, b: &Path) -> bool {
    let as_written = |path: &Path| {
        path.absolutize()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|_| path.to_path_buf())
    };
    as_written(a) == as_written(b)
}

/// Whether the user vouches for the lockfile at `lockfile`: it is the global
/// or system lockfile, or a config in `config` that keeps its lock entries
/// there is trusted.
///
/// A lockfile comes with its project's working tree, and a `mise.toml` that
/// only lists plain tool versions loads without trust, so until the project
/// is trusted its lockfile is no more trusted than it is.
///
/// Safe mode keeps project content inert whether or not the project is
/// trusted (CI and an earlier `mise trust` both count as trust), so there only
/// a global or system config, and a checkout the user linked into one,
/// vouches for a lockfile.
pub(crate) fn lockfile_is_trusted(config: &Config, lockfile: &Path) -> bool {
    if is_global_lockfile(lockfile) {
        return true;
    }
    let safe = Settings::safe_mode();
    let monorepo_root = config.monorepo_lockfile_root();
    // A sub-project config that is not loaded, such as `app/mise.toml` from the
    // monorepo root, still owns its lockfile.
    let owned_by_unloaded_config = !safe
        && lockfile.parent().is_some_and(|dir| {
            [Some(dir), dir.parent()]
                .into_iter()
                .flatten()
                .flat_map(crate::config::config_paths_in_dir)
                .any(|path| {
                    path.extension().is_some_and(|ext| ext == "toml")
                        && !crate::config::is_project_link_to_global_config(&path)
                        && same_file_path(&lockfile_path_for_config(&path, None).0, lockfile)
                        && crate::config::config_file::is_path_trusted(&path)
                })
        });
    owned_by_unloaded_config
        || config.config_files.keys().any(|path| {
            // Global config is trusted without asking, so a project config
            // linked to it must not lend that trust to the project's lockfile.
            // A dotfiles checkout the user linked into their global config is
            // the other way round, and keeps its lockfile beside it. Global
            // config vouches for no other lockfile, such as a monorepo's
            // shared one when the file sits inside that monorepo.
            !crate::config::is_project_link_to_global_config(path)
            // A legacy monorepo lockfile still belongs to the config beside it.
            && [
                monorepo_root
                    .as_deref()
                    .filter(|_| !crate::config::is_global_config(path)),
                None,
            ]
                .into_iter()
                .any(|root| same_file_path(&lockfile_path_for_config(path, root).0, lockfile))
            && (!safe || crate::config::is_global_config(path))
            && crate::config::config_file::is_path_trusted(path)
        })
}

/// Whether refreshing the lock entry of `request` must send no request to a URL
/// that only the lockfile names. A project's lockfile vouches for nothing in
/// safe mode ([`lockfile_is_trusted`]), so there `mise lock` downloads from the
/// URLs the resolution gives. Only a tool that global or system config alone
/// declares is locked in a lockfile the operator keeps.
pub(crate) fn names_no_downloads(request: &ToolRequest) -> bool {
    Settings::safe_mode() && !request.is_global_config_tool()
}

/// Whether writing the lockfile symlink `link` may replace `target`, the
/// file it resolves to.
///
/// The link comes with the working tree, so in a checkout nobody trusted its
/// author would choose which of the user's files the lockfile replaces. A
/// link that stays in its own directory is followed regardless. One that
/// leaves it, as a dotfiles deployment does, is followed only for the global
/// or system lockfile, or for a trusted project outside safe mode, which
/// keeps project config inert whether or not it is trusted.
fn may_write_through_symlink(link: &Path, target: &Path) -> bool {
    if link
        .parent()
        .and_then(|dir| fs::canonicalize(dir).ok())
        .is_some_and(|dir| target.starts_with(dir))
    {
        return true;
    }
    owner_vouches_for_lockfile(link)
}

/// Whether the directory of `path` resolves to somewhere outside `project`, or cannot be
/// resolved.
fn leads_out_of(path: &Path, project: &Path) -> bool {
    let dir = path.parent().and_then(|dir| fs::canonicalize(dir).ok());
    let project = fs::canonicalize(project).ok();
    !matches!((dir, project), (Some(dir), Some(project)) if dir.starts_with(&project))
}

/// Whether `project`, which holds a link that the lockfile at `path` is reached through, vouches
/// for writing it wherever the link leads: the global or system lockfile, or a lockfile of
/// `project` when that project is trusted, outside safe mode.
///
/// Only the project that holds the link decides. Another trusted config whose lockfile resolves
/// to the same place does not vouch for this one.
fn project_vouches_for_linked_lockfile(path: &Path, project: &Path) -> bool {
    is_global_lockfile(path)
        || (!Settings::safe_mode() && crate::config::config_file::is_trusted(project))
}

/// Whether the config that owns the lockfile at `path` vouches for writing it wherever its
/// path leads: the global or system lockfile, or a trusted project's outside safe mode.
fn owner_vouches_for_lockfile(path: &Path) -> bool {
    is_global_lockfile(path)
        || Config::maybe_get().is_some_and(|config| {
            global_config_keeps_lockfile(&config, path)
                || (!Settings::safe_mode() && lockfile_is_trusted(&config, path))
        })
}

/// Whether a loaded global or system config keeps its lockfile at `path`, beside the file as
/// mise loaded it. A global config dir linked into a dotfiles checkout can load from the
/// checkout's own path, where [`is_global_lockfile`] does not match it. A project file linked to
/// global config is not that config, and a monorepo's shared lockfile is not beside it.
fn global_config_keeps_lockfile(config: &Config, path: &Path) -> bool {
    config.config_files.keys().any(|config_path| {
        crate::config::is_global_config(config_path)
            && !crate::config::is_project_link_to_global_config(config_path)
            && same_path_as_written(&lockfile_path_for_config(config_path, None).0, path)
    })
}

/// Checks if a config path is a "local" config (should go to mise.local.lock)
pub(crate) fn is_local_config(path: &Path) -> bool {
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    filename.contains(".local.")
}

/// [`environment_in_name`] of a config with a lockfile of its own for that environment. One
/// with a dot in the environment's name shares `mise.lock`.
pub(crate) fn extract_env_from_config_path(path: &Path) -> Option<String> {
    environment_in_name(path).filter(|env| !env.contains('.'))
}

/// Extracts environment name from config filename
/// e.g., "mise.test.toml" -> Some("test"), "mise.test.local.toml" -> Some("test"), "mise.toml" -> None
pub(crate) fn environment_in_name(path: &Path) -> Option<String> {
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();

    // Pattern matches:
    // - mise.{env}.toml -> captures env
    // - mise.{env}.local.toml -> captures env (env-specific local config)
    // - .mise.{env}.toml -> captures env
    // - config.{env}.toml -> captures env
    // Does NOT match (returns None):
    // - mise.toml, .mise.toml, config.toml (base configs)
    // - mise.local.toml (local without env - filtered by "local" check)
    //
    // Split by hand: every command reads this for each config file, and compiling a regex for
    // it cost more than the rest of finding the lockfiles.
    let stem = filename.strip_suffix(".toml")?;
    let stem = stem.strip_suffix(".local").unwrap_or(stem);
    let env = ["mise.", ".mise.", "config."]
        .iter()
        .find_map(|prefix| stem.strip_prefix(prefix))?;
    (!env.is_empty() && env != "local").then(|| env.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockfileUpdateMode {
    Normal,
    /// Like `Normal`, for `mise install`, which changes no tool.
    Install,
    AllowLocked,
}

impl LockfileUpdateMode {
    pub fn allow_locked(self) -> bool {
        matches!(self, Self::AllowLocked)
    }
}

pub fn migrate_monorepo_lockfiles(config: &Config, allow_format_upgrade: bool) -> Result<()> {
    migrate_monorepo_lockfiles_inner(config, allow_format_upgrade, None, None, None, false)?
        .finish()
}

/// The install's native plan publishes its own migrations. Leave mixed
/// files intact when no native writer selected them.
pub fn migrate_tool_lockfiles(config: &Config) -> Result<()> {
    migrate_monorepo_lockfiles_inner(config, false, None, None, None, true)?.finish()
}

pub fn monorepo_lockfile_migration_paths(config: &Config) -> Vec<(PathBuf, PathBuf)> {
    let Some(monorepo_root) = config.monorepo_lockfile_root() else {
        return Vec::new();
    };
    monorepo_legacy_lockfile_paths(config)
        .into_iter()
        .filter_map(|source| {
            // Safe mode and inactive environments cannot vouch for native
            // entries. Keep the entire source until its owners are loaded.
            let inactive = extract_env_from_config_path(&source.with_extension("toml"))
                .is_some_and(|name| !env::MISE_ENV_WITH_AUTO.contains(&name));
            if (Settings::safe_mode() || inactive)
                && lockfile_exists(&source)
                && Lockfile::read(&source).is_ok_and(|lock| !lock.native_packages.is_empty())
            {
                return None;
            }
            let filename = source.file_name()?;
            let target = crate::config::monorepo_lockfile_dir(&monorepo_root).join(filename);
            (source != target).then_some((source, target))
        })
        .collect()
}

/// Keep legacy lockfiles and their graphs readable until all targets and
/// the native package edit have been published successfully.
#[derive(Default)]
#[must_use]
pub struct MigrationCleanup {
    sources: Vec<(PathBuf, Option<PathBuf>, PathBuf)>,
    graphs: Vec<GraphCleanup>,
    migrated: usize,
}

impl MigrationCleanup {
    pub fn finish(self) -> Result<()> {
        let count = self.sources.len() + self.migrated;
        self.clean()?;
        if count > 0 {
            miseprintln!(
                "migrated {count} subproject lockfile(s) into the shared monorepo lockfile"
            );
        }
        Ok(())
    }

    /// Move sources out of discovery while target rollback is still possible.
    /// Renaming within the same directory preserves links and permissions.
    /// Leave sidecar pruning until after the final config edit succeeds.
    pub fn retire_sources(&self, edit: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut moved = Vec::new();
        let result = (|| {
            for (source, _, _) in &self.sources {
                if !source.is_file() {
                    bail!("expected migration source file at {}", display_path(source));
                }
                let backup = tempfile::tempdir_in(source.parent().unwrap_or(Path::new(".")))?;
                fs::rename(source, backup.path().join("lock"))?;
                moved.push((source, backup));
            }
            edit()
        })();
        if let Err(mut err) = result {
            for (source, backup) in moved.into_iter().rev() {
                if let Err(restore) = fs::rename(backup.path().join("lock"), source) {
                    err = err.wrap_err(format!(
                        "failed to restore {}: {restore}, original saved in {}",
                        display_path(source),
                        display_path(backup.keep())
                    ));
                }
            }
            return Err(err);
        }
        Ok(())
    }

    fn clean(self) -> Result<()> {
        for (source, sidecars, target) in self.sources {
            if let Err(err) = remove_migrated_sidecars(&source, sidecars.clone(), &target) {
                warn!(
                    "lockfile committed but could not remove obsolete dependency graphs at {}: {err:#}",
                    display_path(sidecars.as_deref().unwrap_or(&source))
                );
            }
        }
        for graph in self.graphs {
            graph.prune_after_commit();
        }
        Ok(())
    }
}

pub fn migrate_monorepo_lockfiles_already_locked(
    config: &Config,
    allow_format_upgrade: bool,
    migration_paths: &[(PathBuf, PathBuf)],
    generated_targets: Option<&BTreeSet<PathBuf>>,
    targets: &transaction::PublicationTargets,
    rollback: &mut Vec<transaction::PreparedLockfileRollback>,
) -> Result<MigrationCleanup> {
    migrate_monorepo_lockfiles_inner(
        config,
        allow_format_upgrade,
        Some((targets, rollback)),
        Some(migration_paths),
        generated_targets,
        false,
    )
}

fn migrate_monorepo_lockfiles_inner(
    config: &Config,
    allow_format_upgrade: bool,
    mut prelocked: Option<(
        &transaction::PublicationTargets,
        &mut Vec<transaction::PreparedLockfileRollback>,
    )>,
    migration_paths: Option<&[(PathBuf, PathBuf)]>,
    generated_targets: Option<&BTreeSet<PathBuf>>,
    preserve_native: bool,
) -> Result<MigrationCleanup> {
    if !Settings::get().lockfile_enabled() {
        return Ok(MigrationCleanup::default());
    }
    if config.monorepo_lockfile_root().is_none() {
        return Ok(MigrationCleanup::default());
    };
    let mut cleanup = MigrationCleanup::default();

    let discovered_paths;
    let migration_paths = match migration_paths {
        Some(paths) => paths,
        None => {
            discovered_paths = monorepo_lockfile_migration_paths(config);
            &discovered_paths
        }
    };
    for (source, target) in migration_paths {
        if !lockfile_exists(source) {
            continue;
        }
        if transaction::write_target(source)? == transaction::write_target(target)? {
            bail!(
                "cannot migrate {} onto the same file at {}",
                display_path(source),
                display_path(target)
            );
        }
        // Read before the source lockfile is removed.
        let source_sidecars = migrated_sidecar_dir(source);
        if generated_targets.is_some_and(|targets| targets.contains(target)) {
            cleanup
                .sources
                .push((source.clone(), source_sidecars, target.clone()));
            continue;
        }
        let mut migration_locks = Vec::new();
        let local_targets;
        let targets = if let Some((targets, _)) = &prelocked {
            *targets
        } else {
            local_targets = transaction::PublicationTargets::capture([source, target])?;
            for path in local_targets.lock_paths() {
                migration_locks.push(
                    crate::lock_file::LockFile::new(&path)
                        .with_callback(|l| debug!("waiting for lock on {}", display_path(l)))
                        .lock()?,
                );
            }
            local_targets.verify()?;
            &local_targets
        };
        let target_existed = target.exists();
        let subproject_lockfile = match Lockfile::read(source) {
            Ok(lockfile) => lockfile,
            Err(err) if is_not_found_report(&err) => continue,
            Err(err) => return Err(err),
        };
        if preserve_native && !subproject_lockfile.native_packages.is_empty() {
            continue;
        }
        let mut root_lockfile = Lockfile::read(target)?;
        if !target_existed {
            root_lockfile.lockfile_version = subproject_lockfile.lockfile_version;
        } else if root_lockfile.lockfile_version != subproject_lockfile.lockfile_version
            && allow_format_upgrade
        {
            // Keep the newer format so request bindings from either input remain
            // serialized if the subsequent rebuild fails. Entries imported from
            // version 0 remain reachable through the unbound-entry fallback.
            root_lockfile.lockfile_version = root_lockfile
                .lockfile_version
                .max(subproject_lockfile.lockfile_version);
        } else if root_lockfile.lockfile_version != subproject_lockfile.lockfile_version {
            bail!(
                "cannot merge lockfile version {} from {} into lockfile version {} at {}; run `mise lock --upgrade` at the monorepo root",
                subproject_lockfile.lockfile_version,
                display_path(source),
                root_lockfile.lockfile_version,
                display_path(target)
            );
        }
        // Stub references are relative to their lockfile, so rebase them.
        let stubs = live_tool_stub_paths(&subproject_lockfile, source);
        merge_legacy_lockfile(&mut root_lockfile, subproject_lockfile, source, config)?;
        for stub in stubs {
            root_lockfile.add_tool_stub(target, &stub)?;
        }
        if let Some(write) = targets.prepare_write(&root_lockfile, target)? {
            cleanup.graphs.push(match &mut prelocked {
                Some((_, rollback)) => write.publish_in_transaction(rollback)?,
                None => write.publish_deferred()?,
            });
        }
        cleanup
            .sources
            .push((source.clone(), source_sidecars, target.clone()));
        if prelocked.is_none() {
            // Nontransactional callers release these two locks each iteration.
            let count = cleanup.migrated + 1;
            cleanup.retire_sources(|| Ok(()))?;
            std::mem::take(&mut cleanup).clean()?;
            cleanup.migrated = count;
        }
    }
    Ok(cleanup)
}

/// Remove legacy graphs only after publication, retaining any dangling pointers.
/// `root` is the directory holding the source lockfile's graphs, from
/// [`migrated_sidecar_dir`]; `None` leaves them in place.
fn remove_migrated_sidecars(source: &Path, root: Option<PathBuf>, target: &Path) -> Result<()> {
    let Some(root) = root else {
        return Ok(());
    };
    let root = root.as_path();
    if graph::absolute(root) == graph::absolute(&recorded_sidecar_dir(target)) {
        return Ok(());
    }
    let published = Lockfile::read(target)?;
    let mut cleanup = graph::SidecarWrites::with_root(source, root.to_path_buf());
    // A legacy root reached through a symlink is not part of this project.
    if cleanup.root_is_linked() {
        return Ok(());
    }
    cleanup.reserve_neighbours(source);
    for entry in published.tools.values().flatten() {
        if let Some(graph) = &entry.uv {
            cleanup.reserve(graph);
        }
        if let Some(graph) = &entry.aube {
            cleanup.reserve(graph);
        }
    }
    // Only this lockfile's tool/version directories belong to this migration.
    // Local/environment roots are nested one level deeper and must survive.
    cleanup.collect_garbage();
    cleanup.prune()?;
    // Remove an empty legacy root, but retain roots containing sibling lockfiles.
    match fs::remove_dir(root) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn is_not_found_report(err: &Report) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|err| err.kind() == ErrorKind::NotFound)
}

fn monorepo_legacy_lockfile_paths(config: &Config) -> IndexSet<PathBuf> {
    let Some(cache_key) = config.monorepo_lockfile_discovery_key() else {
        return IndexSet::new();
    };
    cached_legacy_lockfile_paths(cache_key, || {
        discover_monorepo_legacy_lockfile_paths(config)
    })
}

fn cached_legacy_lockfile_paths(
    cache_key: LegacyLockfilePathsCacheKey,
    discover: impl FnOnce() -> IndexSet<PathBuf>,
) -> IndexSet<PathBuf> {
    let mut cache = LEGACY_LOCKFILE_PATHS_CACHE
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if let Some(paths) = cache.get(&cache_key) {
        return paths.clone();
    }
    let paths = discover();
    cache.insert(cache_key, paths.clone());
    paths
}

fn discover_monorepo_legacy_lockfile_paths(config: &Config) -> IndexSet<PathBuf> {
    let Some(monorepo_root) = config.monorepo_lockfile_root() else {
        return IndexSet::new();
    };
    let lockfile_dir = crate::config::monorepo_lockfile_dir(&monorepo_root);
    let mut source_lockfiles = IndexSet::new();
    // A root config in a subdirectory (`.config/mise.toml`) moves the shared
    // lockfile off the root; lockfiles previously shared at the root follow it.
    if lockfile_dir != monorepo_root {
        for source in lockfile_variant_paths_in_dir(&monorepo_root) {
            source_lockfiles.insert(source);
        }
    }

    let config_roots = match config.monorepo_config_root_dirs_for_lockfiles() {
        Ok(config_roots) => config_roots,
        Err(err) => {
            warn_once!(
                "[monorepo] lockfile = true is set, but [monorepo].config_roots could not be resolved: {err:#}; using root lockfiles without migration"
            );
            retain_sources_inside_monorepo(&mut source_lockfiles, &monorepo_root);
            return source_lockfiles;
        }
    };

    let mut inherited = IndexSet::new();
    for config_root in config_roots {
        if config_root == monorepo_root {
            continue;
        }
        for source in lockfile_variant_paths_in_dir(&config_root) {
            if source.parent() != Some(lockfile_dir.as_path()) {
                source_lockfiles.insert(source);
            }
        }
        for config_path in crate::config::config_paths_in_dir(&config_root) {
            if let Some(source) = legacy_lockfile_path_for_config(&config_path, &monorepo_root) {
                if source.parent() != Some(config_root.as_path()) {
                    inherited.extend(native_packages::inherited_local_paths(
                        config,
                        &config_path,
                        &monorepo_root,
                    ));
                }
                source_lockfiles.insert(source);
            }
        }
    }

    // Config subdirectories are not scanned for arbitrary lockfile variants.
    // Include only package locks actually created from an inherited overlay.
    retain_sources_inside_monorepo(&mut inherited, &monorepo_root);
    source_lockfiles.extend(inherited.into_iter().filter(|path| {
        path.is_file()
            && !path.is_symlink()
            && Lockfile::read(path).is_ok_and(|lock| !lock.native_packages.is_empty())
    }));
    retain_sources_inside_monorepo(&mut source_lockfiles, &monorepo_root);
    source_lockfiles
}

/// Migration reads, merges and deletes its sources, so keep only those that
/// resolve inside the monorepo, the same test `config_roots` pass. The roots
/// themselves are contained, but a directory below one, such as `mise` or
/// `.config/mise`, or the lockfile itself can be a symlink that leads out of
/// the checkout. Resolving one that leads to a network share would contact it,
/// so safe mode drops those first.
pub(crate) fn retain_sources_inside_monorepo(
    sources: &mut IndexSet<PathBuf>,
    monorepo_root: &Path,
) {
    let canonical_root = monorepo_root.canonicalize().ok();
    sources.retain(|source| {
        if skip_config_on_share(source) {
            return false;
        }
        // A source that is there is judged by the file it resolves to; one
        // that is not yet (or a dangling link) by its directory.
        let resolved = if fs::symlink_metadata(source).is_ok() {
            source.canonicalize().ok()
        } else {
            source.parent().and_then(|dir| dir.canonicalize().ok())
        };
        let contained = resolved
            .zip(canonical_root.as_ref())
            .is_some_and(|(path, root)| path.starts_with(root));
        if !contained {
            debug!(
                "skipping lockfile migration source outside the monorepo: {}",
                display_path(source)
            );
        }
        contained
    });
}

pub(crate) fn lockfile_variant_paths_in_dir(dir: &Path) -> Vec<PathBuf> {
    let mut paths = IndexSet::new();

    for path in crate::config::project_glob(dir, "mise*.lock").unwrap_or_default() {
        paths.insert(path);
    }
    for env_name in env::MISE_ENV.iter().chain(env::AUTO_ENV_NAMES.iter()) {
        paths.insert(dir.join(format!("mise.{env_name}.local.lock")));
        paths.insert(dir.join(format!("mise.{env_name}.lock")));
    }
    paths.insert(dir.join("mise.local.lock"));
    paths.insert(dir.join("mise.lock"));

    paths.into_iter().collect()
}

/// The legacy monorepo lockfile that reads for `config_path` also merge in.
pub(crate) fn legacy_lockfile_path(config: &Config, config_path: &Path) -> Option<PathBuf> {
    legacy_lockfile_path_for_config(config_path, &config.monorepo_lockfile_root()?)
}

fn legacy_lockfile_path_for_config(config_path: &Path, monorepo_root: &Path) -> Option<PathBuf> {
    if !config_path.starts_with(monorepo_root) {
        return None;
    }
    let (source, _) = lockfile_path_for_config(config_path, None);
    let target_dir = crate::config::monorepo_lockfile_dir(monorepo_root);
    if source.parent() != Some(target_dir.as_path()) {
        return Some(source);
    }
    // The root config's own lockfile is the target; when the target moved off
    // the root (`.config/`), the lockfile shared at the root is the legacy one.
    (target_dir != monorepo_root)
        .then(|| source.file_name().map(|name| monorepo_root.join(name)))
        .flatten()
}

/// The stubs a lockfile references that still exist, or that safe mode does not look at because
/// they lead to a network share, as paths.
fn live_tool_stub_paths(lockfile: &Lockfile, lockfile_path: &Path) -> Vec<PathBuf> {
    lockfile
        .tool_stubs()
        .iter()
        .map(|reference| tool_stub_path(lockfile_path, reference))
        .filter(|stub| skip_config_on_share(stub) || stub.is_file())
        .collect()
}

fn merge_legacy_lockfile_if_present(
    lockfile: &mut Arc<Lockfile>,
    lockfile_path: &Path,
    legacy_path: &Path,
    primary_exists: bool,
    trusted: &impl Fn(&Path) -> bool,
) -> Result<()> {
    match read_parsed_lockfile(legacy_path) {
        Ok(mut legacy) => {
            // A trusted shared lockfile must not lend its trust to the commits
            // a legacy one pins plugins to.
            if !legacy.bootstrap_plugins.is_empty() && !trusted(legacy_path) {
                Arc::make_mut(&mut legacy).bootstrap_plugins.clear();
            }
            // Stub references are relative to their lockfile, so rebase them.
            let stubs = live_tool_stub_paths(&legacy, legacy_path);
            // The parsed files are shared with the cache; only a lockfile
            // that is changed here is copied.
            if primary_exists {
                merge_lockfile_for_lookup(Arc::make_mut(lockfile), Arc::unwrap_or_clone(legacy));
            } else {
                *lockfile = legacy;
                Arc::make_mut(lockfile).tool_stubs.clear();
            }
            let lockfile = Arc::make_mut(lockfile);
            for stub in stubs {
                lockfile.add_tool_stub(lockfile_path, &stub)?;
            }
            Ok(())
        }
        Err(err) if is_not_found_report(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

fn merge_lockfile_for_lookup(root: &mut Lockfile, other: Lockfile) {
    // A mixed-format read must keep request bindings enabled. Version-0 entries
    // have no specifiers and remain available through the versioned lockfile's
    // unbound-entry fallback.
    root.record_entry_lockfile_versions();
    let mut other = other;
    other.record_entry_lockfile_versions();
    for (key, version) in &other.entry_lockfile_versions {
        root.entry_lockfile_versions
            .entry(key.clone())
            .or_insert(*version);
    }
    root.lockfile_version = root.lockfile_version.max(other.lockfile_version);
    merge_lockfile_preserving_root(root, other);
}

fn merge_legacy_lockfile(
    root: &mut Lockfile,
    mut legacy: Lockfile,
    source: &Path,
    config: &Config,
) -> Result<()> {
    // A trusted shared lock must not lend trust to a legacy project's
    // package sources. Leave both files intact until the owner is trusted.
    if !legacy.native_packages.is_empty()
        && !lockfile_is_trusted(config, source)
        && !(legacy.tools.is_empty()
            && legacy.conda_packages.is_empty()
            && legacy.package_pins.is_empty()
            && legacy.package_pin_conflicts.is_empty()
            && legacy.tool_stubs.is_empty()
            && legacy.skills.is_empty()
            && native_packages::trusted_inherited_local(
                config,
                config,
                source,
                &legacy.native_packages,
            ))
    {
        bail!(
            "cannot migrate native packages from untrusted lockfile {}",
            display_path(source)
        );
    }
    // Nor may it choose the commit a shared lock installs a plugin from.
    if !legacy.bootstrap_plugins.is_empty() && !lockfile_is_trusted(config, source) {
        bail!(
            "cannot migrate bootstrap plugins from untrusted lockfile {}",
            display_path(source)
        );
    }
    native_packages::merge_legacy(
        &mut root.native_packages,
        std::mem::take(&mut legacy.native_packages),
        source,
        config.monorepo_lockfile_root().as_deref(),
    )?;
    merge_lockfile_preserving_root(root, legacy);
    Ok(())
}

fn merge_lockfile_preserving_root(root: &mut Lockfile, other: Lockfile) {
    for (short, tools) in other.tools {
        let key = root
            .tool_key(&short)
            .cloned()
            .unwrap_or_else(|| crate::toolset::install_state::state_short(&short).into_owned());
        let root_tools = root.tools.entry(key).or_default();
        let mut keys: HashSet<(String, BTreeMap<String, String>)> = root_tools
            .iter()
            .map(|tool| (tool.version.clone(), tool.options.clone()))
            .collect();
        for tool in tools {
            let key = (tool.version.clone(), tool.options.clone());
            if let Some(existing) = root_tools.iter_mut().find(|existing| {
                existing.version == tool.version && existing.options == tool.options
            }) {
                existing.specifiers.extend(tool.specifiers);
                if existing.uv.is_none()
                    && existing.backend.is_some()
                    && existing.backend == tool.backend
                {
                    existing.uv = tool.uv;
                }
                if existing.aube.is_none()
                    && existing.backend.is_some()
                    && existing.backend == tool.backend
                {
                    existing.aube = tool.aube;
                }
                if existing.provenance.is_none()
                    && existing.backend.is_some()
                    && existing.backend == tool.backend
                {
                    existing.provenance = tool.provenance;
                }
            } else if keys.insert(key) {
                root_tools.push(tool);
            }
        }
    }

    skills::merge(&mut root.skills, other.skills);
    bootstrap_plugins::merge(&mut root.bootstrap_plugins, other.bootstrap_plugins);

    for (platform, packages) in other.conda_packages {
        let root_packages = root.conda_packages.entry(platform).or_default();
        for (basename, info) in packages {
            root_packages.entry(basename).or_insert(info);
        }
    }
    for (backend, pin) in other.package_pins {
        root.package_pins.entry(backend).or_insert(pin);
    }
    for (backend, repositories) in other.package_pin_conflicts {
        root.record_package_pin_conflict(&backend, repositories);
    }
}

/// Groups the resolved toolset plus this session's newly installed versions by
/// the config source that requested each of them.
///
/// Each new version must be attributed to its own request's source: one
/// command can install versions of the same backend requested by different
/// config files, and grouping them by backend attributed the whole group to
/// the first request's source, writing entries into the wrong lockfile.
fn tools_by_source_for_update(
    ts: &Toolset,
    new_versions: &[ToolVersion],
) -> HashMap<ToolSource, HashMap<String, Vec<ToolVersion>>> {
    // Collect tools by source (config file)
    let mut tools_by_source: HashMap<ToolSource, HashMap<String, Vec<ToolVersion>>> =
        HashMap::new();
    for (ba, tvl) in &ts.versions {
        for tv in &tvl.versions {
            if tv.is_deferred() {
                continue;
            }
            // An installed `latest` resolves to its install directory name;
            // lock the version that directory holds.
            let mut tv = tv.clone();
            tv.strip_install_path_identity();
            tools_by_source
                .entry(tv.request.source().clone())
                .or_default()
                .entry(ba.short.to_string())
                .or_default()
                .push(tv);
        }
    }

    // Add versions added within this session (from `mise use` or `mise up`),
    // replacing the resolved entry for the same request within that source.
    for new_tv in new_versions {
        let existing_versions = tools_by_source
            .entry(new_tv.request.source().clone())
            .or_default()
            .entry(new_tv.ba().short.to_string())
            .or_default();
        remove_replaced(existing_versions, new_tv);
        let mut new_tv = new_tv.clone();
        new_tv.strip_install_path_identity();
        existing_versions.push(new_tv);
    }

    for (source, short) in tools_left_alone(ts) {
        if let Some(tools) = tools_by_source.get_mut(&source) {
            tools.remove(&short);
        }
    }
    tools_by_source
}

/// Remove from `versions` what `new` was installed for. Projects of a monorepo can ask for
/// what one config file requests with options of their own, and each of those has an entry:
/// where one has the options of `new`, the others stay.
fn remove_replaced(versions: &mut Vec<ToolVersion>, new: &ToolVersion) {
    let same_request = |tv: &ToolVersion| {
        tv.ba() == new.ba()
            && tv.request.version() == new.request.version()
            && tv.request.source() == new.request.source()
    };
    let same_options = |tv: &ToolVersion| tv.request.options() == new.request.options();
    let has_same = versions
        .iter()
        .any(|tv| same_request(tv) && same_options(tv));
    versions.retain(|tv| !same_request(tv) || (has_same && !same_options(tv)));
}

/// The tools with a lazy request left unresolved, by source. Such a request has no
/// release to lock, and the merge replaces a tool's entries as a whole, so the
/// lockfile keeps what it has for the tool, including when another request for it
/// was installed.
fn tools_left_alone(ts: &Toolset) -> HashSet<(ToolSource, String)> {
    ts.versions
        .iter()
        .flat_map(|(ba, tvl)| {
            tvl.versions
                .iter()
                .filter(|tv| tv.is_deferred())
                .map(|tv| (tv.request.source().clone(), ba.short.to_string()))
        })
        .collect()
}

/// Whether every config that writes a lockfile is in a config root that sets
/// `tool_config.locked`, with roots looked up among `config_files`. Installs
/// leave such a lockfile alone, as they do in locked mode; `mise lock` and
/// `mise upgrade` still write it.
pub fn locked_by_tool_config(config_files: &ConfigMap, config_paths: &[PathBuf]) -> bool {
    !config_paths.is_empty()
        && config_paths
            .iter()
            .all(|path| crate::config::tool_config_locked_in(config_files, path))
}

/// The config files that write each lockfile.
fn config_paths_by_lockfile(config: &Config) -> HashMap<PathBuf, Vec<PathBuf>> {
    config_paths_by_lockfile_in(
        &config.config_files,
        config.monorepo_lockfile_root().as_deref(),
    )
}

fn config_paths_by_lockfile_in(
    config_files: &ConfigMap,
    monorepo_root: Option<&Path>,
) -> HashMap<PathBuf, Vec<PathBuf>> {
    let mut lockfile_configs: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for (config_path, cf) in config_files.iter().rev() {
        if !cf.source().is_mise_toml() {
            continue;
        }
        let (lockfile_path, _is_local) = lockfile_path_for_config(config_path, monorepo_root);
        lockfile_configs
            .entry(lockfile_path)
            .or_default()
            .push(config_path.clone());
    }
    lockfile_configs
}

/// The lockfiles that every writing config locks with `tool_config.locked`.
fn locked_lockfiles_in(config_files: &ConfigMap, monorepo_root: Option<&Path>) -> HashSet<PathBuf> {
    config_paths_by_lockfile_in(config_files, monorepo_root)
        .into_iter()
        .filter(|(_, configs)| locked_by_tool_config(config_files, configs))
        .map(|(lockfile_path, _)| lockfile_path)
        .collect()
}

/// The lockfiles an install in `mode` leaves alone because every config that
/// writes them is in a `tool_config.locked` root.
///
/// The configs loaded for the current directory leave out sibling monorepo
/// packages, which also write the shared root lockfile, so with a monorepo
/// lockfile the writers come from the monorepo union, as in `mise lock`.
pub(crate) async fn tool_config_locked_lockfiles(
    config: &Arc<Config>,
    mode: LockfileUpdateMode,
) -> HashSet<PathBuf> {
    // Without lockfiles, or in global locked mode, no lockfile pass runs, so
    // there is nothing to look up.
    let settings = Settings::get();
    if mode.allow_locked() || !settings.lockfile_enabled() || settings.locked {
        return HashSet::new();
    }
    let monorepo_root = config.monorepo_lockfile_root();
    let locked = locked_lockfiles_in(&config.config_files, monorepo_root.as_deref());
    let Some(root) = monorepo_root.filter(|_| !locked.is_empty()) else {
        return locked;
    };
    match config.monorepo_lockfile_union().await {
        Ok(union) => locked_lockfiles_in(&union.config_files, Some(&root)),
        Err(err) => {
            // Without the siblings, every writer that can be checked is
            // locked, so leave the shared lockfile alone.
            debug!("loading monorepo configs to check tool_config.locked: {err:#}");
            locked
        }
    }
}

pub(crate) async fn update_lockfiles(
    config: &Config,
    ts: &Toolset,
    new_versions: &[ToolVersion],
    mode: LockfileUpdateMode,
    tool_config_locked: &HashSet<PathBuf>,
) -> Result<bool> {
    if !Settings::get().lockfile_enabled() || (Settings::get().locked && !mode.allow_locked()) {
        return Ok(false);
    }

    let tools_by_source = tools_by_source_for_update(ts, new_versions);
    let left_alone = tools_left_alone(ts);

    // Group config files by target lockfile path
    let mut lockfile_configs = config_paths_by_lockfile(config);
    for source in tools_by_source.keys() {
        if let Some((lockfile_path, _)) = lockfile_path_for_tool_source(config, source) {
            lockfile_configs.entry(lockfile_path).or_default();
        }
    }

    debug!("updating {} lockfiles", lockfile_configs.len());

    // Process each lockfile, deferring provenance errors and the tools whose
    // locked download failed until all lockfiles are saved.
    let mut provenance_errors: Vec<String> = Vec::new();
    let mut login_errors: Vec<String> = Vec::new();
    let mut has_deferred_provenance = false;

    for (lockfile_path, configs) in lockfile_configs {
        if tool_config_locked.contains(&lockfile_path) {
            debug!(
                "not updating {}: tool_config.locked",
                display_path(&lockfile_path)
            );
            continue;
        }
        // When lockfiles are enabled implicitly, only maintain files the user has
        // already created. An explicit `lockfile = true` opts into project
        // lockfile creation too; global lockfiles remain explicit via the
        // `mise lock --global` command.
        if !lockfile_exists(&lockfile_path) {
            let source_maps_to_lockfile = |source: &ToolSource| {
                lockfile_path_for_tool_source(config, source)
                    .is_some_and(|(path, _)| path == lockfile_path)
            };
            let updates_project_lockfiles = new_versions.is_empty()
                || new_versions.iter().any(|tv| {
                    tv.request
                        .source()
                        .path()
                        .is_some_and(|path| !crate::config::is_global_config(path))
                });
            let has_tool_contribution = updates_project_lockfiles
                && tools_by_source
                    .iter()
                    .any(|(source, tools)| !tools.is_empty() && source_maps_to_lockfile(source));
            let create_project_lockfile = config.lockfile_creation_enabled()
                && configs
                    .iter()
                    .any(|path| !crate::config::is_global_config(path))
                && has_tool_contribution;
            if !create_project_lockfile {
                continue;
            }
        }
        let is_monorepo_root_lockfile = config.monorepo_lockfile_root().is_some_and(|root| {
            lockfile_path.parent() == Some(crate::config::monorepo_lockfile_dir(&root).as_path())
        });
        let guard = transaction::GuardedLockfile::lock(&lockfile_path, None)?;

        let mut existing_lockfile = guard.read()?;
        let superseded = superseded_tools(config, &tools_by_source, &lockfile_path);

        // Collect all tools from all contributing configs. This starts from the
        // resolved toolset, then overlays newly installed versions because a
        // fuzzy request may still resolve through the old lockfile entry until
        // this update is written.
        let mut tool_versions_by_short: HashMap<String, Vec<ToolVersion>> = HashMap::new();
        let mut contributing_sources = 0;

        for (source, tools) in &tools_by_source {
            let Some((source_lockfile, _)) = lockfile_path_for_tool_source(config, source) else {
                continue;
            };
            if source_lockfile == lockfile_path {
                contributing_sources += 1;
                for (short, versions) in tools {
                    if superseded.contains(&(source.clone(), short.clone())) {
                        continue;
                    }
                    tool_versions_by_short
                        .entry(short.clone())
                        .or_default()
                        .extend(versions.clone());
                }
            }
        }

        trace!(
            "updating lockfile {} from {} source(s)",
            display_path(&lockfile_path),
            contributing_sources
        );

        for new_version in new_versions {
            let tool = (
                new_version.request.source().clone(),
                new_version.short().to_string(),
            );
            if left_alone.contains(&tool) || superseded.contains(&tool) {
                continue;
            }
            if let Some((source_lockfile, _)) =
                lockfile_path_for_tool_source(config, new_version.request.source())
            {
                if source_lockfile != lockfile_path {
                    continue;
                }

                let versions = tool_versions_by_short
                    .entry(new_version.short().to_string())
                    .or_default();
                remove_replaced(versions, new_version);
                versions.push(new_version.clone());
            } else if let Some(key) = tool_versions_by_short
                .keys()
                .find(|short| short.as_str() == new_version.short())
                .cloned()
                && let Some(versions) = tool_versions_by_short.get_mut(&key)
            {
                if let Some((idx, request)) = versions
                    .iter()
                    .enumerate()
                    .exactly_one()
                    .ok()
                    .map(|(idx, tv)| (idx, tv.request.clone()))
                {
                    // Only propagate when the new install resolves the same
                    // version specifier as the config. `mise x node` (no
                    // version) is rewritten by `with_default_to_latest` to
                    // carry the config's version string, so it matches and
                    // updates the lockfile as expected. `mise x node@latest`
                    // with mise.toml `node = "24"` carries a "latest"
                    // specifier that doesn't match — that's an ad-hoc CLI
                    // override and pairing the "24" request with a 25.x
                    // install would produce a nonsensical lockfile entry.
                    if new_version.request.version() != request.version() {
                        trace!(
                            "skipping lockfile update for {}@{} in {}: CLI override does not match config request {}",
                            new_version.short(),
                            new_version.version,
                            display_path(&lockfile_path),
                            request.version(),
                        );
                        continue;
                    }
                    let mut new_version = new_version.clone();
                    new_version.request = request;
                    versions.remove(idx);
                    versions.push(new_version);
                } else {
                    trace!(
                        "skipping lockfile update for {}@{} in {}: ambiguous config entries",
                        new_version.short(),
                        new_version.version,
                        display_path(&lockfile_path)
                    );
                }
            }
        }

        let unrecorded = check_installed_locked_downloads(
            config,
            &mut tool_versions_by_short,
            &mut login_errors,
        )
        .await;

        let extra_bindings = extra_bindings::for_install(
            config,
            &configs,
            &lockfile_path,
            &existing_lockfile,
            &tool_versions_by_short,
        );
        let file_tasks = std::cell::LazyCell::new(|| config.may_have_file_tasks_for_lock(&configs));

        let tools_by_short: HashMap<String, Vec<LockfileTool>> = tool_versions_by_short
            .iter()
            .map(|(short, versions)| {
                Ok((
                    short.clone(),
                    versions
                        .iter()
                        .map(lockfile_tool_from_tool_version)
                        .collect::<Result<Vec<_>>>()?,
                ))
            })
            .collect::<Result<_>>()?;

        // Check for provenance regression before merging (which drops old version entries).
        // For github backend tools, error if the highest prior version had provenance but
        // the new version does not — this could indicate a supply chain attack.
        // Confirmed regressions are excluded from merge to preserve the old provenance entry.
        // Unverified upgrades (already-installed versions) instead preserve the prior
        // provenance entry as a baseline for the later auto-lock pass (see #11225).
        let ProvenanceRegressionCheck {
            regressing: regressing_tools,
            errors: regression_errors,
            deferred_baselines,
        } = check_provenance_regression(&existing_lockfile, &tools_by_short);
        has_deferred_provenance |= !deferred_baselines.is_empty();
        provenance_errors.extend(regression_errors);

        // Process each tool with deduplication, skipping regressing tools
        for (short, entries) in tools_by_short {
            if regressing_tools.contains(&short) {
                continue;
            }
            let versions = &tool_versions_by_short[&short];
            let bindings = extra_bindings::ProjectBindings::capture(&entries);
            // Normal monorepo installs load only the current config hierarchy,
            // not every sibling project. Consensus among those visible requests
            // is therefore not authoritative for the shared root lockfile. Fail
            // closed there and preserve legacy entries; ordinary lockfiles can
            // safely migrate when all requests for the file agree.
            let rekey_decisions = if is_monorepo_root_lockfile {
                RekeyDecisions::new()
            } else {
                build_rekey_decisions(versions, existing_lockfile.tools_for(&short))
            };
            let key = existing_lockfile
                .tool_key(&short)
                .cloned()
                .unwrap_or_else(|| short.clone());
            // Only the other keys' entries of a package this request locks,
            // borrowed: a pin is all the merge reads from them.
            let backends: HashSet<&str> = entries
                .iter()
                .filter_map(|entry| entry.backend.as_deref())
                .collect();
            let other_aliases = existing_lockfile
                .tools
                .iter()
                .filter(|(other, _)| **other != key)
                .flat_map(|(_, tools)| tools)
                .filter(|tool| {
                    tool.backend
                        .as_deref()
                        .is_some_and(|backend| backends.contains(backend))
                })
                .collect_vec();
            let conflict_entries = backends
                .iter()
                .flat_map(|backend| existing_lockfile.package_pin_conflict_entries(backend))
                .collect_vec();
            let other_aliases = other_aliases
                .into_iter()
                .chain(&conflict_entries)
                .collect_vec();
            let merged = merge_tool_entries(
                entries,
                existing_lockfile.tools_for(&short),
                &existing_lockfile.package_pins,
                &other_aliases,
                |version, platform| {
                    rekey_decisions
                        .get(&(version.to_string(), platform.to_key()))
                        .cloned()
                        .flatten()
                },
            );
            let (mut merged_tools, consumed_keys) = match merged {
                Ok(merged) => merged,
                Err(err) => {
                    // Pins that disagree leave a version with no entry no
                    // repository to verify against. Installing that version
                    // is refused, so keep the package's entries as they are
                    // rather than fail the update for every other tool.
                    warn!(
                        "not updating {short} in {}: {err:#}",
                        display_path(&lockfile_path)
                    );
                    continue;
                }
            };
            if is_monorepo_root_lockfile {
                preserve_absent_tool_entries(
                    &mut merged_tools,
                    existing_lockfile.tools_for(&short),
                    &consumed_keys,
                );
            } else if existing_lockfile.uses_request_bindings()
                && !unrecorded.contains_key(&short)
                && !*file_tasks
            {
                bindings.refresh(&mut merged_tools);
            }
            if let Some(specifiers) =
                extra_bindings.get(&*crate::toolset::install_state::state_short(&short))
            {
                preserve_extra_bindings(
                    &mut merged_tools,
                    existing_lockfile.tools_for(&short),
                    specifiers,
                );
            }
            // Keep the prior provenance-bearing entry alive for unverified upgrades so
            // the auto-lock pass can verify the new version and compare against it. The
            // merge above drops superseded versions; without this the baseline would be
            // gone before auto-lock runs, letting a genuine regression slip through. The
            // stale baseline self-heals on the next update once the new version is locked.
            reinsert_deferred_baselines(&mut merged_tools, &deferred_baselines, &short);
            if let Some(specifiers) = unrecorded.get(&short) {
                preserve_unrecorded_entries(
                    &mut merged_tools,
                    existing_lockfile.tools_for(&short),
                    specifiers,
                );
            }
            if let Some(previous) = existing_lockfile.tools_for(&short).cloned() {
                record_dropped_package_pins(
                    &mut existing_lockfile.package_pins,
                    &previous,
                    &merged_tools,
                );
            }
            existing_lockfile.tools.insert(
                crate::toolset::install_state::state_short(&short).into_owned(),
                merged_tools,
            );
            bindings.apply(&mut existing_lockfile, &short);
        }

        // Merge conda packages from new_versions into the lockfile. The entry that stays for a
        // superseded tool can refer to a package of the same name, so its record stays too.
        for tv in new_versions {
            let tool = (tv.request.source().clone(), tv.short().to_string());
            if superseded.contains(&tool) {
                continue;
            }
            for ((platform, basename), pkg_info) in &tv.conda_packages {
                existing_lockfile.set_conda_package(platform, basename, pkg_info.clone());
            }
        }

        // Clean up any conda packages that are no longer referenced by any tool
        existing_lockfile.cleanup_unreferenced_conda_packages();

        // Merge-mode auto-lock publishes new sidecars but never deletes old ones.
        if let Some(prepared) = guard.prepare_write(&existing_lockfile)? {
            let _cleanup = prepared.publish_deferred()?;
        }
    }

    // Return all provenance errors after all lockfiles have been saved
    provenance_errors.extend(login_errors);
    if !provenance_errors.is_empty() {
        return Err(err!("{}", provenance_errors.join("\n")));
    }

    Ok(has_deferred_provenance)
}

/// Find the prior lockfile entry a version would regress against by losing provenance.
///
/// Returns the highest prior github semver version that has verified provenance on
/// this platform when `version` is a semver upgrade over it and carries no provenance
/// itself. Returns `None` when there is no such baseline (not a github tool, the new
/// version already has provenance, no comparable prior version, or the new version is
/// not an upgrade). Shared by the regression check and error formatting so detection
/// logic lives in one place.
fn find_provenance_regression_baseline<'a>(
    existing_tools: Option<&'a [LockfileTool]>,
    version: &str,
    backend: &str,
    platform_key: &str,
    new_provenance: Option<&ProvenanceType>,
) -> Option<&'a LockfileTool> {
    if new_provenance.is_some() || !backend.starts_with("github:") {
        return None;
    }

    let tools = existing_tools?;
    let new_version = parse_provenance_version(version)?;

    // Find the highest prior github semver version with provenance on this platform.
    // Non-semver tags are opaque to mise, so do not guess whether they are upgrades.
    let (prior_version, prior) = tools
        .iter()
        .filter(|t| t.version != version)
        .filter(|t| t.backend.as_deref() == Some(backend))
        .filter(|t| {
            t.platforms
                .get(platform_key)
                .is_some_and(|pi| pi.provenance.is_some())
        })
        .filter_map(|t| Some((parse_provenance_version(&t.version)?, t)))
        .max_by(|(a, _), (b, _)| a.cmp(b))?;

    // Only flag upgrades — intentional downgrades are allowed
    if new_version <= prior_version {
        return None;
    }

    Some(prior)
}

/// Format the supply-chain regression error for a version that lost provenance
/// relative to `baseline`.
fn provenance_regression_message(
    short: &str,
    version: &str,
    platform_key: &str,
    baseline: &LockfileTool,
) -> String {
    let prov = baseline.platforms[platform_key]
        .provenance
        .as_ref()
        .expect("baseline entry must have provenance on this platform");
    format!(
        "{short}@{version} has no provenance verification on {platform_key}, \
         but {short}@{} had {prov}. This could indicate a supply chain \
         attack. Verify the release is authentic before proceeding.",
        baseline.version,
    )
}

/// Check if a single tool version is losing provenance relative to prior lockfile entries.
///
/// Returns an error message if a github backend tool upgrade loses provenance,
/// or None if the check passes. Used by `apply_lock_result` (the authoritative
/// lock-time pass that has already downloaded and verified the artifact).
fn check_single_tool_provenance(
    existing_tools: Option<&[LockfileTool]>,
    short: &str,
    version: &str,
    backend: &str,
    platform_key: &str,
    new_provenance: Option<&ProvenanceType>,
) -> Option<String> {
    let baseline = find_provenance_regression_baseline(
        existing_tools,
        version,
        backend,
        platform_key,
        new_provenance,
    )?;
    Some(provenance_regression_message(
        short,
        version,
        platform_key,
        baseline,
    ))
}

/// Check if a locked tool version is losing provenance while its artifact changes.
///
/// Returns an error message if `new` names other bytes than the entry already
/// locked for this version, backend, options and platform (a changed checksum,
/// whether or not the URL changed with it) and the provenance recorded for the
/// old bytes was not established for the new ones, or None if the check passes.
/// Merging never carries provenance across a checksum change, so without this a
/// re-uploaded release asset would be locked with weaker provenance silently, and
/// a later install would trust that entry. Used by `apply_lock_result`; complete
/// generation has the same ratchet in `generate::ensure_no_downgrade`.
fn check_replaced_artifact_provenance(
    existing_tools: Option<&[LockfileTool]>,
    short: &str,
    version: &str,
    backend: &str,
    options: &BTreeMap<String, String>,
    platform_key: &str,
    new: &PlatformInfo,
) -> Option<String> {
    let existing = existing_tools?
        .iter()
        .find(|tool| {
            tool.version == version
                && &tool.options == options
                && tool.backend.as_deref().is_none_or(|b| b == backend)
        })?
        .platforms
        .get(platform_key)?;
    // Mirrors `generate::ensure_no_downgrade`: a verified Packslip signer is the
    // replacement trust baseline for detected GitHub provenance.
    let packslip_signer_replaces_provenance =
        backend.starts_with("packslip:") && new.signer.is_some();
    let loses_provenance = |old_checksum: Option<&str>,
                            old_provenance: Option<&ProvenanceType>,
                            new_checksum: Option<&str>,
                            new_provenance: Option<&ProvenanceType>| {
        checksum_changed(old_checksum, new_checksum)
            && generate::provenance_is_downgrade(
                old_provenance,
                new_provenance,
                packslip_signer_replaces_provenance,
            )
    };
    let (url, prov) = if loses_provenance(
        existing.checksum.as_deref(),
        existing.provenance.as_ref(),
        new.checksum.as_deref(),
        new.provenance.as_ref(),
    ) {
        (existing.url.as_deref(), existing.provenance.as_ref()?)
    } else {
        // Additional artifacts are paired by position, as `merge_additional_artifacts` does.
        let (_, old) = new
            .additional_artifacts
            .iter()
            .zip(&existing.additional_artifacts)
            .find(|(new, old)| {
                loses_provenance(
                    old.checksum.as_deref(),
                    old.provenance.as_ref(),
                    new.checksum.as_deref(),
                    new.provenance.as_ref(),
                )
            })?;
        (Some(old.url.as_str()), old.provenance.as_ref()?)
    };
    Some(format!(
        "{short}@{version} no longer matches its locked checksum on {platform_key}{}, \
         and the new artifact has no {prov} provenance like the locked one. This could \
         indicate a supply chain attack. Verify the release is authentic before proceeding; \
         to accept the new artifact, remove the entry from mise.lock and lock again.",
        url.map(|url| format!(" ({url})")).unwrap_or_default(),
    ))
}

fn parse_provenance_version(version: &str) -> Option<nodejs_semver::Version> {
    nodejs_semver::Version::parse(strip_leading_v(version)).ok()
}

/// Outcome of the pre-merge provenance regression check.
#[derive(Default)]
struct ProvenanceRegressionCheck {
    /// Tools with a confirmed regression: exclude from merge to preserve the old
    /// provenance-verified entry, and fail the command with `errors`.
    regressing: HashSet<String>,
    /// Error messages for confirmed regressions.
    errors: Vec<String>,
    /// Prior provenance-bearing entries to preserve through the merge (keyed by
    /// tool short) for upgrades that could not be verified in this pass. Keeping
    /// the baseline lets the authoritative `auto_lock_new_versions` pass — which
    /// downloads and verifies the artifact — compare against it, since the merge
    /// otherwise drops superseded versions before auto-lock runs.
    deferred_baselines: HashMap<String, Vec<LockfileTool>>,
}

/// Make, for each version in `tool_versions_by_short`, the download a locked
/// install of an artifact its install fetched through a login the release gave
/// makes ([`check_locked_downloads`]). A version whose download fails is not
/// recorded: it is taken out, with its error in `errors`, and its request is
/// returned under its short, for [`preserve_unrecorded_entries`] to keep the
/// entry the lockfile has for it. Other versions of the tool are recorded as
/// usual; a tool with none left keeps its entries as they were.
async fn check_installed_locked_downloads(
    config: &Config,
    tool_versions_by_short: &mut HashMap<String, Vec<ToolVersion>>,
    errors: &mut Vec<String>,
) -> HashMap<String, BTreeSet<UnrecordedRequest>> {
    let mut unrecorded: HashMap<String, BTreeSet<UnrecordedRequest>> = HashMap::new();
    for (short, versions) in tool_versions_by_short.iter_mut() {
        let mut recorded = Vec::with_capacity(versions.len());
        for mut tv in std::mem::take(versions) {
            let (ba, version) = (tv.ba().clone(), tv.version.clone());
            let mut failed = false;
            for info in tv.lock_platforms.values_mut() {
                let check = check_locked_downloads(short, &version, info);
                if let Err(err) = crate::toolset::with_safe_mode_tool_scope(&ba, check).await {
                    errors.push(format!("{err:#}"));
                    failed = true;
                }
            }
            if failed {
                // The entry a locked install of the request takes from the
                // lockfile, found the way that install finds it.
                let locked = match ToolVersion::locked_entry_for_target(
                    config,
                    &tv.request,
                    &PlatformTarget::from_current(),
                )
                .await
                {
                    Ok(found) => found.map(|found| LockedEntry {
                        version: found.version,
                        backend: found.backend,
                        options: found.options,
                    }),
                    Err(err) => {
                        debug!(
                            "no locked entry for {short}@{}: {err:#}",
                            tv.request.version()
                        );
                        None
                    }
                };
                unrecorded
                    .entry(short.clone())
                    .or_default()
                    .insert(UnrecordedRequest {
                        specifier: tv.request.version(),
                        locked,
                    });
            } else {
                recorded.push(tv);
            }
        }
        *versions = recorded;
    }
    tool_versions_by_short.retain(|_, versions| !versions.is_empty());
    unrecorded
}

/// A request whose new version was not recorded
/// ([`check_installed_locked_downloads`]), with the entry a locked install of
/// it takes from the lockfile, if any.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct UnrecordedRequest {
    specifier: String,
    locked: Option<LockedEntry>,
}

/// The entry [`ToolVersion::locked_entry_for_target`] found, as the lockfile
/// tells its entries apart.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct LockedEntry {
    version: String,
    backend: Option<String>,
    options: BTreeMap<String, String>,
}

impl UnrecordedRequest {
    /// Whether `tool`, an entry of `existing`, is the one a locked install of
    /// this request takes ([`stored_entry_of`]).
    fn finds(&self, existing: &[LockfileTool], tool: &LockfileTool) -> bool {
        self.locked.as_ref().is_some_and(|found| {
            stored_entry_of(
                existing,
                &found.version,
                found.backend.as_deref(),
                &found.options,
            )
            .is_some_and(|stored| stored == tool)
        })
    }
}

/// Keep the entries of `existing_tools` that `unrecorded` requests found,
/// which the merge dropped as superseded: those bound to one of them, and the
/// one a locked install of each takes, as the lookup finds it (an entry
/// without specifiers, as in a lockfile from an earlier mise, by the version
/// an alias in the request means). A shared entry keeps only the unrecorded
/// requests; the others moved to the versions recorded now.
fn preserve_unrecorded_entries(
    merged_tools: &mut Vec<LockfileTool>,
    existing_tools: Option<&Vec<LockfileTool>>,
    unrecorded: &BTreeSet<UnrecordedRequest>,
) {
    let existing_tools = existing_tools.map(Vec::as_slice).unwrap_or_default();
    let specifiers: BTreeSet<&str> = unrecorded
        .iter()
        .map(|request| request.specifier.as_str())
        .collect();
    let bound = |tool: &LockfileTool| {
        tool.specifiers
            .iter()
            .any(|specifier| specifiers.contains(specifier.as_str()))
    };
    for existing_tool in existing_tools {
        let found = unrecorded
            .iter()
            .any(|request| request.finds(existing_tools, existing_tool));
        if !(bound(existing_tool) || found)
            || merged_tools.iter().any(|tool| {
                tool.version == existing_tool.version && tool.options == existing_tool.options
            })
        {
            continue;
        }
        let mut tool = existing_tool.clone();
        tool.specifiers
            .retain(|specifier| specifiers.contains(specifier.as_str()));
        merged_tools.push(tool);
    }
}

fn reinsert_deferred_baselines(
    merged_tools: &mut Vec<LockfileTool>,
    deferred_baselines: &HashMap<String, Vec<LockfileTool>>,
    short: &str,
) {
    let Some(baselines) = deferred_baselines.get(short) else {
        return;
    };
    for baseline in baselines {
        if !merged_tools
            .iter()
            .any(|tool| tool.version == baseline.version && tool.options == baseline.options)
        {
            merged_tools.push(baseline.clone());
        }
    }
}

/// Drop prior-version entries that survived the merge only as deferred provenance
/// baselines once the upgrade they guarded has cryptographically verified provenance
/// on `platform_key`.
///
/// `reinsert_deferred_baselines` keeps the prior provenance-bearing version alive when
/// an already-installed upgrade skipped its download, so the auto-lock pass can compare
/// the two. Once that pass records provenance for the new version the baseline has done
/// its job; leaving it behind ships a lockfile listing two versions of the tool until
/// some later command rewrites it. Only entries no request still resolves to are
/// removed, and only when they are exactly the baseline the verified version would have
/// been checked against. Detection-only provenance (for example an entry another
/// platform's `mise lock` populated for this one) does not count, and a baseline that
/// another requested entry (say a second option variant of the same version) is still
/// waiting on stays until that entry verifies too. Returns the pruned versions.
fn prune_verified_provenance_baselines(
    tools: &mut Vec<LockfileTool>,
    requested_versions: &BTreeSet<String>,
    platform_key: &str,
    task_bindings: Option<&HashSet<ExtraBinding>>,
) -> Vec<String> {
    let mut pruned = Vec::new();
    loop {
        let verified_here = |tool: &LockfileTool| {
            tool.platforms
                .get(platform_key)
                .is_some_and(|info| info.provenance.is_some())
        };
        // The baseline the deferred regression check for `tool` compares against, as
        // `check_provenance_regression` computes it for a not-yet-verified entry.
        let baseline_of = |tool: &LockfileTool| {
            find_provenance_regression_baseline(
                Some(tools.as_slice()),
                &tool.version,
                tool.backend.as_deref().unwrap_or(""),
                platform_key,
                None,
            )
            // A prior version may also be a live task pin. Keep that exact
            // row without treating it as another verified upgrade.
            .filter(|baseline| {
                !task_bindings.is_some_and(|bindings| {
                    bindings.iter().any(|(selector, options)| {
                        baseline.options == *options && baseline.specifiers.contains(selector)
                    })
                })
            })
            .map(|baseline| (baseline.version.clone(), baseline.options.clone()))
        };
        let requested = tools
            .iter()
            .filter(|tool| requested_versions.contains(&tool.version));
        let still_needed: HashSet<LockfileToolKey> = requested
            .clone()
            .filter(|tool| !verified_here(tool))
            .filter_map(baseline_of)
            .collect();
        let stale = requested
            .filter(|tool| verified_here(tool))
            .filter_map(baseline_of)
            .find(|key| !requested_versions.contains(&key.0) && !still_needed.contains(key));
        let Some((version, options)) = stale else {
            return pruned;
        };
        tools.retain(|tool| tool.version != version || tool.options != options);
        pruned.push(version);
    }
}

/// Check if any github backend tool is losing provenance when upgrading versions.
///
/// Only checks the current platform because new `LockfileTool` entries (from
/// `ToolVersionList`) only have `lock_platforms` populated for the platform where
/// installation ran. Checking other platforms would produce false positives.
///
/// A regression is only *confirmed* when the new version was actually downloaded and
/// resolved this session — signalled by a `url` on the current platform. When a user
/// "upgrades" to a version that is *already installed* on disk, mise skips the download
/// entirely, so no provenance is populated and the platform entry has no url. Its
/// missing provenance means "not checked", not "verified absent" — flagging it as a
/// regression is a false positive (#11225). For those, the prior provenance-bearing
/// entry is instead preserved as a baseline so the authoritative `auto_lock_new_versions`
/// pass can download, verify, and compare against it.
fn check_provenance_regression(
    existing_lockfile: &Lockfile,
    new_tools: &HashMap<String, Vec<LockfileTool>>,
) -> ProvenanceRegressionCheck {
    let current_platform = Platform::current().to_key();
    let mut result = ProvenanceRegressionCheck::default();

    for (short, new_entries) in new_tools {
        for new_entry in new_entries {
            let backend = new_entry.backend.as_deref().unwrap_or("");
            let platform_info = new_entry.platforms.get(&current_platform);
            let new_provenance = platform_info.and_then(|pi| pi.provenance.as_ref());

            let Some(baseline) = find_provenance_regression_baseline(
                existing_lockfile.tools_for(short).map(Vec::as_slice),
                &new_entry.version,
                backend,
                &current_platform,
                new_provenance,
            ) else {
                continue;
            };

            if platform_info.and_then(|pi| pi.url.as_ref()).is_some() {
                // Freshly downloaded and verified: the new version genuinely lacks
                // provenance the prior version had — a confirmed regression.
                result.regressing.insert(short.clone());
                result.errors.push(provenance_regression_message(
                    short,
                    &new_entry.version,
                    &current_platform,
                    baseline,
                ));
            } else {
                // Not downloaded this session (already installed on disk): unverified.
                // Preserve the baseline so auto-lock can make the authoritative call.
                result
                    .deferred_baselines
                    .entry(short.clone())
                    .or_default()
                    .push(baseline.clone());
            }
        }
    }
    result
}

/// Snapshot the platform keys present in each lockfile that the upcoming install run
/// will touch. Must be called BEFORE `update_lockfiles` writes any current-platform
/// entries — the snapshot is what lets `auto_lock_new_versions` tell a user-curated
/// lockfile (existing entries are authoritative) apart from a fresh one whose only
/// current-platform entry was just added by this install.
pub(crate) fn snapshot_pre_install_platforms(
    config: &Config,
    ts: &Toolset,
    new_versions: &[ToolVersion],
) -> HashMap<PathBuf, BTreeSet<String>> {
    let mut result: HashMap<PathBuf, BTreeSet<String>> = HashMap::new();
    for tv in ts
        .versions
        .values()
        .flat_map(|tvl| tvl.versions.iter())
        .chain(new_versions.iter())
    {
        let Some((lockfile_path, _)) = lockfile_path_for_tool_source(config, tv.request.source())
        else {
            continue;
        };
        if result.contains_key(&lockfile_path) {
            continue;
        }
        let keys = if lockfile_exists(&lockfile_path) {
            Lockfile::read(&lockfile_path)
                .map(|lf| lf.all_platform_keys())
                .unwrap_or_default()
        } else {
            BTreeSet::new()
        };
        result.insert(lockfile_path, keys);
    }
    result
}

fn tool_version_matches_lockfile_target<F>(
    lockfile: &Lockfile,
    tv: &ToolVersion,
    target_platforms: &[Platform],
    predicate: F,
) -> Result<bool>
where
    F: Fn(&[LockfileTool], &str, &str, &BTreeMap<String, String>) -> bool,
{
    let Some(tools) = lockfile.tools_for(tv.short()) else {
        return Ok(false);
    };
    // The toolset passed to auto-locking can still contain the version that was
    // active before an upgrade. If that version has already been pruned from the
    // lockfile, it is stale and must not be resolved back into the file.
    if !tools.iter().any(|tool| tool.version == tv.version) {
        return Ok(false);
    }
    let backend = tv.request.backend()?;

    for platform in target_platforms {
        if !tv.request.is_os_supported_on(platform) {
            continue;
        }
        for variant in backend.platform_variants_for(tv, platform) {
            let target = PlatformTarget::new(variant.clone());
            let options = backend.locked_options(&tv.request, &target)?;
            let platform_key = variant.to_key();
            if predicate(tools, &tv.version, &platform_key, &options) {
                return Ok(true);
            }
        }
    }

    Ok(false)
}

fn tool_version_needs_auto_lock(
    lockfile: &Lockfile,
    tv: &ToolVersion,
    target_platforms: &[Platform],
) -> Result<bool> {
    tool_version_matches_lockfile_target(
        lockfile,
        tv,
        target_platforms,
        lockfile_target_needs_auto_lock,
    )
}

fn lockfile_target_needs_auto_lock(
    tools: &[LockfileTool],
    version: &str,
    platform_key: &str,
    options: &BTreeMap<String, String>,
) -> bool {
    let Some(tool) = tools
        .iter()
        .find(|tool| tool.version == version && &tool.options == options)
    else {
        return true;
    };
    let Some(info) = tool.platforms.get(platform_key) else {
        // `mise lock` found no build of this version for the platform, so
        // resolving it again on every install would only repeat the warning.
        return !tool.unsupported_platforms.contains(platform_key);
    };
    if info.checksum.is_none() || info.url.is_none() {
        return true;
    }

    // A complete-looking same-version row can still be an unresolved deferred
    // provenance upgrade. Force resolution while a verified prior baseline exists.
    find_provenance_regression_baseline(
        Some(tools),
        version,
        tool.backend.as_deref().unwrap_or(""),
        platform_key,
        info.provenance.as_ref(),
    )
    .is_some()
}

fn lockfile_target_has_deferred_provenance(
    tools: &[LockfileTool],
    version: &str,
    platform_key: &str,
    options: &BTreeMap<String, String>,
) -> bool {
    let Some(tool) = tools
        .iter()
        .find(|tool| tool.version == version && &tool.options == options)
    else {
        return false;
    };
    let provenance = tool
        .platforms
        .get(platform_key)
        .and_then(|info| info.provenance.as_ref());
    find_provenance_regression_baseline(
        Some(tools),
        version,
        tool.backend.as_deref().unwrap_or(""),
        platform_key,
        provenance,
    )
    .is_some()
}

fn tool_version_needs_deferred_provenance_retry(
    lockfile: &Lockfile,
    tv: &ToolVersion,
    target_platforms: &[Platform],
) -> Result<bool> {
    tool_version_matches_lockfile_target(
        lockfile,
        tv,
        target_platforms,
        lockfile_target_has_deferred_provenance,
    )
}

/// The platforms recorded as `keys` that mise can still lock.
fn parse_platform_keys<'a>(keys: impl IntoIterator<Item = &'a String>) -> BTreeSet<Platform> {
    keys.into_iter()
        .filter_map(|key| Platform::parse(key).ok())
        .filter(|platform| platform.validate().is_ok())
        .collect()
}

/// The platforms `lockfile_platforms` selects for `lockfile_path`, or `None` when it is unset.
///
/// A list that comes only from global or system config adds to the platforms a project
/// lockfile already records (`existing_keys`) instead of replacing them: the lockfile is
/// shared, so one user's preference must not drop another platform's entries.
fn configured_target_platforms(
    lockfile_path: &Path,
    existing_keys: &BTreeSet<String>,
) -> Result<Option<BTreeSet<Platform>>> {
    let Some(configured) = Settings::get().lockfile_platforms()? else {
        return Ok(None);
    };
    let mut platforms: BTreeSet<Platform> = configured.into_iter().collect();
    // A linked global config dir can name its lockfile by the checkout's path.
    let is_global = is_global_lockfile(lockfile_path)
        || Config::maybe_get()
            .is_some_and(|config| global_config_keeps_lockfile(&config, lockfile_path));
    if !is_global && Settings::lockfile_platforms_from_global_config_only()? {
        platforms.extend(parse_platform_keys(existing_keys));
    }
    Ok(Some(platforms))
}

/// The platforms a new lockfile gets when nothing narrows them, and what
/// `mise lock --platform common` names: the common set plus the current platform.
pub fn default_platforms() -> BTreeSet<Platform> {
    let mut platforms: BTreeSet<Platform> = Platform::common_platforms().into_iter().collect();
    platforms.insert(Platform::current());
    platforms
}

/// Determine target platforms for auto-lock from the pre-install lockfile snapshot.
///
/// If the lockfile had platform entries before this install run, those are authoritative
/// (plus the current platform). Otherwise — the lockfile was fresh — fall back to the
/// common platform set so a brand-new lockfile gets cross-platform-populated. The
/// `lockfile_platforms` setting overrides both paths (see [`configured_target_platforms`]).
fn determine_target_platforms_from_lockfile(
    lockfile_path: &Path,
    pre_install_keys: &BTreeSet<String>,
) -> Result<Vec<Platform>> {
    let mut platforms = match configured_target_platforms(lockfile_path, pre_install_keys)? {
        Some(configured) => configured,
        None => parse_platform_keys(pre_install_keys),
    };
    if platforms.is_empty() {
        // Fresh lockfile (or no parseable keys) — populate common defaults.
        platforms = default_platforms();
    }
    platforms.insert(Platform::current());
    Ok(platforms.into_iter().collect())
}

/// Determine target platforms from an existing lockfile for explicit `mise lock` calls.
/// If the lockfile already has platform entries, only those are targeted.
/// Otherwise, falls back to all common platforms + current platform.
pub fn determine_existing_platforms(lockfile_path: &Path) -> Result<Vec<Platform>> {
    let existing_keys = Lockfile::read(lockfile_path)
        .map(|lockfile| lockfile.all_platform_keys())
        .unwrap_or_default();
    // If lockfile_platforms setting is configured, it decides the set
    if let Some(mut platforms) = configured_target_platforms(lockfile_path, &existing_keys)? {
        platforms.insert(Platform::current());
        return Ok(platforms.into_iter().collect());
    }

    let platforms = parse_platform_keys(&existing_keys);
    if !platforms.is_empty() {
        return Ok(platforms.into_iter().collect());
    }
    // No lockfile, no platforms yet, or no valid platform keys — use common defaults
    Ok(default_platforms().into_iter().collect())
}

/// After installing new tool versions, resolve checksums/URLs for all common platforms
/// so the lockfile is complete and doesn't change when other developers on different
/// platforms run `mise install`. When no versions were installed, retry only deferred
/// provenance verification left incomplete by an earlier auto-lock failure.
pub(crate) async fn auto_lock_new_versions(
    config: &Config,
    ts: &Toolset,
    new_versions: &[ToolVersion],
    pre_install_platforms: &HashMap<PathBuf, BTreeSet<String>>,
    mode: LockfileUpdateMode,
    tool_config_locked: &HashSet<PathBuf>,
) -> Result<()> {
    if !Settings::get().lockfile_enabled() || (Settings::get().locked && !mode.allow_locked()) {
        return Ok(());
    }

    let settings = Settings::get();
    let jobs = crate::jobs::normalize(settings.jobs);
    let deferred_retry_only = new_versions.is_empty();
    let mut all_provenance_errors: Vec<String> = Vec::new();

    // Project and installed versions. Task selectors are matched against the
    // current lockfile under the writer guard before pruning baselines.
    let mut requested_versions_by_lockfile: HashMap<PathBuf, HashMap<String, BTreeSet<String>>> =
        HashMap::new();
    let tools_by_source = tools_by_source_for_update(ts, new_versions);
    for (source, tools) in &tools_by_source {
        let Some((lockfile_path, _)) = lockfile_path_for_tool_source(config, source) else {
            continue;
        };
        let requested = requested_versions_by_lockfile
            .entry(lockfile_path)
            .or_default();
        for (short, versions) in tools {
            requested
                .entry(crate::toolset::install_state::state_short(short).into_owned())
                .or_default()
                .extend(versions.iter().map(|tv| tv.version.clone()));
        }
    }

    let empty_keys: BTreeSet<String> = BTreeSet::new();
    let mut candidate_versions_by_lockfile: HashMap<PathBuf, Vec<ToolVersion>> = HashMap::new();
    let mut seen_candidates: HashMap<PathBuf, HashSet<(String, String, String, ToolSource)>> =
        HashMap::new();
    for tv in ts
        .versions
        .values()
        .flat_map(|tvl| tvl.versions.iter())
        .chain(new_versions.iter())
    {
        let Ok(backend) = tv.request.backend() else {
            continue;
        };
        if !backend.supports_lockfile_url() {
            continue;
        }
        if let Some((lockfile_path, _)) = lockfile_path_for_tool_source(config, tv.request.source())
        {
            let candidate_key = (
                tv.ba().short.clone(),
                tv.version.clone(),
                tv.request.version().to_string(),
                tv.request.source().clone(),
            );
            if seen_candidates
                .entry(lockfile_path.clone())
                .or_default()
                .insert(candidate_key)
            {
                candidate_versions_by_lockfile
                    .entry(lockfile_path)
                    .or_default()
                    .push(tv.clone());
            }
        }
    }

    let writers = config_paths_by_lockfile(config);
    for (lockfile_path, versions) in candidate_versions_by_lockfile {
        // Only update existing lockfiles (consistent with update_lockfiles)
        if !lockfile_exists(&lockfile_path) || tool_config_locked.contains(&lockfile_path) {
            continue;
        }

        let guard = transaction::GuardedLockfile::lock(&lockfile_path, None)?;
        let mut lockfile = guard.read()?;

        let existing_keys;
        let pre_install_keys = if deferred_retry_only {
            existing_keys = lockfile.all_platform_keys();
            &existing_keys
        } else {
            pre_install_platforms
                .get(&lockfile_path)
                .unwrap_or(&empty_keys)
        };
        let target_platforms =
            determine_target_platforms_from_lockfile(&lockfile_path, pre_install_keys)?;

        let superseded = superseded_tools(config, &tools_by_source, &lockfile_path);
        let versions: Vec<_> = versions
            .into_iter()
            .filter(|tv| {
                !superseded.contains(&(tv.request.source().clone(), tv.ba().short.to_string()))
            })
            .filter(|tv| {
                let needs_auto_lock = if deferred_retry_only {
                    tool_version_needs_deferred_provenance_retry(&lockfile, tv, &target_platforms)
                } else {
                    tool_version_needs_auto_lock(&lockfile, tv, &target_platforms)
                };
                needs_auto_lock.unwrap_or_else(|err| {
                    debug!(
                        "auto-lock candidate check failed for {}@{} in {}: {}",
                        tv.short(),
                        tv.version,
                        display_path(&lockfile_path),
                        err
                    );
                    false
                })
            })
            .collect();
        if versions.is_empty() {
            continue;
        }

        let semaphore = Arc::new(Semaphore::new(jobs));
        let mut jset: JoinSet<(crate::toolset::ToolRequest, LockResolutionResult)> = JoinSet::new();

        for tv in &versions {
            let ba = tv.ba().clone();
            let backend = crate::backend::get(&ba);

            for platform in &target_platforms {
                if !tv.request.is_os_supported_on(platform) {
                    continue;
                }
                // Expand platform variants from the backend
                let variants = if let Some(ref backend) = backend {
                    backend.platform_variants_for(tv, platform)
                } else {
                    vec![platform.clone()]
                };

                for variant in variants {
                    let platform_key = variant.to_key();
                    let target = PlatformTarget::new(variant.clone());

                    // Skip complete targets unless a prior provenance-bearing version
                    // means this target still needs authoritative verification.
                    if let Some(ref backend) = backend
                        && let Ok(options) = backend.locked_options(&tv.request, &target)
                        && let Some(tools) = lockfile.tools_for(&ba.short)
                        && !lockfile_target_needs_auto_lock(
                            tools,
                            &tv.version,
                            &platform_key,
                            &options,
                        )
                    {
                        continue;
                    }

                    let semaphore = semaphore.clone();
                    let ba = ba.clone();
                    let tv = (*tv).clone();
                    let backend = backend.clone();

                    jset.spawn(async move {
                        let _permit = semaphore.acquire().await;
                        let request = tv.request.clone();
                        (
                            request,
                            resolve_tool_lock_info(ba, tv, variant, backend).await,
                        )
                    });
                }
            }
        }

        // Collect results and update lockfile
        // Defer provenance errors until after saving so unaffected tools' entries aren't lost.
        let mut provenance_errors: Vec<String> = Vec::new();
        let mut unwritten = None;
        let mut not_known = BTreeSet::new();
        let mut update = write::LockfileUpdate::merging(&lockfile);
        while let Some(result) = jset.join_next().await {
            match result {
                Ok((request, resolution)) => {
                    if let Err(msg) = &resolution.4 {
                        let (short, version, backend, platform) =
                            (&resolution.0, &resolution.1, &resolution.2, &resolution.3);
                        let platform_key = platform.to_key();
                        // Auto-lock is best-effort, so resolution failures are normally
                        // just logged. But if this url-less version is a deferred
                        // provenance upgrade — a prior provenance-bearing version is
                        // still present as a baseline — a failure here means the
                        // deferred supply-chain check could not be completed. Fail
                        // closed rather than silently locking the upgrade without
                        // provenance (#11225); it self-heals on a later successful run.
                        if let Some(err) = deferred_provenance_resolution_error(
                            lockfile.tools_for(short).map(Vec::as_slice),
                            short,
                            version,
                            backend,
                            &platform_key,
                            msg,
                            (resolution.7 == LockResolutionStatus::Unsupported)
                                .then_some(&resolution.5),
                        ) {
                            provenance_errors.push(err);
                        } else if resolution.7 == LockResolutionStatus::NotKnown
                            && not_known.insert((short.clone(), version.clone()))
                        {
                            warn!("{msg}");
                        } else {
                            debug!("auto-lock: {msg}");
                        }
                    }
                    if let Err(e) =
                        apply_lock_result(&mut lockfile, &mut update, &request, resolution).await
                    {
                        if write::leaves_lockfile_unwritten(&e) {
                            jset.shutdown().await;
                            unwritten = Some(write::in_lockfile(e, &lockfile_path));
                            break;
                        }
                        provenance_errors.push(e.to_string());
                    }
                }
                Err(e) => {
                    debug!("auto-lock task failed: {}", e);
                }
            }
        }

        // An entry that would point at bytes no one checked stops this
        // update before it writes the lockfile. What `update_lockfiles`
        // recorded for the installed versions before it stays written.
        if let Some(error) = unwritten {
            return Err(error);
        }

        // Monorepo root lockfiles hold sibling projects' entries that this run cannot
        // see, so an absent version there is not necessarily a baseline. Fail closed
        // and leave them alone, as `update_lockfiles` does.
        let is_monorepo_root_lockfile = config.monorepo_lockfile_root().is_some_and(|root| {
            lockfile_path.parent() == Some(crate::config::monorepo_lockfile_dir(&root).as_path())
        });
        if provenance_errors.is_empty() && !is_monorepo_root_lockfile {
            let current_platform = Platform::current().to_key();
            let empty = BTreeSet::new();
            let requested = requested_versions_by_lockfile.get(&lockfile_path);
            let tasks = task_tool_bindings(
                config,
                writers
                    .get(&lockfile_path)
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
                &lockfile,
            );
            for (short, tools) in lockfile.tools.iter_mut() {
                let requested_versions = requested
                    .and_then(|requested| requested.get(short))
                    .unwrap_or(&empty);
                for version in prune_verified_provenance_baselines(
                    tools,
                    requested_versions,
                    &current_platform,
                    tasks.get(short),
                ) {
                    debug!(
                        "auto-lock: pruned {short}@{version} from {}: provenance baseline no longer needed",
                        display_path(&lockfile_path)
                    );
                }
            }
        }
        // A conda package record replaced under an entry the lockfile still
        // keeps, such as an older version of a tool this update locked,
        // stops the update too.
        update
            .finish(&lockfile)
            .map_err(|e| write::in_lockfile(e, &lockfile_path))?;

        // Merge-mode auto-lock must not garbage-collect sidecars.
        if let Some(prepared) = guard.prepare_write(&lockfile)? {
            let _cleanup = prepared.publish_deferred()?;
        }

        all_provenance_errors.extend(provenance_errors);
    }

    if !all_provenance_errors.is_empty() {
        return Err(err!("{}", all_provenance_errors.join("\n")));
    }

    Ok(())
}

fn deferred_provenance_resolution_error(
    existing_tools: Option<&[LockfileTool]>,
    short: &str,
    version: &str,
    backend: &str,
    platform_key: &str,
    resolution_error: &str,
    no_build_for: Option<&BTreeMap<String, String>>,
) -> Option<String> {
    // `no_build_for` holds the entry's options when the release source
    // answered that this version has no build for the platform. With no
    // artifact locked there is nothing left to verify, and `mise lock` records
    // the platform the same way. An artifact row already locked for it stays
    // in place, unverified, so that still fails closed.
    if let Some(options) = no_build_for
        && !existing_tools.is_some_and(|tools| {
            tools.iter().any(|tool| {
                tool.version == version
                    && &tool.options == options
                    && tool.platforms.contains_key(platform_key)
            })
        })
    {
        return None;
    }
    find_provenance_regression_baseline(existing_tools, version, backend, platform_key, None)?;
    Some(format!(
        "could not verify provenance for {short}@{version} on \
         {platform_key}: {resolution_error}\nA prior version had provenance, so \
         mise refuses to lock this upgrade without verifying it. \
         Retry once the release source is reachable."
    ))
}

/// Result type for lock resolution tasks (shared by `mise lock` and auto-lock).
///
/// Fields: (short_name, version, backend_full, platform, info_or_error, options,
/// conda_packages, error_is_fatal).
/// The `info_or_error` field is `Ok(info)` on success or `Err(message)` on failure,
/// allowing callers to log at the appropriate level. `error_is_fatal` distinguishes
/// genuine conda solve failures from backends that use errors to skip unsupported targets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LockResolutionStatus {
    Optional,
    Required,
    Unsupported,
    /// The source could not be asked, see [`crate::errors::Unreachable`].
    Unreachable,
    /// The answer of the source could not be used, see [`crate::errors::NotKnown`].
    NotKnown,
    /// What the tool needs can't be installed together there, see
    /// [`crate::errors::Unsolvable`]. An error for `mise lock`, a warning after an install.
    Unsolvable,
}

/// Tools with no build for a platform the user asked for by name
/// (`--platform` or `lockfile_platforms`). The default platform set stays quiet
/// because many tools legitimately lack a build for some of those platforms.
#[derive(Default)]
pub struct UnsupportedPlatforms {
    /// Platforms the user named; `None` keeps the default set quiet
    named: Option<BTreeSet<String>>,
    /// (short, version) -> requested platforms the tool is not available for
    platforms: BTreeMap<(String, String), BTreeSet<String>>,
    /// Platforms another request for the same tool version did resolve, such
    /// as one with different options, so they are not reported as unavailable.
    resolved: BTreeSet<(String, String, String)>,
}

/// Whether the user named `platform` (or the platform it is a variant of), as
/// `--platform` or `lockfile_platforms` do. `None` means none were named.
pub fn is_named_platform(named: Option<&BTreeSet<String>>, platform: &str) -> bool {
    named.is_some_and(|named| {
        named
            .iter()
            .any(|name| platform == name || platform.starts_with(&format!("{name}-")))
    })
}

impl UnsupportedPlatforms {
    pub fn new(named: Option<BTreeSet<String>>) -> Self {
        Self {
            named,
            ..Default::default()
        }
    }

    pub fn record(&mut self, short: &str, version: &str, platform: &str) {
        // Variants such as `linux-x64-musl` belong to the named `linux-x64`. The
        // current platform is always locked, so it only counts when named too.
        if is_named_platform(self.named.as_ref(), platform) {
            self.platforms
                .entry((short.to_string(), version.to_string()))
                .or_default()
                .insert(platform.to_string());
        }
    }

    pub fn record_resolved(&mut self, short: &str, version: &str, platform: &str) {
        self.resolved
            .insert((short.to_string(), version.to_string(), platform.to_string()));
    }

    pub fn messages(&self) -> Vec<String> {
        self.platforms
            .iter()
            .filter_map(|((short, version), platforms)| {
                let platforms = platforms
                    .iter()
                    .filter(|platform| {
                        !self.resolved.contains(&(
                            short.clone(),
                            version.clone(),
                            (*platform).clone(),
                        ))
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                (!platforms.is_empty()).then(|| {
                    format!(
                        "{short}@{version} is not available for {}; it will not install there",
                        platforms.join(", ")
                    )
                })
            })
            .collect()
    }
}

/// A platform record of one lockfile entry that `mise lock` left out on purpose, because the
/// `os` option of the request that entry is for excludes it. The entry is the tool's key, its
/// version, backend and options, so a request for the same version from another backend, or
/// with other options, is not affected. `specifier` is the request's version, as the entry
/// records it among its specifiers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExcludedPlatform {
    pub tool: String,
    pub version: String,
    pub backend: String,
    pub options: BTreeMap<String, String>,
    pub platform: String,
    pub specifier: String,
}

/// The [`ExcludedPlatform`]s of a run. Generation drops their records, so restoring what a
/// skipped task file may still use must not bring them back. Only a record an exclusion
/// matches without doubt stays out: a stale row costs a rewrite on the next `mise lock` that
/// skips nothing, while a lost pin breaks a locked install.
///
/// | previous entry | matches an exclusion of the same tool, version and platform |
/// |---|---|
/// | names a backend | with the same backend and options |
/// | names no backend (legacy), has options | with the same options |
/// | legacy, with no options | with no options, unless a task file was skipped |
/// | bound to a request the run did not make | never |
/// | bound to any request, while a task file is skipped | never |
///
/// A legacy entry with no options may have been written before options were recorded, so its
/// options say nothing about which request it is for. While a task file is skipped, the
/// requests its tasks make are not seen, and such an entry may be one of theirs.
#[derive(Debug, Clone, Default)]
pub struct ExcludedPlatforms {
    records: BTreeSet<ExcludedPlatform>,
    task_file_skipped: bool,
}

impl ExcludedPlatforms {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, record: ExcludedPlatform) {
        self.records.insert(record);
    }

    /// Records that safe mode skipped a task file, so the requests its tasks make were not
    /// seen.
    pub fn set_task_file_skipped(&mut self, skipped: bool) {
        self.task_file_skipped = skipped;
    }

    pub fn iter(&self) -> impl Iterator<Item = &ExcludedPlatform> {
        self.records.iter()
    }

    /// Whether `platform` of `entry`, a previous entry of `tool`, is excluded.
    fn excludes(&self, tool: &str, entry: &LockfileTool, platform: &str) -> bool {
        if entry.backend.is_none() && entry.options.is_empty() && self.task_file_skipped {
            return false;
        }
        self.records_for(tool, entry)
            .any(|record| record.platform == platform)
    }

    /// Whether a request for `specifier` that excludes some platform of `entry`, a previous
    /// entry of `tool`, was made by this run.
    fn made(&self, tool: &str, entry: &LockfileTool, specifier: &str) -> bool {
        self.records_for(tool, entry)
            .any(|record| record.specifier == specifier)
    }

    fn records_for<'a>(
        &'a self,
        tool: &'a str,
        entry: &'a LockfileTool,
    ) -> impl Iterator<Item = &'a ExcludedPlatform> {
        self.records.iter().filter(move |e| {
            e.tool == tool
                && e.version == entry.version
                && e.options == entry.options
                && entry
                    .backend
                    .as_ref()
                    .is_none_or(|backend| *backend == e.backend)
        })
    }
}

pub type LockResolutionResult = (
    String,
    String,
    String,
    Platform,
    Result<PlatformInfo, String>,
    BTreeMap<String, String>,
    BTreeMap<String, CondaPackageInfo>,
    LockResolutionStatus,
);

/// Resolve lock info for a single tool/platform combination.
///
/// Returns a tuple of (short_name, version, backend_full, platform, info_or_error, options,
/// conda_packages, error_is_fatal).
/// Does not log errors — callers decide the appropriate log level.
pub async fn resolve_tool_lock_info(
    ba: crate::args::BackendArg,
    tv: ToolVersion,
    platform: Platform,
    backend: Option<crate::backend::ABackend>,
) -> LockResolutionResult {
    let target = PlatformTarget::new(platform.clone());
    let mut error_is_fatal = if backend
        .as_ref()
        .is_some_and(|backend| backend.get_type() == BackendType::Conda)
    {
        LockResolutionStatus::Required
    } else {
        LockResolutionStatus::Optional
    };

    let (info, options, conda_packages) = if let Some(backend) = backend {
        let resolved = tv.for_target(&target).and_then(|on_target| {
            let options = backend.locked_options(&tv.request, &target)?;
            Ok((on_target.into_owned(), options))
        });
        let (tv, options) = match resolved {
            Ok(resolved) => resolved,
            Err(e) => {
                return (
                    ba.short.clone(),
                    tv.version.clone(),
                    ba.stored_full(),
                    platform.clone(),
                    Err(format!(
                        "failed to resolve options for {} on {}: {}",
                        ba.short,
                        platform.to_key(),
                        e
                    )),
                    BTreeMap::new(),
                    BTreeMap::new(),
                    error_is_fatal,
                );
            }
        };
        match crate::env::with_install_env(
            tv.install_env(),
            crate::toolset::with_safe_mode_tool_scope(
                backend.ba(),
                backend.resolve_lock_info(&tv, &target),
            ),
        )
        .await
        {
            Ok(info) => {
                let conda_packages = if backend.get_type() == BackendType::Conda {
                    let conda_backend = CondaBackend::from_arg(ba.clone());
                    // Its dependencies with no published checksum are downloaded to
                    // hash them, so this runs in the tool's safe mode scope too.
                    let packages = crate::env::with_install_env(
                        tv.install_env(),
                        crate::toolset::with_safe_mode_tool_scope(
                            backend.ba(),
                            conda_backend.resolve_conda_packages(&tv, &target),
                        ),
                    )
                    .await;
                    match packages {
                        Ok(packages) => packages,
                        Err(e) => {
                            return (
                                ba.short.clone(),
                                tv.version.clone(),
                                ba.stored_full(),
                                platform,
                                Err(format!(
                                    "failed to resolve conda packages for {} on {}: {}",
                                    ba.short,
                                    target.to_key(),
                                    e
                                )),
                                options,
                                BTreeMap::new(),
                                error_is_fatal,
                            );
                        }
                    }
                } else {
                    BTreeMap::new()
                };
                (Ok(info), options, conda_packages)
            }
            Err(e)
                if matches!(
                    e.downcast_ref::<crate::errors::Error>(),
                    Some(crate::errors::Error::UnsupportedTarget(_))
                ) =>
            {
                error_is_fatal = LockResolutionStatus::Unsupported;
                (Err(e.to_string()), options, BTreeMap::new())
            }
            Err(e) => {
                if e.is::<crate::errors::Unsolvable>() {
                    error_is_fatal = LockResolutionStatus::Unsolvable;
                } else if error_is_fatal == LockResolutionStatus::Optional {
                    if e.is::<crate::errors::Unreachable>() {
                        error_is_fatal = LockResolutionStatus::Unreachable;
                    } else if e.is::<crate::errors::NotKnown>() {
                        error_is_fatal = LockResolutionStatus::NotKnown;
                    }
                }
                // `:#` keeps the causes: "lock-time provenance verification failed"
                // alone hides that the download ran out of space (#16968).
                let message = format!(
                    "failed to resolve {} for {}: {:#}",
                    ba.short,
                    platform.to_key(),
                    e
                );
                (Err(message), options, BTreeMap::new())
            }
        }
    } else {
        (
            Err(format!("backend not found for {}", ba.short)),
            BTreeMap::new(),
            BTreeMap::new(),
        )
    };

    (
        ba.short.clone(),
        tv.version.clone(),
        ba.stored_full(),
        platform,
        info,
        options,
        conda_packages,
        error_is_fatal,
    )
}

/// Apply a lock resolution result to a lockfile, updating platform info and conda packages.
/// Only applies data when the resolution succeeded (info is `Ok`). `request` is
/// the request the resolution is for, and `update` the merge into `lockfile`
/// it is part of, which the caller finishes once every result is applied
/// ([`write::LockfileUpdate::finish`]). The entry is written by
/// [`write::write_entry`], which checks the pins it keeps from the lockfile.
///
/// Returns whether the resolution contributed any data. A backend that can't
/// resolve metadata without installing falls back to an empty `PlatformInfo`.
/// This still creates a tool/version entry when one does not exist, but it does
/// not overwrite an existing entry's platform metadata or count as a resolved
/// platform.
///
/// Returns an error if a github backend tool loses provenance on version upgrade,
/// or if a locked artifact is replaced by one with weaker provenance, which could
/// indicate a supply chain attack. An error [`write::leaves_lockfile_unwritten`]
/// names means the lockfile must not be written at all.
pub async fn apply_lock_result(
    lockfile: &mut Lockfile,
    update: &mut write::LockfileUpdate<'_>,
    request: &crate::toolset::ToolRequest,
    result: LockResolutionResult,
) -> Result<bool> {
    let (short, version, backend, platform, info, options, conda_packages, status) = result;
    let platform_key = platform.to_key();
    if info.is_err() && status == LockResolutionStatus::Unsupported {
        lockfile.set_unsupported_platform(
            &short,
            &version,
            Some(&backend),
            &options,
            &platform_key,
        );
    }
    // What an earlier run found is no answer for this one, which could not tell.
    if info.is_err() && status == LockResolutionStatus::NotKnown {
        let key = lockfile.tool_key(&short).cloned();
        let tools = key.and_then(|key| lockfile.tools.get_mut(&key));
        for tool in tools.into_iter().flatten() {
            if tool.version == version && tool.options == options {
                tool.unsupported_platforms.remove(&platform_key);
            }
        }
    }
    let info = match info {
        Ok(info) => {
            if let Some(err) = check_single_tool_provenance(
                lockfile.tools_for(&short).map(Vec::as_slice),
                &short,
                &version,
                &backend,
                &platform_key,
                info.provenance.as_ref(),
            ) {
                return Err(err!("{err}"));
            }
            if let Some(err) = check_replaced_artifact_provenance(
                lockfile.tools_for(&short).map(Vec::as_slice),
                &short,
                &version,
                &backend,
                &options,
                &platform_key,
                &info,
            ) {
                return Err(err!("{err}"));
            }
            if info.is_empty() {
                let tool_exists = lockfile.tools_for(&short).is_some_and(|tools| {
                    tools
                        .iter()
                        .any(|tool| tool.version == version && tool.options == options)
                });
                if !tool_exists {
                    lockfile.set_platform_info(
                        &short,
                        &version,
                        Some(&backend),
                        &options,
                        &platform_key,
                        info,
                    );
                }
                None
            } else {
                Some(info)
            }
        }
        Err(_) => None,
    };
    if info.is_none() && conda_packages.is_empty() {
        return Ok(false);
    }
    // Boxed: the checks' downloads make a deep future, and the commands that
    // install tools would otherwise exceed the compiler's query depth on the MSRV.
    Box::pin(write::write_entry(
        lockfile,
        update,
        write::EntryWrite {
            request,
            short: &short,
            version: &version,
            backend: &backend,
            options: &options,
            platform: &platform_key,
            info,
            conda: conda_packages,
        },
    ))
    .await
}

type RekeyDecisions = HashMap<(String, String), Option<BTreeMap<String, String>>>;

fn record_rekey_decision(
    decisions: &mut RekeyDecisions,
    key: (String, String),
    resolved: Option<BTreeMap<String, String>>,
) {
    use std::collections::hash_map::Entry;

    match decisions.entry(key) {
        Entry::Vacant(entry) => {
            entry.insert(resolved);
        }
        Entry::Occupied(mut entry) if entry.get() != &resolved => {
            // Resolution errors and disagreement between same-version requests
            // both fail closed: leave the legacy platform where it is.
            entry.insert(None);
        }
        Entry::Occupied(_) => {}
    }
}

fn build_rekey_decisions(
    versions: &[ToolVersion],
    existing_tools: Option<&Vec<LockfileTool>>,
) -> RekeyDecisions {
    let legacy_platforms: HashMap<&str, BTreeSet<&str>> = existing_tools
        .into_iter()
        .flatten()
        .filter(|tool| tool.options.is_empty())
        .fold(HashMap::new(), |mut platforms, tool| {
            platforms.entry(tool.version.as_str()).or_default().extend(
                tool.platforms
                    .keys()
                    .chain(&tool.unsupported_platforms)
                    .map(String::as_str),
            );
            platforms
        });
    let mut decisions = HashMap::new();

    for tv in versions {
        let Some(platforms) = legacy_platforms.get(tv.version.as_str()) else {
            continue;
        };
        for platform_key in platforms {
            let resolved = Platform::parse(platform_key).ok().and_then(|platform| {
                let backend = tv.request.backend().ok()?;
                if backend.lockfile_options_are_host_specific() {
                    return None;
                }
                backend
                    .lockfile_options(&tv.request, &PlatformTarget::new(platform))
                    .ok()
            });
            record_rekey_decision(
                &mut decisions,
                (tv.version.clone(), (*platform_key).to_string()),
                resolved,
            );
        }
    }

    decisions
}

/// The merged entry an existing empty-options entry's platform moves to:
/// the variant `resolved_options` names, or the entry's own key when the
/// platform's options cannot be resolved.
fn rekeyed_entry<'a>(
    by_key: &'a mut HashMap<(String, BTreeMap<String, String>), LockfileTool>,
    existing_tool: &LockfileTool,
    resolved_options: Option<BTreeMap<String, String>>,
) -> &'a mut LockfileTool {
    let rekeyed = resolved_options.is_some();
    let options = resolved_options.unwrap_or_else(|| existing_tool.options.clone());
    let target = by_key
        .entry((existing_tool.version.clone(), options.clone()))
        .or_insert_with(|| LockfileTool {
            version: existing_tool.version.clone(),
            backend: existing_tool.backend.clone(),
            specifiers: existing_tool.specifiers.clone(),
            options,
            platforms: BTreeMap::new(),
            aube: existing_tool.aube.clone(),
            uv: existing_tool.uv.clone(),
            provenance: existing_tool.provenance.clone(),
            unsupported_platforms: BTreeSet::new(),
        });
    if rekeyed {
        if target.provenance.is_none() {
            target.provenance = existing_tool.provenance.clone();
        }
        target
            .specifiers
            .extend(existing_tool.specifiers.iter().cloned());
    }
    target
}

/// Whether an `unsupported_platforms` marker of `tool` still describes the
/// options its platform resolves to. A marker records the options `mise lock`
/// tried, so when the platform now resolves to others it is dropped and the
/// next lock tries the platform again.
fn marker_still_applies<F>(resolve: &mut F, tool: &LockfileTool, platform_key: &str) -> bool
where
    F: FnMut(&str, &Platform) -> Option<BTreeMap<String, String>>,
{
    Platform::parse(platform_key)
        .ok()
        .and_then(|platform| resolve(&tool.version, &platform))
        .is_none_or(|options| options == tool.options)
}

/// Merge tool entries with deduplication by (version, options).
/// Merges platform info for entries with the same key.
/// Preserves existing platform info for matching entries.
/// Existing empty-options entries are rekeyed platform-by-platform using the
/// backend's resolved options. This migrates legacy entries without guessing
/// from platform overlap while preserving data when resolution is ambiguous.
fn merge_tool_entries<F>(
    entries: Vec<LockfileTool>,
    existing_tools: Option<&Vec<LockfileTool>>,
    package_pins: &BTreeMap<String, PackageProvenance>,
    other_aliases: &[&LockfileTool],
    mut resolve: F,
) -> Result<MergeToolEntriesResult>
where
    F: FnMut(&str, &Platform) -> Option<BTreeMap<String, String>>,
{
    // Group by (version, options) - the key for deduplication
    let mut by_key: HashMap<(String, BTreeMap<String, String>), LockfileTool> = HashMap::new();
    let mut consumed_keys = HashSet::new();

    for tool in entries {
        let key = (tool.version.clone(), tool.options.clone());
        let entry = by_key.entry(key).or_insert_with(|| tool.clone());
        entry.specifiers.extend(tool.specifiers.clone());
        if entry.aube.is_none() {
            entry.aube = tool.aube.clone();
        }
        if entry.uv.is_none() {
            entry.uv = tool.uv.clone();
        }
        if entry.provenance.is_none() {
            entry.provenance = tool.provenance.clone();
        }

        // Merge platforms - properly combine platform info to preserve URLs and prefer sha256
        for (platform, info) in tool.platforms {
            entry
                .platforms
                .entry(platform)
                .and_modify(|existing| *existing = info.merge_with(existing))
                .or_insert(info);
        }
        entry
            .unsupported_platforms
            .extend(tool.unsupported_platforms);
    }
    let fresh_versions: HashSet<String> =
        by_key.keys().map(|(version, _)| version.clone()).collect();
    let fresh_platforms: HashSet<(String, String)> = by_key
        .iter()
        .flat_map(|((version, _), tool)| {
            // A no-build marker only covers the options it was tried with, so
            // it does not replace another variant's artifact for that platform.
            tool.platforms
                .keys()
                .map(|platform| (version.clone(), platform.clone()))
        })
        .collect();

    // The repository an npm package was built from does not depend on its
    // install options, its version or the alias that locked it, so a pin
    // follows the package into an entry written for changed options, for a
    // release not locked before, or under a new alias.
    let package = existing_tools
        .into_iter()
        .flatten()
        .chain(other_aliases.iter().copied());
    for entry in by_key.values_mut() {
        if entry.provenance.is_none() {
            let recorded = entry
                .backend
                .as_deref()
                .and_then(|backend| package_pins.get(backend));
            entry.provenance = pinned_package_provenance(
                package.clone(),
                recorded,
                &entry.version,
                entry.backend.as_deref(),
            )?;
        }
    }

    // Merge with existing tools to preserve platform info
    if let Some(existing) = existing_tools {
        for existing_tool in existing {
            let key = (existing_tool.version.clone(), existing_tool.options.clone());
            if let Some(entry) = by_key.get_mut(&key) {
                entry.specifiers.extend(existing_tool.specifiers.clone());
                if entry.aube.is_none() {
                    entry.aube = existing_tool.aube.clone();
                }
                if entry.uv.is_none() {
                    entry.uv = existing_tool.uv.clone();
                }
                if entry.provenance.is_none() {
                    entry.provenance = existing_tool.provenance.clone();
                }
                for platform_key in &existing_tool.unsupported_platforms {
                    if marker_still_applies(&mut resolve, existing_tool, platform_key) {
                        entry.unsupported_platforms.insert(platform_key.clone());
                    }
                }
            }
            if !existing_tool.options.is_empty() {
                if let Some(entry) = by_key.get_mut(&key) {
                    // Preserve platform data only for an exact non-empty option
                    // match. Moving it to another real variant could attach a
                    // stale checksum to a different artifact.
                    for (platform, info) in &existing_tool.platforms {
                        entry
                            .platforms
                            .entry(platform.clone())
                            .and_modify(|existing| *existing = existing.merge_with(info))
                            .or_insert(info.clone());
                    }
                    entry.specifiers.extend(existing_tool.specifiers.clone());
                } else if fresh_versions.contains(&existing_tool.version) {
                    // A per-platform option variant (e.g. a github asset_pattern
                    // for another platform) has no fresh counterpart because the
                    // toolset only resolves the current platform's options. Keep
                    // the platforms that no fresh entry of this version refreshed.
                    let mut kept = existing_tool.clone();
                    let refreshed = |platform: &String| {
                        fresh_platforms.contains(&(existing_tool.version.clone(), platform.clone()))
                    };
                    kept.platforms.retain(|platform, _| !refreshed(platform));
                    kept.unsupported_platforms
                        .retain(|platform| !refreshed(platform));
                    if !kept.platforms.is_empty() || !kept.unsupported_platforms.is_empty() {
                        by_key.insert(key, kept);
                    }
                }
                continue;
            }
            if !fresh_versions.contains(&existing_tool.version) {
                continue;
            }

            for (platform_key, info) in &existing_tool.platforms {
                let resolved_options = Platform::parse(platform_key)
                    .ok()
                    .and_then(|platform| resolve(&existing_tool.version, &platform));
                rekeyed_entry(&mut by_key, existing_tool, resolved_options)
                    .platforms
                    .entry(platform_key.clone())
                    .and_modify(|fresh| *fresh = fresh.merge_with(info))
                    .or_insert_with(|| info.clone());
            }
            // Unlike a legacy platform entry, a marker was always written
            // with the options it was tried with, so it keeps its own key.
            for platform_key in &existing_tool.unsupported_platforms {
                if !marker_still_applies(&mut resolve, existing_tool, platform_key) {
                    continue;
                }
                rekeyed_entry(&mut by_key, existing_tool, None)
                    .unsupported_platforms
                    .insert(platform_key.clone());
            }
            if !by_key.contains_key(&key) {
                consumed_keys.insert(key);
            }
        }
    }

    let tools = by_key
        .into_values()
        .map(|mut tool| {
            // A platform with a resolved entry is not unsupported.
            let platforms = &tool.platforms;
            tool.unsupported_platforms
                .retain(|platform| !platforms.contains_key(platform));
            tool
        })
        .sorted_by(|a, b| {
            a.version
                .cmp(&b.version)
                .then_with(|| a.options.cmp(&b.options))
        })
        .collect();
    Ok((tools, consumed_keys))
}

fn preserve_absent_tool_entries(
    merged_tools: &mut Vec<LockfileTool>,
    existing_tools: Option<&Vec<LockfileTool>>,
    consumed_keys: &HashSet<LockfileToolKey>,
) {
    let Some(existing_tools) = existing_tools else {
        return;
    };
    let mut keys: HashSet<(String, BTreeMap<String, String>)> = merged_tools
        .iter()
        .map(|tool| (tool.version.clone(), tool.options.clone()))
        .collect();

    for existing_tool in existing_tools {
        let key = (existing_tool.version.clone(), existing_tool.options.clone());
        if keys.contains(&key) || consumed_keys.contains(&key) {
            continue;
        }
        if keys.insert(key) {
            merged_tools.push(existing_tool.clone());
        }
    }
    merged_tools.sort_by(|a, b| {
        a.version
            .cmp(&b.version)
            .then_with(|| a.options.cmp(&b.options))
    });
}

fn derive_lockfile_discovery(config: &Config) -> LockfileDiscovery {
    let monorepo_root = config.monorepo_lockfile_root();
    let legacy_lockfiles = monorepo_legacy_lockfile_paths(config);
    let pinned_by_version_files = tools_pinned_by_version_files(config);
    // Configs that share lockfiles may leave different tools out of them.
    let cache_key = config
        .config_files
        .keys()
        .map(|path| lockfile_path_for_config(path, monorepo_root.as_deref()).0)
        .chain(legacy_lockfiles.iter().cloned())
        .unique()
        .chain(
            pinned_by_version_files
                .iter()
                .map(|tool| PathBuf::from(format!("without:{tool}"))),
        )
        // a view reads the lockfiles of its own environments
        .chain(
            config
                .environment_names()
                .map(|names| PathBuf::from(format!("environments:{}", names.join(",")))),
        )
        .collect();
    LockfileDiscovery {
        cache_key,
        pinned_by_version_files,
        monorepo_root,
        legacy_lockfiles,
        outdated_warning_checked: AtomicBool::new(false),
        outdated_warning_suppressed: AtomicBool::new(false),
        locked_backends: Default::default(),
        single_lockfiles: Default::default(),
    }
}

/// The tools that no lockfile pins because `lockfile_idiomatic_version_files`
/// is off: those whose highest-precedence declaration is a version file.
pub(crate) fn tools_pinned_by_version_files(config: &Config) -> BTreeSet<String> {
    let mut pinned = BTreeSet::new();
    if Settings::get().lockfile_idiomatic_version_files {
        return pinned;
    }
    let mut seen = HashSet::new();
    for cf in config.config_files.values() {
        let is_version_file = cf.source().is_idiomatic_version_file();
        for tool in cf.declared_tool_names() {
            if seen.insert(tool.clone()) && is_version_file {
                pinned.insert(tool);
            }
        }
    }
    pinned
}

fn read_all_lockfiles(config: &Config) -> Arc<Lockfile> {
    warn_outdated_lockfiles(config);
    // Derived once per config: this runs on every backend-identity lookup, and
    // walking each config path plus deduping the results dominated those calls.
    // The monorepo root and legacy paths ride along so the miss path below
    // reuses them instead of repeating the discovery.
    let discovery = config.lockfile_discovery(|| derive_lockfile_discovery(config));
    // Use unwrap_or_else to recover from poisoned mutex (thread panicked while holding lock)
    let mut cache = ALL_LOCKFILES_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = cache.get(&discovery.cache_key) {
        return Arc::clone(cached);
    }

    // Only the miss path needs these; the hit path above is what runs hundreds
    // of times per invocation.
    let monorepo_root = discovery.monorepo_root.clone();
    let legacy_lockfiles = &discovery.legacy_lockfiles;

    let mut seen_roots: HashSet<PathBuf> = HashSet::new();
    let mut all: Vec<Arc<Lockfile>> = Vec::new();
    // Where each root's lockfiles start in `all`. Roots are read from the
    // outermost config in, while each root's own lockfiles go highest first.
    let mut root_starts: Vec<usize> = Vec::new();

    for (path, cf) in config.config_files.iter().rev() {
        if !cf.source().is_mise_toml() {
            continue;
        }

        let (lockfile_path, _) = lockfile_path_for_config(path, monorepo_root.as_deref());
        let root = lockfile_path.parent().unwrap_or(path).to_path_buf();
        if seen_roots.contains(&root) {
            continue;
        }
        seen_roots.insert(root.clone());
        root_starts.push(all.len());

        // Read lockfiles in priority order (highest first):
        // 1. mise.<env>.local.lock (explicit MISE_ENV, then auto platform envs)
        // 2. mise.local.lock
        // 3. mise.<env>.lock (explicit MISE_ENV, then auto platform envs)
        // 4. mise.lock
        // The auto names are ordered least to most specific, so reverse them here
        // to read the most specific (e.g. macos-arm64) first.
        let (environments, auto) = match config.task_environments() {
            Some(envs) => (envs.names.as_slice(), envs.auto_names()),
            None => (env::MISE_ENV.as_slice(), env::AUTO_ENV_NAMES.as_slice()),
        };
        for path in lockfile_paths_in_dir_for(&root, environments, auto) {
            push_existing_lockfile(config, &mut all, &path);
        }
    }
    let roots_end = all.len();
    for legacy_path in legacy_lockfiles {
        push_existing_lockfile(config, &mut all, legacy_path);
    }
    // Lookups that no config file owns, such as a command-line version or the
    // choice of backend, must not take up an entry left from before opting out.
    let unlocked = &discovery.pinned_by_version_files;
    for lockfile in &mut all {
        if unlocked
            .iter()
            .any(|tool| lockfile.tools.contains_key(tool))
        {
            Arc::make_mut(lockfile)
                .tools
                .retain(|tool, _| !unlocked.contains(tool));
        }
    }
    // Highest precedence first: the innermost root's lockfiles, each root in
    // its own order, then the legacy lockfiles.
    let mut by_precedence = Vec::with_capacity(all.len());
    for (i, &start) in root_starts.iter().enumerate().rev() {
        let end = root_starts.get(i + 1).copied().unwrap_or(roots_end);
        by_precedence.extend_from_slice(&all[start..end]);
    }
    by_precedence.extend_from_slice(&all[roots_end..]);
    if let Ok(mut cache) = LOCKFILES_BY_PRECEDENCE_CACHE.lock() {
        cache.insert(discovery.cache_key.clone(), Arc::new(by_precedence));
    }

    // A lone lockfile is the merged view as it is; only merging copies.
    let result = all
        .into_iter()
        .reduce(|mut acc, l| {
            merge_lockfile_for_lookup(Arc::make_mut(&mut acc), Arc::unwrap_or_clone(l));
            acc
        })
        .unwrap_or_default();
    cache.insert(discovery.cache_key.clone(), Arc::clone(&result));
    result
}

/// The lockfiles [`read_all_lockfiles`] merges, highest precedence first.
fn read_lockfiles_by_precedence(config: &Config) -> Arc<Vec<Arc<Lockfile>>> {
    let key = |config: &Config| {
        config
            .lockfile_discovery(|| derive_lockfile_discovery(config))
            .cache_key
            .clone()
    };
    let cached = |key: &Vec<PathBuf>| {
        LOCKFILES_BY_PRECEDENCE_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
    };
    // Derives the discovery and, on a cache miss, fills both caches.
    read_all_lockfiles(config);
    let key = key(config);
    if let Some(lockfiles) = cached(&key) {
        return lockfiles;
    }
    // The merged view was cached without this one; rebuild both.
    ALL_LOCKFILES_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key);
    read_all_lockfiles(config);
    cached(&key).unwrap_or_default()
}

fn push_existing_lockfile(config: &Config, lockfiles: &mut Vec<Arc<Lockfile>>, path: &Path) {
    if !lockfile_exists(path) {
        return;
    }
    match read_parsed_lockfile(path) {
        Ok(mut lockfile) => {
            if !lockfile_is_trusted(config, path) {
                Arc::make_mut(&mut lockfile).drop_what_needs_trust(path);
            }
            lockfiles.push(lockfile)
        }
        Err(err) => {
            handle_lockfile_read_error(err, path);
        }
    }
}

/// Whether a recorded backend designates no tool at all: `""`, `"asdf:"`,
/// `":"` or an options suffix alone. Building a backend from such a string
/// trips the assertions that a backend has a name, so an entry that records
/// one is ignored when the lockfile is read, trusted or not.
fn backend_names_no_tool(full: &str) -> bool {
    let id = crate::args::split_bracketed_opts(full).map_or(full, |(id, _)| id);
    let name = id.split_once(':').map_or(id, |(_, name)| name);
    name.trim().is_empty() || backend::tool_directory_name(id).is_empty()
}

/// Whether a lock entry that binds `short` to the backend `full` may only
/// apply once the lockfile's config is trusted.
///
/// A tool key in a config that loads without trust may not carry inline
/// options, and a lock entry must not add what the key could not: `api_url`
/// sends the user's token to the host it names, `postinstall` and `bin_path`
/// run commands or change PATH. Nor may it choose the backend: until the
/// project is trusted its lock may confirm the backend the tool key or the
/// registry selects, or that the user installed the tool with, but not
/// replace it.
///
/// The registry selects one backend for a tool at `version`: the first that
/// this platform and configuration allow. The others it lists are fallbacks,
/// often a third-party asdf or vfox plugin, and moving a tool onto one of them
/// is a choice of backend like any other.
fn locked_backend_needs_trust(short: &str, full: &str, version: &str) -> bool {
    if crate::args::split_bracketed_opts(full).is_some() {
        return true;
    }
    let short = backend::unalias_backend(short);
    if short.contains(':') {
        return short != full;
    }
    let without_opts =
        |full: &'static str| crate::args::split_bracketed_opts(full).map_or(full, |(full, _)| full);
    let registry = crate::registry::REGISTRY
        .get(short.as_ref())
        .and_then(|tool| tool.backends_for_version(Some(version)).first().copied())
        .is_some_and(|selected| without_opts(selected) == full);
    !registry && crate::toolset::install_state::get_tool_full(&short).as_deref() != Some(full)
}

impl Lockfile {
    /// Reduce a lockfile whose config is not trusted to what it may decide
    /// without that trust: which version each tool is pinned to, and the
    /// checksums that version is verified against.
    ///
    /// An entry that chooses the backend or adds options goes whole (see
    /// [`locked_backend_needs_trust`]); its artifacts belong to the backend it
    /// names. The rest keep their pins but lose what says where to download
    /// from: artifact URLs, conda packages and dependency graphs, which carry
    /// the URLs of every dependency. The backend then downloads from where it
    /// normally would.
    fn drop_what_needs_trust(&mut self, path: &Path) {
        for (short, entries) in &mut self.tools {
            entries.retain_mut(|entry| {
                if let Some(full) = &entry.backend
                    && locked_backend_needs_trust(short, full, &entry.version)
                {
                    // The same file is read for each config and for the
                    // merged view, so warn once per entry.
                    warn_once!(
                        "{} locks {short}@{} to {full}, which needs its config to be trusted; ignoring the entry. Run `mise trust` to use it",
                        display_path(path),
                        entry.version,
                    );
                    return false;
                }
                // A version that needs trust in the config needs it here too, or the lockfile
                // would turn a `latest` request into it. Safe mode loads such a config without
                // trust, so it keeps the pin as well.
                let tool = entry.backend.as_deref().unwrap_or(short);
                if !Settings::safe_mode()
                    && crate::config::config_file::tool_version_requires_trust(tool, &entry.version)
                {
                    warn_once!(
                        "{} locks {short} to {}, which needs its config to be trusted; ignoring the entry. Run `mise trust` to use it",
                        display_path(path),
                        entry.version,
                    );
                    return false;
                }
                // A uv graph lists the URL of every wheel, which `uv sync
                // --frozen` downloads from as it is. It is not read here: the
                // sidecar is the project's, and only an error needs it.
                if let Some(graph) = entry.uv.take() {
                    note_ignored_graph(short, entry, "uv", path, Some(graph));
                }
                // The graph pins integrity hashes and the backend fetches from
                // the user's registry, so it stays unless it names a place to
                // download from, which only a trusted lockfile may do.
                if let Some(graph) = &entry.aube {
                    match graph.load() {
                        Ok(lock) if aube_graph_names_only_registry(lock) => {}
                        Ok(_) => {
                            entry.aube = None;
                            note_ignored_graph(short, entry, "aube", path, None);
                        }
                        Err(_) => entry.aube = None,
                    }
                }
                for info in entry.platforms.values_mut() {
                    info.url = None;
                    info.url_api = None;
                    info.conda_deps = None;
                    info.provenance = None;
                    // Extra archives are matched to the backend's patterns by
                    // position, so each keeps its checksum. Without a URL the
                    // backend resolves the asset itself.
                    for artifact in &mut info.additional_artifacts {
                        artifact.url.clear();
                        artifact.url_api = None;
                        artifact.provenance = None;
                    }
                }
                true
            });
        }
        self.tools.retain(|_, entries| !entries.is_empty());
        self.conda_packages.clear();
        self.native_packages.clear();
        self.bootstrap_plugins.clear();
    }
}

fn note_ignored_graph(
    short: &str,
    entry: &LockfileTool,
    graph: &'static str,
    lockfile: &Path,
    uv: Option<GraphRef<UvLock>>,
) {
    IGNORED_GRAPHS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            (
                short.to_string(),
                entry.version.clone(),
                entry.options.clone(),
                graph,
                lockfile.to_path_buf(),
            ),
            uv,
        );
}

/// Why `request`'s `version` with lock `options` has no `graph` (`aube` or
/// `uv`) dependency graph to install from, when the lockfile the request reads
/// records one that mise ignored because the lockfile is not trusted
/// ([`Lockfile::drop_what_needs_trust`]). It ends with what to do, for an
/// error that names the tool first.
///
/// A request no file owns reads every lockfile merged, which does not say
/// which one its entry came from, so it gets no reason.
pub(crate) fn ignored_graph_reason(
    config: &Config,
    request: &ToolRequest,
    version: &str,
    options: &BTreeMap<String, String>,
    graph: &str,
) -> Option<String> {
    let (lockfile, _) = lockfile_path_for_tool_source(config, request.lockfile_source()?)?;
    ignored_graph_reason_in(&lockfile, &request.ba().short, version, options, graph)
}

fn ignored_graph_reason_in(
    lockfile: &Path,
    short: &str,
    version: &str,
    options: &BTreeMap<String, String>,
    graph: &str,
) -> Option<String> {
    let uv = IGNORED_GRAPHS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|((s, v, o, g, path), _)| {
            s == short
                && v == version
                && o == options
                && *g == graph
                && same_file_path(path, lockfile)
        })
        .map(|(_, uv)| uv.clone())?;
    // Trust would not make a graph that does not load usable, so that one
    // keeps the repair advice.
    if uv.is_some_and(|uv| uv.load().is_err()) {
        return None;
    }
    let lockfile = display_path(lockfile);
    Some(if Settings::safe_mode() {
        format!(
            "{lockfile} records one, but safe mode ignores the {graph} dependency graph of a project lockfile; mise reads it only outside safe mode"
        )
    } else {
        format!(
            "{lockfile} records one, but no trusted config owns that lockfile, so mise ignores the graph; see `mise trust`"
        )
    })
}

/// Whether an aube dependency graph resolves every package from the registry
/// by integrity hash alone. It is an allowlist of the exact shapes a registry
/// graph has: every section, entry field and value must be one listed here,
/// so a source mise cannot name (a URL, git or `owner/repo` shorthand, a path
/// or tarball file, `link:`, `file:`, `portal:`, an `npm:` alias) never
/// matches, and neither does a field this check does not know, whatever aube
/// does with it:
///
/// - only the sections a registry graph needs are present, each of the type
///   aube writes (`settings`, `importers`, `packages`, `snapshots` and `time`
///   are tables), and `settings` holds only aube's boolean settings;
/// - the only importer is the install prefix itself, `.`: aube installs
///   another importer key as a workspace directory relative to it;
/// - every package key is `name@version` and its resolution is one non-empty
///   `integrity`;
/// - an importer, package or snapshot entry carries only the fields aube
///   writes for a registry package (not `aliasOf` or `version`, which belong
///   to aliases and URL sources), each of the type aube writes;
/// - every importer and snapshot dependency names a package with that
///   integrity entry, by a plain name and version;
/// - every `bundledDependencies` entry is a plain package name: aube links the
///   commands of `node_modules/<entry>` below the package, so a path there
///   would reach outside what the registry served.
fn aube_graph_names_only_registry(lock: &AubeLock) -> bool {
    use toml::Value;
    const SECTIONS: [&str; 6] = [
        "lockfileVersion",
        "settings",
        "importers",
        "packages",
        "snapshots",
        "time",
    ];
    const SETTINGS: [&str; 3] = [
        "autoInstallPeers",
        "excludeLinksFromLockfile",
        "lockfileIncludeTarballUrl",
    ];
    const DEPENDENCIES: [&str; 4] = [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ];
    const IMPORTER: [&str; 5] = [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
        "skippedOptionalDependencies",
    ];
    const PACKAGE: [&str; 10] = [
        "resolution",
        "engines",
        "cpu",
        "os",
        "libc",
        "deprecated",
        "hasBin",
        "peerDependencies",
        "peerDependenciesMeta",
        "bundledDependencies",
    ];
    const SNAPSHOT: [&str; 7] = [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
        "transitivePeerDependencies",
        "optional",
        "bundledDependencies",
    ];
    // npm names never start with `.` or `_`, and `.` or `..` would be a path.
    let part_ok = |s: &str| {
        !s.is_empty()
            && !s.starts_with(['.', '_'])
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._~-".contains(c))
    };
    let name_ok = |name: &str| match name.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, rest)| part_ok(scope) && part_ok(rest)),
        None => part_ok(name),
    };
    // The release, then an optional peer suffix such as `(react@18.2.0)`.
    let version_ok = |version: &str| {
        let (release, peers) = version.split_once('(').unwrap_or((version, ""));
        release.starts_with(|c: char| c.is_ascii_digit())
            && release
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".+-".contains(c))
            && peers
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._~-@/+() ".contains(c))
    };
    let specifier_ok = |specifier: &str| {
        !specifier.is_empty()
            && specifier
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".^~<>=|*+- ".contains(c))
    };
    // `name@version` with the peer suffix dropped: the key of a package entry.
    let package_key = |name: &str, version: &str| {
        (name_ok(name) && version_ok(version))
            .then(|| format!("{name}@{}", version.split('(').next().unwrap_or(version)))
    };
    let only_fields = |entry: &Value, fields: &[&str]| {
        entry
            .as_table()
            .is_some_and(|entry| entry.keys().all(|key| fields.contains(&key.as_str())))
    };
    let is_name = |value: &Value| value.as_str().is_some_and(name_ok);
    let names = |value: &Value| {
        value
            .as_array()
            .is_some_and(|names| names.iter().all(is_name))
    };
    // aube reads `os`, `cpu` and `libc` as one string or a list of them.
    let strings = |value: &Value| match value {
        Value::String(_) => true,
        Value::Array(values) => values.iter().all(Value::is_str),
        _ => false,
    };
    let string_values = |value: &Value| {
        value
            .as_table()
            .is_some_and(|table| table.values().all(Value::is_str))
    };
    let optional =
        |entry: &Value, field: &str, ok: &dyn Fn(&Value) -> bool| entry.get(field).is_none_or(ok);
    // `true` bundles the snapshot's dependencies, which are checked as names.
    let bundled_ok = |entry: &Value| {
        optional(entry, "bundledDependencies", &|bundled| {
            bundled.is_bool() || names(bundled)
        })
    };
    let graph = &lock.graph;
    let table = |name: &str| graph.get(name).and_then(Value::as_table);
    let (Some(importers), Some(packages)) = (table("importers"), table("packages")) else {
        return false;
    };
    let has_package = |name: &str, version: &str| {
        package_key(name, version).is_some_and(|key| packages.contains_key(&key))
    };
    let split_key = |key: &str| -> Option<(String, String)> {
        let release = key.split('(').next().unwrap_or(key);
        let (name, version) = release.rsplit_once('@')?;
        let peers = &key[release.len()..];
        version_ok(&format!("{version}{peers}")).then(|| (name.to_string(), version.to_string()))
    };
    let package_ok = |package: &Value| {
        only_fields(package, &PACKAGE)
            && package
                .get("resolution")
                .and_then(Value::as_table)
                .is_some_and(|resolution| {
                    resolution.len() == 1
                        && resolution
                            .get("integrity")
                            .and_then(Value::as_str)
                            .is_some_and(|integrity| !integrity.is_empty())
                })
            && optional(package, "engines", &string_values)
            && ["cpu", "os", "libc"]
                .iter()
                .all(|field| optional(package, field, &strings))
            && optional(package, "deprecated", &Value::is_str)
            && optional(package, "hasBin", &Value::is_bool)
            // A peer range is a range, as an importer's specifier is: a `link:`,
            // `npm:` alias or tarball there would not resolve from the registry.
            && optional(package, "peerDependencies", &|peers| {
                peers.as_table().is_some_and(|t| {
                    t.iter()
                        .all(|(k, v)| name_ok(k) && v.as_str().is_some_and(specifier_ok))
                })
            })
            && optional(package, "peerDependenciesMeta", &|meta| {
                meta.as_table().is_some_and(|meta| {
                    meta.iter().all(|(name, meta)| {
                        name_ok(name)
                            && only_fields(meta, &["optional"])
                            && optional(meta, "optional", &Value::is_bool)
                    })
                })
            })
            && bundled_ok(package)
    };
    graph.keys().all(|key| SECTIONS.contains(&key.as_str()))
        && graph
            .get("lockfileVersion")
            .is_none_or(|version| version.is_str() || version.is_integer() || version.is_float())
        && graph.get("settings").is_none_or(|settings| {
            settings.as_table().is_some_and(|settings| {
                settings
                    .iter()
                    .all(|(key, value)| SETTINGS.contains(&key.as_str()) && value.is_bool())
            })
        })
        && graph.get("time").is_none_or(string_values)
        && packages.iter().all(|(key, package)| {
            split_key(key).is_some_and(|(name, version)| has_package(&name, &version))
                && package_ok(package)
        })
        // A tool installs into one prefix, the `.` importer. aube reads any
        // other importer key as a workspace directory relative to that
        // prefix, such as `..`.
        && importers.iter().all(|(key, importer)| {
            key == "."
                && only_fields(importer, &IMPORTER)
                && IMPORTER.iter().all(|section| {
                    importer
                        .get(section)
                        .is_none_or(|deps| match deps.as_table() {
                            Some(deps) => deps.iter().all(|(name, dep)| {
                                let field = |field: &str| dep.get(field).and_then(Value::as_str);
                                // A skipped optional dependency is installed from nowhere:
                                // aube writes the `0.0.0` placeholder for its version and
                                // reads only the specifier back.
                                let dep_version_ok = |version: &str| match *section {
                                    "skippedOptionalDependencies" => {
                                        name_ok(name) && version_ok(version)
                                    }
                                    _ => has_package(name, version),
                                };
                                only_fields(dep, &["specifier", "version"])
                                    && field("specifier").is_some_and(specifier_ok)
                                    && field("version").is_some_and(dep_version_ok)
                            }),
                            None => false,
                        })
                })
        })
        && graph.get("snapshots").is_none_or(|snapshots| {
            snapshots.as_table().is_some_and(|snapshots| {
                snapshots.iter().all(|(key, snapshot)| {
                    split_key(key).is_some_and(|(name, version)| has_package(&name, &version))
                        && only_fields(snapshot, &SNAPSHOT)
                        && optional(snapshot, "optional", &Value::is_bool)
                        && optional(snapshot, "transitivePeerDependencies", &names)
                        && bundled_ok(snapshot)
                        && DEPENDENCIES.iter().all(|section| {
                            snapshot
                                .get(section)
                                .is_none_or(|deps| match deps.as_table() {
                                    Some(deps) => deps.iter().all(|(name, version)| {
                                        version
                                            .as_str()
                                            .is_some_and(|version| has_package(name, version))
                                    }),
                                    None => false,
                                })
                        })
                })
            })
        })
}

fn read_lockfile_for(config: &Config, path: &Path) -> Arc<Lockfile> {
    warn_outdated_lockfiles(config);
    let monorepo_root = config.monorepo_lockfile_root();
    let (lockfile_path, _is_local) = lockfile_path_for_config(path, monorepo_root.as_deref());
    let legacy_path = monorepo_root
        .as_deref()
        .and_then(|root| legacy_lockfile_path_for_config(path, root));

    let discovery = config.lockfile_discovery(|| derive_lockfile_discovery(config));
    read_lockfile_at(
        &discovery.single_lockfiles,
        lockfile_path,
        legacy_path,
        None,
        |path| lockfile_is_trusted(config, path),
    )
}

/// Read the lockfile at `path` uncached, merged with the legacy monorepo
/// lockfiles that migrate into it. Each is reduced to what it may decide
/// unless its own config is trusted ([`Lockfile::drop_what_needs_trust`]).
pub fn read_lockfile_as_trusted(config: &Config, path: &Path) -> Result<Lockfile> {
    read_lockfile_with_task_view(config, config, path, None)
}

/// An inherited task resolves packages against its owner's config hierarchy.
/// Only the calling view holds the resolved task map. Keep all trust and
/// lock location checks in the owner's view.
pub(crate) fn read_lockfile_with_task_view(
    config: &Config,
    task_view: &Config,
    path: &Path,
    activation_project: Option<&str>,
) -> Result<Lockfile> {
    let read = |source: &Path, must_exist: bool| -> Result<Option<Lockfile>> {
        let mut lockfile = match Lockfile::read_if_present(source)? {
            Some(lockfile) => lockfile,
            None if must_exist => return Ok(None),
            None => Lockfile::default(),
        };
        if !lockfile_is_trusted(config, source) {
            // Only the in-memory view of a non-shared local lock is
            // host-specific. Publication reopens the complete file.
            if is_local_config(source) && config.monorepo_lockfile_root().is_none() {
                lockfile.retain_host_packages();
            }
            // Project activation doesn't discover tasks. Check only its own
            // group, which is still unprefixed in legacy child locks. Full
            // reads and writes always validate every group together.
            if let Some(id) = activation_project {
                let wanted = if source == path { id } else { "project" };
                for groups in lockfile.native_packages.values_mut() {
                    groups.retain(|key, _| key == wanted);
                }
            }
            // A child inheriting local packages owns a local package lock
            // without a matching local config beside it. Only the native
            // entries can inherit trust from the contributing configs.
            let native = native_packages::trusted_inherited_local(
                config,
                task_view,
                source,
                &lockfile.native_packages,
            )
            .then(|| std::mem::take(&mut lockfile.native_packages));
            lockfile.drop_what_needs_trust(source);
            if let Some(native) = native {
                lockfile.native_packages = native;
            }
        }
        Ok(Some(lockfile))
    };
    // Publication and rollback both move sources. A partial refresh can
    // miss a restored child, so retry the entire view on a membership change
    // or if a source disappears while being read.
    let sources = || -> Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        for (source, target) in monorepo_lockfile_migration_paths(config) {
            if target == path && !skip_config_on_share(&source) && source.try_exists()? {
                paths.push(source);
            }
        }
        Ok(paths)
    };
    let mut before = sources()?;
    for _ in 0..3 {
        let mut lockfile = read(path, false)?.unwrap_or_default();
        let mut children = Vec::with_capacity(before.len());
        let mut source_vanished = false;
        for source in &before {
            match read(source, true)? {
                Some(child) => children.push(child),
                None => {
                    source_vanished = true;
                    break;
                }
            }
        }
        let after = sources()?;
        if !source_vanished && before == after {
            for (source, child) in before.iter().zip(children) {
                merge_legacy_lockfile(&mut lockfile, child, source, config)?;
            }
            return Ok(lockfile);
        }
        before = after;
    }
    bail!(
        "lockfile migration changed while reading {}, retry the command",
        display_path(path)
    )
}

/// Read the lockfile at `lockfile_path`, merged with a legacy monorepo
/// lockfile. Unless `trusted` says so, it is reduced to what a lockfile may
/// decide before its config is trusted ([`Lockfile::drop_what_needs_trust`]).
/// `trusted` is only asked on a cache miss: it costs a scan of the config
/// paths, and lookups ask for the same lockfile once per tool. A legacy file's
/// plugin pins need it to be trusted itself.
fn read_lockfile_at(
    cache: &Mutex<SingleLockfiles>,
    lockfile_path: PathBuf,
    legacy_path: Option<PathBuf>,
    stub: Option<&Path>,
    trusted: impl Fn(&Path) -> bool,
) -> Arc<Lockfile> {
    let cache_key = SingleLockfileKey {
        primary: lockfile_path.clone(),
        legacy: legacy_path.clone(),
        stub: stub.map(Path::to_owned),
    };
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    let generation = CACHE_GENERATION.load(Ordering::SeqCst);
    if cache.generation != generation {
        cache.by_path.clear();
        cache.generation = generation;
    }
    if let Some(cached) = cache.by_path.get(&cache_key) {
        return Arc::clone(cached);
    }

    let primary_exists = lockfile_exists(&lockfile_path);
    let mut lockfile = read_parsed_lockfile(&lockfile_path)
        .unwrap_or_else(|err| Arc::new(handle_lockfile_read_error(err, &lockfile_path)));
    if let Some(legacy_path) = &legacy_path
        && let Err(err) = merge_legacy_lockfile_if_present(
            &mut lockfile,
            &lockfile_path,
            legacy_path,
            primary_exists,
            &trusted,
        )
    {
        warn!(
            "failed to read legacy monorepo lockfile {} (possible corruption): {err:?}",
            display_path(legacy_path)
        );
    }
    if !trusted(&lockfile_path) {
        Arc::make_mut(&mut lockfile).drop_what_needs_trust(&lockfile_path);
    }

    cache.by_path.insert(cache_key, Arc::clone(&lockfile));
    lockfile
}

pub(crate) fn read_lockfile_for_config_path(config: &Config, path: &Path) -> Lockfile {
    read_lockfile_for(config, path).as_ref().clone()
}

pub(crate) fn read_lockfile_for_tool_source(
    config: &Config,
    source: &ToolSource,
) -> Result<Lockfile> {
    warn_outdated_lockfiles(config);
    if let ToolSource::MiseToml(path) | ToolSource::MiseTomlDaemon(path) = source {
        return Ok(read_lockfile_for_config_path(config, path));
    }
    // A request no file owns (a CLI argument, a task tool, ...) takes its pin
    // from the merged lockfiles, so its dependency tables must come from there
    // too, or the pin names packages this read cannot find.
    if source.path().is_none() {
        return Ok(read_all_lockfiles(config).as_ref().clone());
    }

    let monorepo_root = config.monorepo_lockfile_root();
    let Some((lockfile_path, _)) =
        lockfile_path_for_tool_source_with_root(config, source, monorepo_root.as_deref())
    else {
        return Ok(Lockfile::default());
    };
    if Settings::get().lockfile_enabled()
        && matches!(source, ToolSource::ToolStub(_))
        && !config
            .lockfile_discovery(|| derive_lockfile_discovery(config))
            .outdated_warning_suppressed
            .load(Ordering::Relaxed)
    {
        warn_outdated_lockfile(
            &lockfile_path,
            "run `mise lock --upgrade` from its config directory",
        );
    }
    let legacy_path = monorepo_root
        .as_deref()
        .and_then(|_| lockfile_path_for_tool_source_with_root(config, source, None))
        .map(|(path, _)| path)
        .filter(|path| path != &lockfile_path);

    // A stub run from elsewhere reads the lockfile of a config that is not
    // loaded, so that config's trust decides.
    let stub = match source {
        ToolSource::ToolStub(stub) => Some(stub.as_path()),
        _ => None,
    };
    let trusted = |path: &Path| {
        lockfile_is_trusted(config, path)
            || !Settings::safe_mode()
                && stub
                    .and_then(tool_stub_config)
                    .is_some_and(|(config_path, _)| {
                        crate::config::config_file::is_path_trusted(&config_path)
                    })
    };
    let discovery = config.lockfile_discovery(|| derive_lockfile_discovery(config));
    Ok(read_lockfile_at(
        &discovery.single_lockfiles,
        lockfile_path,
        legacy_path,
        stub,
        trusted,
    )
    .as_ref()
    .clone())
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct AmbiguousRequestBinding(String);

/// `legacy_options_fallback` lets a backend whose options describe the writing
/// host (see `Backend::lockfile_options_are_host_specific`) fall back to an
/// entry written before those options existed. The version pin is honored — it
/// is the only record of what this project resolved to — but the artifact data
/// is dropped, since there's no way to tell which variant it describes.
///
/// `alias_resolved` marks `prefix` as an alias's current meaning (`lts` ->
/// `26`). A version 0 lockfile records no request bindings, so once the alias
/// moves its pin no longer matches; the tool's only entry is then taken as the
/// pin, as a binding would have recorded it.
pub(crate) struct LockedVersionQuery<'a> {
    pub(crate) request: &'a ToolRequest,
    pub(crate) short: &'a str,
    pub(crate) specifier: &'a str,
    pub(crate) prefix: &'a str,
    pub(crate) require_prefix_boundary: bool,
    pub(crate) alias_resolved: bool,
    pub(crate) request_options: &'a BTreeMap<String, String>,
    pub(crate) legacy_options_fallback: bool,
    pub(crate) backend: Option<&'a dyn Backend>,
    pub(crate) selection_options: &'a ToolVersionOptions,
    /// The platform whose lock options select the entry: the current one,
    /// except for `mise lock --check` on another platform.
    pub(crate) target: &'a PlatformTarget,
}

pub(crate) fn get_locked_version(
    config: &Config,
    query: LockedVersionQuery<'_>,
) -> Result<Option<LockfileTool>> {
    let LockedVersionQuery {
        request,
        short,
        specifier,
        prefix,
        require_prefix_boundary,
        alias_resolved,
        request_options,
        legacy_options_fallback,
        backend,
        selection_options,
        target,
    } = query;
    let settings = Settings::get();
    if !settings.lockfile_enabled() {
        return Ok(None);
    }

    let Some(source) = request.lockfile_source() else {
        return Ok(None);
    };
    let mut merged = false;
    let shared_lockfile = reads_shared_monorepo_lockfile(config, source);
    let lockfile = match source {
        ToolSource::MiseToml(path) => {
            trace!(
                "[{short}@{prefix}] reading lockfile for {}",
                display_path(path)
            );
            read_lockfile_for(config, path)
        }
        source if source.path().is_some() => {
            Arc::new(read_lockfile_for_tool_source(config, source)?)
        }
        _ => {
            trace!("[{short}@{prefix}] reading all lockfiles");
            merged = true;
            read_all_lockfiles(config)
        }
    };

    let binding_options = |tool: &LockfileTool| -> Result<_> {
        // A shorthand may discover another scope's backend before its owning
        // config is known; interpret each pin using its recorded backend
        if !request.ba().has_explicit_backend()
            && let Some(full) = &tool.backend
        {
            // Keep the recorded identifier explicit through alias normalization
            let Some(backend) =
                backend::arg_to_backend(BackendArg::new(full.clone(), Some(full.clone())))
            else {
                return Ok(None);
            };
            if backend::is_disabled_backend_type(&backend.get_type()) {
                return Ok(None);
            }
            // The registry's options are for the backend it chose. Another
            // backend would read them as its own settings and never match.
            let options = if !request.registry_options_are_not_for(full) {
                backend.lockfile_options(request, target)?
            } else {
                backend.lockfile_options(&request.without_registry_options(), target)?
            };
            return Ok(Some((
                options,
                backend.lockfile_options_are_host_specific(),
            )));
        }
        Ok(Some((request_options.clone(), legacy_options_fallback)))
    };
    let lookup = |lockfile: &Lockfile| -> Result<Option<LockfileTool>> {
        if let Some(tools) = lockfile.tools_for(short) {
            if lockfile.uses_request_bindings() {
                let (matching, binding_error) =
                    matching_request_bindings(lockfile, short, specifier, |tool| {
                        Ok(binding_options(tool)?
                            .is_some_and(|(options, _)| tool.options == options))
                    });
                match matching.as_slice() {
                    [] => {}
                    [found] => {
                        trace!("[{short}@{specifier}] found {} in lockfile", found.version);
                        return Ok(Some((*found).clone()));
                    }
                    _ => {
                        bail!(AmbiguousRequestBinding(format!(
                            "lockfile contains multiple resolutions for {short}@{specifier} with the same options"
                        )))
                    }
                }

                let (legacy, legacy_error) =
                    matching_request_bindings(lockfile, short, specifier, |tool| {
                        Ok(
                            binding_options(tool)?.is_some_and(|(options, allow_fallback)| {
                                allow_fallback && !options.is_empty() && tool.options.is_empty()
                            }),
                        )
                    });
                match legacy.as_slice() {
                    [] => {}
                    [found] => {
                        trace!(
                            "[{short}@{specifier}] found {} in lockfile without options, keeping the version pin and dropping its artifact data",
                            found.version
                        );
                        return Ok(binding_options(found)?.map(|(options, _)| {
                            lockfile_tool_with_request_options(found, &options)
                        }));
                    }
                    _ => bail!(AmbiguousRequestBinding(format!(
                        "lockfile contains multiple optionless resolutions for {short}@{specifier}"
                    ))),
                }

                // Mixed-format monorepo migration can temporarily place legacy
                // entries without bindings in a version-1 file. Keep those pins
                // reachable until a successful full format upgrade binds them.
                let version_matches = |v: &LockfileTool| {
                    v.specifiers.is_empty()
                        && lockfile_version_matches(prefix, &v.version)
                        && (!require_prefix_boundary
                            || lockfile_version_matches_prefix_boundary(prefix, &v.version))
                };
                let matching = tools
                    .iter()
                    .filter(|v| version_matches(v) && &v.options == request_options)
                    .collect_vec();
                if let Some(found) =
                    select_unbound_lockfile_tool(matching, backend, selection_options)?
                {
                    trace!(
                        "[{short}@{specifier}] found legacy unbound {} in versioned lockfile",
                        found.version
                    );
                    return Ok(Some(found.clone()));
                }
                if legacy_options_fallback && !request_options.is_empty() {
                    let matching = tools
                        .iter()
                        .filter(|v| version_matches(v) && v.options.is_empty())
                        .collect_vec();
                    if let Some(found) =
                        select_unbound_lockfile_tool(matching, backend, selection_options)?
                    {
                        trace!(
                            "[{short}@{specifier}] found legacy unbound {} without options in versioned lockfile",
                            found.version
                        );
                        return Ok(Some(lockfile_tool_with_request_options(
                            found,
                            request_options,
                        )));
                    }
                }
                // A stale backend's options must not hide a valid binding or legacy
                // pin, but its error remains useful when none of those matches exist.
                if let Some(err) = binding_error.or(legacy_error) {
                    return Err(err);
                }
                return Ok(None);
            }
            let version_matches = |v: &LockfileTool| {
                lockfile_version_matches(prefix, &v.version)
                    && (!require_prefix_boundary
                        || lockfile_version_matches_prefix_boundary(prefix, &v.version))
            };
            // Filter by version prefix and options
            let mut matching: Vec<_> = tools
                .iter()
                .filter(|v| version_matches(v) && &v.options == request_options)
                .collect();

            // Only sort when prefix is "latest" and we have multiple matches
            // This is expensive, so avoid it for specific version prefixes
            if prefix == "latest" && matching.len() > 1 {
                matching.sort_by(|a, b| cmp_lockfile_versions_newest_first(&a.version, &b.version));
            }

            if let Some(found) = matching.first() {
                trace!("[{short}@{prefix}] found {} in lockfile", found.version);
                return Ok(Some((*found).clone()));
            }

            if legacy_options_fallback && !request_options.is_empty() {
                let mut legacy: Vec<_> = tools
                    .iter()
                    .filter(|v| version_matches(v) && v.options.is_empty())
                    .collect();
                if prefix == "latest" && legacy.len() > 1 {
                    legacy
                        .sort_by(|a, b| cmp_lockfile_versions_newest_first(&a.version, &b.version));
                }
                if let Some(found) = legacy.first() {
                    trace!(
                        "[{short}@{prefix}] found {} in lockfile without options, keeping the version pin and dropping its artifact data",
                        found.version
                    );
                    return Ok(Some(lockfile_tool_with_request_options(
                        found,
                        request_options,
                    )));
                }
            }

            // A merged view or a shared lockfile mixes other configs' pins,
            // so only a lockfile of the request's own config can say its lone
            // entry is this pin.
            if alias_resolved && !merged && !shared_lockfile {
                // As with bindings, a request naming its backend only takes
                // that backend's entry
                let backend_matches = |v: &LockfileTool| {
                    !request.ba().has_explicit_backend()
                        || v.backend
                            .as_ref()
                            .is_none_or(|b| *b == request.ba().stored_full())
                };
                let exact = tools
                    .iter()
                    .filter(|v| backend_matches(v) && &v.options == request_options)
                    .collect_vec();
                if let [found] = exact.as_slice() {
                    trace!(
                        "[{short}@{specifier}] {prefix} is not in the lockfile, using its only entry {}",
                        found.version
                    );
                    return Ok(Some((*found).clone()));
                }
                // Several exact entries already leave the alias ambiguous
                if exact.is_empty()
                    && legacy_options_fallback
                    && !request_options.is_empty()
                    && let [found] = tools
                        .iter()
                        .filter(|v| backend_matches(v) && v.options.is_empty())
                        .collect_vec()
                        .as_slice()
                {
                    trace!(
                        "[{short}@{specifier}] {prefix} is not in the lockfile, using its only entry {} without options and dropping its artifact data",
                        found.version
                    );
                    return Ok(Some(lockfile_tool_with_request_options(
                        found,
                        request_options,
                    )));
                }
            }
        }
        Ok(None)
    };

    // Before 2026.12.3 a `pipx:` backend got none of the registry's default
    // options, so its entries were recorded without them. Such a pin still
    // names its version; what was resolved for it without the defaults does not
    // apply anymore.
    remove_by!("2027.12.0", "pipx-lock-without-registry-options");
    let recorded_without_defaults = |tool: &LockfileTool| -> Result<_> {
        if !tool
            .backend
            .as_deref()
            .is_some_and(|full| full.starts_with("pipx:"))
        {
            return Ok(None);
        }
        let (Some((options, _)), Some(backend)) = (binding_options(tool)?, backend) else {
            return Ok(None);
        };
        let without = backend.lockfile_options(&request.without_registry_options(), target)?;
        Ok((tool.options == without && without != options).then_some(options))
    };
    let adopt_defaults = |lockfile: &Lockfile| -> Result<Option<Lockfile>> {
        let mut adopted = Vec::new();
        for (index, tool) in lockfile.tools_for(short).into_iter().flatten().enumerate() {
            if let Some(options) = recorded_without_defaults(tool)? {
                adopted.push((index, options));
            }
        }
        if adopted.is_empty() {
            return Ok(None);
        }
        let mut lockfile = lockfile.clone();
        if let Some(tools) = lockfile.tools_for_mut(short) {
            for (index, options) in adopted {
                let mut tool = lockfile_tool_with_request_options(&tools[index], &options);
                tool.uv = None;
                tools[index] = tool;
            }
        }
        Ok(Some(lockfile))
    };
    // Only a miss looks again, so an entry with the defaults always wins.
    let lookup = |lockfile: &Lockfile| -> Result<Option<LockfileTool>> {
        if let Some(found) = lookup(lockfile)? {
            return Ok(Some(found));
        }
        match adopt_defaults(lockfile)? {
            Some(adopted) => lookup(&adopted),
            None => Ok(None),
        }
    };

    match lookup(lockfile.as_ref()) {
        Err(err) if merged && err.downcast_ref::<AmbiguousRequestBinding>().is_some() => {
            // Nested configs pinning different versions make the merged view
            // ambiguous. The nearest lockfile that decides the request wins.
            match nearest_lockfile_decision(&read_lockfiles_by_precedence(config), lookup)? {
                Some(found) => {
                    trace!("[{short}@{specifier}] ambiguous across lockfiles, using the nearest");
                    Ok(Some(found))
                }
                None => Err(err),
            }
        }
        result => result,
    }
}

/// Whether `source` reads a monorepo root lockfile, which holds every
/// subproject's pins. A tool stub uses its own monorepo root, not the one of
/// the directory it runs from.
fn reads_shared_monorepo_lockfile(config: &Config, source: &ToolSource) -> bool {
    let (lockfile_path, monorepo_root) = match source {
        ToolSource::ToolStub(stub) => {
            let Some((config_path, root)) = tool_stub_config(stub) else {
                return false;
            };
            (
                lockfile_path_for_config(&config_path, root.as_deref()).0,
                root,
            )
        }
        _ => {
            let root = config.monorepo_lockfile_root();
            let Some((path, _)) =
                lockfile_path_for_tool_source_with_root(config, source, root.as_deref())
            else {
                return false;
            };
            (path, root)
        }
    };
    monorepo_root.is_some_and(|root| {
        lockfile_path.parent() == Some(&crate::config::monorepo_lockfile_dir(&root))
    })
}

/// The first lockfile, nearest config first, whose lookup decides the request.
/// Lockfiles that are ambiguous on their own are skipped.
fn nearest_lockfile_decision<T>(
    lockfiles: &[impl std::borrow::Borrow<Lockfile>],
    mut lookup: impl FnMut(&Lockfile) -> Result<Option<T>>,
) -> Result<Option<T>> {
    for lockfile in lockfiles {
        match lookup(lockfile.borrow()) {
            Ok(Some(found)) => return Ok(Some(found)),
            Ok(None) => {}
            // A lockfile that is itself ambiguous decides nothing; a farther
            // one may still pin the request clearly.
            Err(err) if err.downcast_ref::<AmbiguousRequestBinding>().is_some() => {}
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

/// Return the revision of the lockfile that applies to this request.
///
/// This mirrors the source selection in [`get_locked_version`] so installers
/// can enforce revision-specific metadata requirements without changing the
/// behavior of legacy lockfiles.
pub(crate) fn version_for_request(config: &Config, request: &ToolRequest) -> Result<Option<u32>> {
    if !Settings::get().lockfile_enabled() {
        return Ok(None);
    }
    let Some(source) = request.lockfile_source() else {
        return Ok(None);
    };
    let lockfile = match source {
        ToolSource::MiseToml(path) => read_lockfile_for(config, path),
        source if source.path().is_some() => {
            Arc::new(read_lockfile_for_tool_source(config, source)?)
        }
        _ => read_all_lockfiles(config),
    };
    let Some(entry) = request.lockfile_resolve(config)? else {
        return Ok(None);
    };
    Ok(Some(
        lockfile.entry_lockfile_version(&request.ba().short, &entry),
    ))
}

/// Whether `tv` is a command-line request that no lockfile will record, such as
/// `mise exec tool@version` or `mise install tool@version`. Only the commands
/// that mark a request as recorded write an argument to a lockfile.
///
/// A dependency graph is part of the install directory's name, and later
/// lookups only learn of it from the lockfile. So such a request must not take
/// on a graph from the entry it overrides, or from `lockfile = true`: what it
/// installs would be missing right away.
pub(crate) fn is_one_off_request(tv: &ToolVersion) -> bool {
    !tv.resolved_from_lockfile()
        && matches!(tv.request.source(), ToolSource::Argument)
        && !matches!(tv.request.lockfile_scope(), LockfileScope::Recorded(_))
}

/// Whether generate mode records a dependency graph for `tv` once it is
/// installed, in a lockfile that already exists.
///
/// That pass adds a graph to every `npm:` and `pypi:` entry it writes, and a
/// graph is part of the install directory's name. The installer has to resolve
/// it first, or what it installs is missing as soon as the lockfile is written.
/// Creating a project lockfile is the callers' `lockfile = true` rule.
pub(crate) fn generation_will_lock_graph(config: &Config, tv: &ToolVersion) -> Result<bool> {
    let settings = Settings::get();
    if tv.resolved_from_lockfile()
        || !settings.lockfile_enabled()
        || !settings.generate_lockfiles()
        || settings.locked
    {
        return Ok(false);
    }
    // Only tools a config file declares are locked: not arguments, and tool
    // stubs keep their own entries.
    // The request's own source, not `lockfile_source`: an argument that
    // overrides a configured tool borrows that tool's lockfile to read from.
    let source @ (ToolSource::MiseToml(_)
    | ToolSource::MiseTomlDaemon(_)
    | ToolSource::IdiomaticVersionFile(_)) = tv.request.source()
    else {
        return Ok(false);
    };
    // `mise use` installs before it saves a new config file, and the lock pass
    // that follows applies the policy of that file's root.
    if source.path().is_some_and(|path| {
        crate::config::tool_config_locked_once_saved(&config.config_files, path)
    }) {
        return Ok(false);
    }
    let Some((path, _)) = lockfile_path_for_tool_source(config, source) else {
        return Ok(false);
    };
    Ok(generate::has_previous_file(config, &path)
        && read_lockfile_for_tool_source(config, source)?.lockfile_version() >= 2)
}

fn matching_request_bindings<'a>(
    lockfile: &'a Lockfile,
    short: &str,
    specifier: &str,
    mut matches_options: impl FnMut(&LockfileTool) -> Result<bool>,
) -> (Vec<&'a LockfileTool>, Option<Report>) {
    let mut matching = Vec::new();
    let mut first_error = None;
    for tool in lockfile.tools_for(short).into_iter().flatten() {
        if !tool.specifiers.contains(specifier) {
            continue;
        }
        match matches_options(tool) {
            Ok(true) => matching.push(tool),
            Ok(false) => {}
            Err(err) => {
                first_error.get_or_insert(err);
            }
        }
    }
    (matching, first_error)
}

/// Newest-first ordering for the lockfile entries that all satisfy one
/// `latest` request.
///
/// The version string is a tie-break, not decoration. It guarantees a
/// deterministic order when a parser considers distinct opaque versions
/// equivalent. This originally worked around `versions` v7 treating `3.7b`
/// and `3.7c` as equal (fosskers/rs-versions#39); `install_state` breaks ties
/// the same way.
///
/// Two identical strings still compare `Equal`, which leaves the stable sort to
/// keep duplicate entries in the order they were read.
///
/// Deliberately not `Backend::version_order`, which is what the versioned
/// branch delegates to. That enum has two variants and neither answers this
/// better:
///
/// - `Source` means "the order the source listed them". The source here is
///   `merge_tool_entries`, which writes entries sorted by the version *string*,
///   so taking the end of that list answers `1.9.0` for a pair of `1.9.0` and
///   `1.10.0`.
/// - `Semver` parks everything `semver::Version` cannot parse ahead of
///   everything it can, in that same lexicographic order, so it answers `1.9b`
///   for a pair of `1.9b` and `1.10b`. Where it does order, `Versioning` agrees
///   with it: `Versioning::new` reaches for `SemVer` first.
fn cmp_lockfile_versions_newest_first(a: &str, b: &str) -> std::cmp::Ordering {
    (crate::semver::version_sort_key(b), b).cmp(&(crate::semver::version_sort_key(a), a))
}

fn select_unbound_lockfile_tool<'a>(
    matching: Vec<&'a LockfileTool>,
    backend: Option<&dyn Backend>,
    selection_options: &ToolVersionOptions,
) -> Result<Option<&'a LockfileTool>> {
    let Some(backend) = backend else {
        return Ok(matching.first().copied());
    };
    Ok(backend
        .version_order(selection_options)?
        .order_by(matching, |tool| tool.version.as_str())
        .last()
        .copied())
}

/// Lock entry options as a lockfile records them, without credentials.
///
/// A lockfile is committed, and the options are rendered config values, so a
/// token templated in from the environment would otherwise be written in
/// clear. The userinfo of every URL is removed, as is the value of an npm
/// credential setting (`--//host/:_authToken=`, `--_auth=`, `--_password=`).
/// Options read from a lockfile get the same treatment, so an entry an older
/// mise wrote with credentials still matches, and is rewritten without them.
pub(crate) fn strip_lock_options_credentials(
    options: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    options
        .into_iter()
        .map(|(key, value)| {
            let value = strip_lock_option_credentials(&value);
            (key, value)
        })
        .collect()
}

/// The name of the first query parameter, of any URL in `text`, whose name
/// says it carries a credential (`token`, `access_token`, `key`, `sig`,
/// `X-Amz-Signature`, ...). Names alone decide, so a templated value is caught
/// whatever it rendered to.
pub(crate) fn credential_query_param(text: &str) -> Option<String> {
    // Names are compared decoded: `api%5Fkey` is `api_key`.
    mise_util::redactions::url_query_param_names(text)
        .into_iter()
        .find(|name| mise_util::redactions::is_credential_query_param(name))
}

/// One option value without credentials, as `mise.lock` records it. Install
/// manifests and install identities record options through this too.
pub(crate) fn strip_lock_option_credentials(value: &str) -> String {
    let value = mise_util::redactions::strip_url_credentials_in_value(value);
    // An npm credential setting is masked as the installer reads it: split into
    // shell words the way `npm_args` is, so a value made of quoted and unquoted
    // parts (`--_authToken="npm_"suffix`) is one word and goes whole, and so
    // does the value of `--_authToken <value>`.
    let setting = regex!(r"^(--(?:\S*:)?_(?:auth|authToken|password))(=.*)?$");
    let Ok(words) = shell_words::split(&value) else {
        // Not valid shell words, so there are no word boundaries to trust (an
        // unbalanced quote may span the secret); mask everything from the first
        // credential setting on. If that leaves valid shell words, mask those
        // too, so a second pass gives the same result.
        let Some(found) = regex!(r"--(?:\S*:)?_(?:auth|authToken|password)\b").find(&value) else {
            return value.into_owned();
        };
        let masked = format!("{}=[redacted]", &value[..found.end()]);
        return if shell_words::split(&masked).is_ok() {
            strip_lock_option_credentials(&masked)
        } else {
            masked
        };
    };
    let mut masked = false;
    let mut mask_next = false;
    let words: Vec<String> = words
        .into_iter()
        .map(|word| {
            if std::mem::take(&mut mask_next) {
                masked = true;
                return "[redacted]".to_string();
            }
            match setting.captures(&word) {
                Some(captures) if captures.get(2).is_some() => {
                    masked = true;
                    format!("{}=[redacted]", &captures[1])
                }
                Some(_) => {
                    mask_next = true;
                    word
                }
                None => word,
            }
        })
        .collect();
    if masked {
        shell_words::join(words)
    } else {
        value.into_owned()
    }
}

/// The entry of `entries` that the lookup ([`get_locked_version`]) took an
/// entry it found for `version`, `backend` and `options` from. The lookup
/// hands back an entry recorded without options under the request's options
/// ([`lockfile_tool_with_request_options`]) when no entry has the request's
/// options, so that is the entry when none has `options`.
fn stored_entry_of<'a>(
    entries: &'a [LockfileTool],
    version: &str,
    backend: Option<&str>,
    options: &BTreeMap<String, String>,
) -> Option<&'a LockfileTool> {
    let same = |tool: &&LockfileTool| tool.version == version && tool.backend.as_deref() == backend;
    let mut candidates = entries.iter().filter(same);
    candidates
        .clone()
        .find(|tool| tool.options == *options)
        .or_else(|| candidates.find(|tool| tool.options.is_empty()))
}

/// `found`, an entry recorded without options, as the lookup hands it to a
/// request with `request_options` ([`stored_entry_of`] finds it again).
fn lockfile_tool_with_request_options(
    found: &LockfileTool,
    request_options: &BTreeMap<String, String>,
) -> LockfileTool {
    let mut found = found.clone();
    found.options = request_options.clone();
    found.platforms = found
        .platforms
        .into_iter()
        .map(|(key, info)| (key, info.without_artifact_data()))
        .filter(|(_, info)| !info.is_empty())
        .collect();
    found
}
fn lockfile_version_matches(prefix: &str, version: &str) -> bool {
    prefix == "latest" || strip_leading_v(version).starts_with(strip_leading_v(prefix))
}

/// Boundary-aware check applied additionally for `prefix:` requests: the
/// stored version must equal the prefix or continue with a version separator
/// right after it. This keeps a stale `10.0.0` entry from satisfying
/// `prefix:1` (which prefix resolution itself would never pick — it matches at
/// separator boundaries) and keeps an empty prefix from matching everything.
fn lockfile_version_matches_prefix_boundary(prefix: &str, version: &str) -> bool {
    let prefix = strip_leading_v(prefix);
    if prefix.is_empty() {
        return false;
    }
    match strip_leading_v(version).strip_prefix(prefix) {
        None => false,
        Some(rest) => rest.is_empty() || prefix.ends_with('-') || rest.starts_with(['.', '-', '+']),
    }
}

fn strip_leading_v(version: &str) -> &str {
    version
        .strip_prefix(['v', 'V'])
        .filter(|stripped| stripped.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .unwrap_or(version)
}

/// Every maximal dotted-number run in `s`, e.g. `1.56.1` or `2026.9.7`.
///
/// A run is a `\d+(\.\d+)+` sequence that does not continue a longer number on
/// either side, so `v1.56.1` and `go1.23.4` both yield their version while
/// `x86_64`, `sha256` and a bare date like `20260901` yield nothing. A trailing
/// `.` is fine (`v2.39.0.zip` yields `2.39.0`) because the extension cannot
/// extend the number.
fn dotted_number_runs(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut runs = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i;
        let mut dots = 0;
        while end < bytes.len() {
            if bytes[end].is_ascii_digit() {
                end += 1;
            } else if bytes[end] == b'.' && end + 1 < bytes.len() && bytes[end + 1].is_ascii_digit()
            {
                dots += 1;
                end += 1;
            } else {
                break;
            }
        }
        // A run that continues an existing number on the left is part of it.
        let joins_left = start > 0 && bytes[start - 1] == b'.';
        if dots > 0 && !joins_left {
            runs.push(&s[start..end]);
        }
        i = end.max(start + 1);
    }
    runs
}

/// Whether two dotted numbers name the same release.
///
/// Components are compared as numbers, not as text, so a zero-padded tag like
/// `1.02.0` still matches the version `1.2.0` rather than reading as a
/// different release. Either side may be a truncation of the other (`22.1` and
/// `22.1.0`), since a URL often carries a shorter form of the same version.
/// Leading zeros are stripped instead of parsed, so a component too long for an
/// integer cannot make this disagree by accident.
fn dotted_numbers_agree(a: &str, b: &str) -> bool {
    let mut a = a.split('.');
    let mut b = b.split('.');
    loop {
        match (a.next(), b.next()) {
            (Some(x), Some(y)) => {
                if x.trim_start_matches('0') != y.trim_start_matches('0') {
                    return false;
                }
            }
            // One side ran out, so it is a truncation of the other.
            _ => return true,
        }
    }
}

/// The dotted numbers in a URL path that identify which release it came from.
///
/// Exactly two positions qualify, because a dotted number anywhere else in a
/// path is just as likely to be an API version (`/api/1.0/`), a bucket or a
/// mirror layout as it is a release:
///
/// - the release tag of a forge download URL — `/releases/download/<tag>/…`,
///   `/releases/<tag>/downloads/…` and `/-/archive/<tag>/…`, where the segment
///   is the release by definition
/// - the artifact file name, where a version is named for the thing being
///   downloaded rather than for the route to it
///
/// Everything between the host and those positions is ignored.
fn release_identifiers(path: &str) -> Vec<String> {
    // Decode each segment on its own, after splitting: a tag is stored
    // percent-encoded (`cli%400.46.0`), and an encoded slash inside one
    // (`cli%2Fv1.2.3`) must stay part of that tag, not become a separator.
    let decoded: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| urlencoding::decode(s).map_or_else(|_| s.to_string(), |d| d.into_owned()))
        .collect();
    let segments: Vec<&str> = decoded.iter().map(String::as_str).collect();
    let mut found = Vec::new();
    let tag = segments
        .iter()
        .position(|s| *s == "releases")
        .and_then(|i| {
            if segments.get(i + 1) == Some(&"download") {
                segments.get(i + 2)
            } else {
                segments.get(i + 1)
            }
        })
        .or_else(|| {
            segments
                .iter()
                .position(|s| *s == "archive")
                .and_then(|i| segments.get(i + 1))
        });
    if let Some(tag) = tag {
        found.extend(dotted_number_runs(tag));
    }
    if let Some(name) = segments.last() {
        found.extend(dotted_number_runs(name));
    }
    found.into_iter().map(str::to_string).collect()
}

/// The releases a download URL names when they provably contradict `version`.
///
/// Returns `None` whenever the URL cannot settle the question, which is the
/// common case: the entry version is not a dotted number (a ref, a date,
/// `latest`), neither the release tag nor the file name carries a dotted number
/// (many assets are named only by platform), or one of them agrees with the
/// entry. A number that is merely somewhere in the path — `/api/1.0/`, a CDN
/// bucket, a date directory — is not a release identifier and never triggers
/// this, and neither does the host. Rejecting a valid locked install is worse
/// than missing an invalid one, so this is deliberately one-sided: it reports a
/// contradiction it can prove and stays quiet on anything ambiguous.
pub(crate) fn url_contradicts_version(version: &str, url: &str) -> Option<Vec<String>> {
    let version_runs = dotted_number_runs(version);
    if version_runs.is_empty() {
        return None;
    }
    // Strip the scheme and host so only the path is read, and drop any query
    // string or fragment.
    let path = url
        .split_once("://")
        .map_or(url, |(_, rest)| rest)
        .split(['?', '#'])
        .next()
        .unwrap_or_default();
    let path = &path[path.find('/')?..];
    let identifiers = release_identifiers(path);
    if identifiers.is_empty() {
        return None;
    }
    if identifiers
        .iter()
        .any(|u| version_runs.iter().any(|v| dotted_numbers_agree(u, v)))
    {
        return None;
    }
    Some(identifiers)
}

/// Refuse to install a tool whose locked download URL belongs to a different
/// release than the version the lockfile records for it.
///
/// Nothing downstream cross-checks the two: the install directory, the version
/// mise prints, and every `mise ls`/`mise exec` afterwards come from the
/// `version` field, while the bytes come from the URL. An entry whose `version`
/// was rewritten without refreshing its platform block therefore installs one
/// release under another's name and reports success, and `mise install` does not
/// repair it — so it survives every later run. Fail here instead, before
/// anything is downloaded.
///
/// Only the platform actually being installed is checked, and only when the URL
/// proves the contradiction (see [`url_contradicts_version`]).
pub(crate) fn ensure_locked_url_matches_version(
    tv: &ToolVersion,
    platform_key: &str,
) -> Result<()> {
    if !tv.resolved_from_lockfile() {
        return Ok(());
    }
    let Some(url) = tv
        .lock_platforms
        .get(platform_key)
        .and_then(|info| info.url.as_deref())
    else {
        return Ok(());
    };
    let Some(url_versions) = url_contradicts_version(&tv.version, url) else {
        return Ok(());
    };
    bail!(
        "{}@{} is locked to a download URL from {}:\n  {url}\n\
         Installing it would put {} on disk under the name {}. Either the \
         `version` field was rewritten without refreshing the \
         `[tools.{}.\"platforms.{platform_key}\"]` block, or a later release \
         dropped {platform_key} and left the old block behind. \
         Run `mise lock` to regenerate the entry; if it reports the entry as \
         skipped and leaves it unchanged, {} has no {platform_key} artifact.",
        tv.ba().short,
        tv.version,
        url_versions.iter().join(" / "),
        url_versions.iter().join("/"),
        tv.version,
        tv.ba().short,
        tv.version,
    )
}

/// Get the backend for a tool from the lockfile, ignoring options.
/// This is used for backend discovery where we just need any entry's backend.
/// The backend `short`'s lock entries record for `version`; see
/// [`locked_backend`].
/// The repository `mise.lock` pins the package to, whatever install options
/// the entry was written with, and whatever version when `version` has no
/// entry yet: the repository belongs to the package, so changing an option or
/// upgrading must not drop the pin before the install is verified.
pub(crate) fn get_locked_npm_provenance(
    config: &Config,
    request: &ToolRequest,
    version: &str,
    backend: &str,
) -> Result<Option<PackageProvenance>> {
    if !Settings::get().lockfile_enabled() {
        return Ok(None);
    }
    // Only the lockfile that owns the request: a tool an override config
    // declares must not inherit a pin from the project's lockfile.
    let lockfile = match request.lockfile_source() {
        Some(ToolSource::MiseToml(path)) => read_lockfile_for(config, path),
        Some(source) if source.path().is_some() => {
            match read_lockfile_for_tool_source(config, source) {
                Ok(lockfile) => Arc::new(lockfile),
                Err(_) => return Ok(None),
            }
        }
        Some(_) => read_all_lockfiles(config),
        None => return Ok(None),
    };
    let recorded = lockfile.package_pins.get(backend);
    // The package's entries under every alias, so a new release of an alias
    // with entries of its own still takes the pin another alias holds.
    let package = lockfile.package_entries(Some(backend)).unwrap_or_default();
    pinned_package_provenance(&package, recorded, version, Some(backend))
}

/// The repository `entries` pin `backend`'s package to for `version`. A
/// version with an entry keeps its own pin, or its lack of one, so a release
/// from before the package published provenance can stay locked beside a
/// pinned one. A version with no entry yet, such as the one an upgrade moves
/// to, takes the repository the package's pinned entries name, so a release
/// built anywhere else is refused and its new entry keeps the pin. When those
/// entries name more than one repository, the package's repository is not
/// known, so a version with no entry is an error rather than an unpinned
/// install: the user has to reconcile the pins first. The same holds for a
/// version whose entries, under different aliases or options, pin it to more
/// than one repository: no one of them is taken. When no entry is pinned,
/// the version takes `recorded`, the pin the lockfile kept for the package
/// after pruning removed its pinned entries.
pub(crate) fn pinned_package_provenance<'a>(
    entries: impl IntoIterator<Item = &'a LockfileTool> + Clone,
    recorded: Option<&PackageProvenance>,
    version: &str,
    backend: Option<&str>,
) -> Result<Option<PackageProvenance>> {
    let package = || {
        entries
            .clone()
            .into_iter()
            .filter(move |tool| tool.backend.as_deref() == backend)
    };
    let has_version = package().any(|tool| tool.version == version);
    let pins = package()
        .filter(|tool| !has_version || tool.version == version)
        .filter_map(|tool| tool.provenance.as_ref())
        .map(|pin| pin.repository.as_str())
        .unique()
        .collect_vec();
    match pins.as_slice() {
        // A version locked without a pin, under every alias, stays unpinned.
        [] if has_version => Ok(None),
        [] => Ok(recorded.cloned()),
        [repository] => Ok(Some(PackageProvenance {
            repository: repository.to_string(),
        })),
        repositories => bail!(
            "mise.lock pins {} to more than one repository ({}), so {version} has no repository to verify its provenance against; \
             remove the lock entries whose pin is stale, and the package's `[package-pin-conflicts]` record if it has one, then try again",
            backend.unwrap_or("the package"),
            repositories.join(", ")
        ),
    }
}

/// The pin for a new entry of `version`, or `None` when the package's entries
/// disagree, so the caller writes no entry. The conflict is warned about once.
fn new_entry_provenance(
    entries: &[LockfileTool],
    recorded: Option<&PackageProvenance>,
    version: &str,
    backend: Option<&str>,
) -> Option<Option<PackageProvenance>> {
    match pinned_package_provenance(entries, recorded, version, backend) {
        Ok(pin) => Some(pin),
        Err(err) => {
            warn_once!("{err:#}");
            None
        }
    }
}

/// Keeps in `pins` the repository a package of `previous` was pinned to when
/// `current`, the same tool's entries after an update or a prune, still locks
/// the package but no longer names a repository for it: the pinned entries
/// went, and the ones left are releases from before the package published
/// provenance. A pin kept this way only covers versions with no entry, so it
/// answers no request, and is dropped once an entry names a repository again
/// or the package has no entries (see [`Lockfile::package_pins_to_write`]).
/// A package whose entries named more than one repository has none to keep.
fn record_dropped_package_pins(
    pins: &mut BTreeMap<String, PackageProvenance>,
    previous: &[LockfileTool],
    current: &[LockfileTool],
) {
    let previous_pins = previous
        .iter()
        .filter_map(|tool| Some((tool.backend.as_deref()?, tool.provenance.as_ref()?)))
        .into_group_map();
    for (backend, repositories) in previous_pins {
        let [pin] = repositories
            .into_iter()
            .unique_by(|pin| &pin.repository)
            .collect_vec()[..]
        else {
            continue;
        };
        let mut package = current
            .iter()
            .filter(|tool| tool.backend.as_deref() == Some(backend))
            .peekable();
        if package.peek().is_some() && package.all(|tool| tool.provenance.is_none()) {
            pins.insert(backend.to_string(), pin.clone());
        }
    }
}

/// Whether `entries` pin one backend's package to more than one repository, which
/// leaves a version they do not cover no repository to verify against.
pub fn package_pins_disagree(entries: &[LockfileTool]) -> bool {
    entries
        .iter()
        .filter_map(|tool| {
            Some((
                tool.backend.as_deref(),
                &tool.provenance.as_ref()?.repository,
            ))
        })
        .into_group_map()
        .values()
        .any(|repositories| repositories.iter().unique().count() > 1)
}

pub(crate) fn get_locked_backend_for_version(
    config: &Config,
    short: &str,
    version: Option<&str>,
) -> Option<String> {
    if !Settings::get().lockfile_enabled() {
        return None;
    }
    let discovery = config.lockfile_discovery(|| derive_lockfile_discovery(config));
    // Read before the lockfiles are. An invalidation advances the generation
    // only after it clears the caches, so an answer stored under this
    // generation never comes from caches an invalidation after it dropped.
    let generation = CACHE_GENERATION.load(Ordering::SeqCst);
    memoized_locked_tool(&discovery.locked_backends, generation, short, || {
        find_locked_tool(config, short)
    })
    .backend(version)
}

/// The answer `memo` holds for `short` at `generation`, or `find`'s, which is
/// kept unless the memo already moved on to a later generation.
fn memoized_locked_tool(
    memo: &Mutex<LockedBackends>,
    generation: u64,
    short: &str,
    find: impl FnOnce() -> LockedTool,
) -> Arc<LockedTool> {
    {
        let memo = memo.lock().unwrap_or_else(|e| e.into_inner());
        if memo.generation == generation
            && let Some(found) = memo.by_tool.get(short)
        {
            return found.clone();
        }
    }
    let found = Arc::new(find());
    let mut memo = memo.lock().unwrap_or_else(|e| e.into_inner());
    if memo.generation < generation {
        memo.by_tool.clear();
        memo.generation = generation;
    }
    if memo.generation == generation {
        memo.by_tool.insert(short.to_string(), found.clone());
    }
    found
}

/// The lock entries [`get_locked_backend_for_version`] decides by, without the memo.
fn find_locked_tool(config: &Config, short: &str) -> LockedTool {
    // Discovery includes parent lockfiles and runs before registry fallback.
    // A recorded backend must not revive a disabled backend for a shorthand,
    // and one mise cannot construct must not hide a usable entry, the same
    // test lockfile resolution applies to its candidates. A removed backend is
    // kept, so the tool fails with the removal error instead of quietly
    // installing from whatever backend the registry names.
    let usable = |full: &str| {
        backend::removed_backend_error(full).is_some()
            || backend::arg_to_backend(BackendArg::new(full.to_string(), Some(full.to_string())))
                .is_some_and(|backend| !backend::is_disabled_backend_type(&backend.get_type()))
    };
    let lockfiles = read_lockfiles_by_precedence(config);
    usable_lock_entries(&lockfiles, short, usable)
        .map(|entries| LockedTool::new(&entries))
        .unwrap_or_default()
}

/// The entries of `short` in the lockfile with the highest precedence that
/// has any whose backend is `usable`: a global or parent lockfile already on
/// another backend must not override or split a project's entries.
///
/// `usable` constructs a backend, and a tool can have an entry per version
/// locked, so it is asked once per distinct backend.
fn usable_lock_entries<'a>(
    lockfiles: &'a [Arc<Lockfile>],
    short: &str,
    mut usable: impl FnMut(&str) -> bool,
) -> Option<Vec<&'a LockfileTool>> {
    let mut known: HashMap<&str, bool> = HashMap::new();
    lockfiles
        .iter()
        .map(|lockfile| {
            lockfile
                .tools_for(short)
                .into_iter()
                .flatten()
                .filter(|tool| {
                    tool.backend
                        .as_deref()
                        .is_some_and(|full| *known.entry(full).or_insert_with(|| usable(full)))
                })
                .collect::<Vec<_>>()
        })
        .find(|entries| !entries.is_empty())
}

/// Which of a tool's lock entries decides its backend. Without a `version`,
/// the first entry's. Otherwise the entry locked at `version`, or else the
/// backend every entry shares: another version (a bump, say) inherits the
/// locked backend only when the tool is locked under one backend, and entries
/// that already split versions across backends leave the choice to the
/// registry.
///
/// A direct search for a single question; [`LockedTool`] answers the same for
/// many versions of one tool.
fn locked_backend(entries: &[&LockfileTool], version: Option<&str>) -> Option<String> {
    let Some(version) = version else {
        return entries.first().and_then(|tool| tool.backend.clone());
    };
    if let Some(tool) = entries.iter().find(|tool| tool.version == version) {
        return tool.backend.clone();
    }
    let backend = entries.first()?.backend.clone();
    entries
        .iter()
        .all(|tool| tool.backend == backend)
        .then_some(backend)
        .flatten()
}

fn handle_lockfile_read_error(err: Report, lockfile_path: &Path) -> Lockfile {
    // Differentiate between "file not found" (fine) and "parse error" (problem)
    // File not found is expected when lockfile doesn't exist yet
    if let Some(io_err) = err.downcast_ref::<std::io::Error>()
        && io_err.kind() == std::io::ErrorKind::NotFound
    {
        trace!(
            "lockfile {} not found, using empty lockfile",
            display_path(lockfile_path)
        );
        return Lockfile::default();
    }
    // For other errors (parse errors, permission issues), warn the user
    // as this could indicate data loss or corruption. Several caches read the
    // same file, and each of them ends up here.
    static WARNED: Lazy<Mutex<HashSet<PathBuf>>> = Lazy::new(Default::default);
    let first = WARNED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(lockfile_path.to_path_buf());
    if first {
        warn!(
            "failed to read lockfile {} (possible corruption): {err:?}",
            display_path(lockfile_path)
        );
    }
    Lockfile::default()
}

/// A temporary file in `parent` to replace `target` with. It gets the mode that `target` has, or
/// if that is new, the one the umask leaves, where `tempfile` alone would let only the owner read
/// it.
fn lockfile_tmp(parent: &Path, target: &Path) -> Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".mise.lock.");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        match fs::metadata(target) {
            Ok(metadata) => {
                let tmp = builder.tempfile_in(parent)?;
                // Not when it is created, where the umask would apply.
                tmp.as_file().set_permissions(metadata.permissions())?;
                return Ok(tmp);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                builder.permissions(fs::Permissions::from_mode(0o666));
            }
            Err(err) => return Err(err.into()),
        }
    }
    #[cfg(not(unix))]
    let _ = target;
    Ok(builder.tempfile_in(parent)?)
}

fn persist_lockfile_tmp(mut tmp: tempfile::NamedTempFile, target: &Path) -> Result<()> {
    const RETRIES: u32 = 20;

    for attempt in 0..=RETRIES {
        match tmp.persist(target) {
            Ok(_) => return Ok(()),
            Err(err) if should_retry_lockfile_persist(&err.error) && attempt < RETRIES => {
                tmp = err.file;
                std::thread::sleep(std::time::Duration::from_millis(5 * u64::from(attempt + 1)));
            }
            Err(err) => return Err(err.error.into()),
        }
    }

    unreachable!("lockfile persist retry loop should always return");
}

#[cfg(windows)]
fn should_retry_lockfile_persist(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied
}

#[cfg(not(windows))]
fn should_retry_lockfile_persist(_err: &std::io::Error) -> bool {
    false
}

/// The table a lockfile value holds. `Value::try_into` gets there by
/// deserializing the value, which copies every key and string under it: for
/// `[tools]` that is the whole lockfile. Anything else still goes through
/// `try_into`, for the error it reports.
///
/// That deserialization also reads a TOML date as its text, so an unquoted
/// `version = 2024-01-01` is the string `"2024-01-01"`. The table returned
/// here keeps that.
fn into_table(value: toml::Value) -> Result<toml::Table> {
    match value {
        toml::Value::Table(mut table) => {
            table
                .iter_mut()
                .for_each(|(_, value)| dates_to_strings(value));
            Ok(table)
        }
        other => Ok(other.try_into()?),
    }
}

fn dates_to_strings(value: &mut toml::Value) {
    match value {
        toml::Value::Datetime(date) => *value = toml::Value::String(date.to_string()),
        toml::Value::Table(table) => table
            .iter_mut()
            .for_each(|(_, value)| dates_to_strings(value)),
        toml::Value::Array(array) => array.iter_mut().for_each(dates_to_strings),
        _ => {}
    }
}

impl TryFrom<toml::Value> for LockfileTool {
    type Error = Report;
    fn try_from(value: toml::Value) -> Result<Self> {
        let tool = match value {
            toml::Value::String(v) => LockfileTool {
                version: v,
                backend: Default::default(),
                specifiers: Default::default(),
                options: Default::default(),
                platforms: Default::default(),
                aube: None,
                uv: None,
                provenance: None,
                unsupported_platforms: BTreeSet::new(),
            },
            toml::Value::Table(t) => {
                let mut t = Fields::from(t);
                let mut platforms = BTreeMap::new();
                // Handle nested platforms table format: [tools.X.platforms.linux-x64]
                if let Some(platforms_table) = t.remove("platforms") {
                    let platforms_table = into_table(platforms_table)?;
                    for (platform, platform_info) in platforms_table {
                        platforms.insert(platform, PlatformInfo::try_from(platform_info)?);
                    }
                }
                // Handle inline table format: "platforms.linux-x64" = { ... }
                // The fields keep their order, so removing a key shifts every
                // later one: they are split in one pass instead.
                let (inline_platforms, rest): (Vec<_>, Vec<_>) =
                    t.0.into_iter()
                        .partition(|(key, _)| key.starts_with("platforms."));
                let mut t = Fields(rest);
                for (key, platform_info) in inline_platforms {
                    let platform_name = key.strip_prefix("platforms.").unwrap().to_string();
                    platforms.insert(platform_name, PlatformInfo::try_from(platform_info)?);
                }
                let mut options = BTreeMap::new();
                if let Some(opts) = t.remove("options") {
                    let opts_table = into_table(opts)?;
                    for (key, value) in opts_table {
                        if let toml::Value::String(s) = value {
                            options.insert(key, strip_lock_option_credentials(&s));
                        }
                    }
                }
                let specifiers = t
                    .remove("specifiers")
                    .map(|value| value.try_into())
                    .transpose()?
                    .unwrap_or_default();
                let aube = t.remove("aube").map(GraphRef::parse).transpose()?;
                let uv = t.remove("uv").map(GraphRef::parse).transpose()?;
                let provenance = t
                    .remove("provenance")
                    .map(|value| value.try_into())
                    .transpose()?;
                let mut unsupported_platforms: BTreeSet<String> = t
                    .remove("unsupported_platforms")
                    .map(|value| value.try_into())
                    .transpose()?
                    .unwrap_or_default();
                // A platform with an entry is not unsupported.
                unsupported_platforms.retain(|platform| !platforms.contains_key(platform));
                // Silently discard env field from old lockfiles for backwards compat
                t.remove("env");
                LockfileTool {
                    version: t
                        .remove("version")
                        .map(|v| v.try_into())
                        .transpose()?
                        .unwrap_or_default(),
                    backend: t
                        .remove("backend")
                        .map(|v| v.try_into())
                        .transpose()?
                        .unwrap_or_default(),
                    specifiers,
                    options,
                    platforms,
                    aube,
                    uv,
                    provenance,
                    unsupported_platforms,
                }
            }
            _ => bail!("unsupported lockfile format {}", value),
        };
        Ok(tool)
    }
}

impl LockfileTool {
    fn into_toml_value(self, include_specifiers: bool) -> toml::Value {
        let mut table = toml::Table::new();
        table.insert("version".to_string(), self.version.into());
        if let Some(backend) = self.backend {
            table.insert("backend".to_string(), backend.into());
        }
        if include_specifiers && !self.specifiers.is_empty() {
            table.insert(
                "specifiers".to_string(),
                self.specifiers.into_iter().collect::<Vec<_>>().into(),
            );
        }
        if !self.options.is_empty() {
            let opts_table: toml::Table = self
                .options
                .into_iter()
                .map(|(k, v)| (k, toml::Value::String(v)))
                .collect();
            table.insert("options".to_string(), toml::Value::Table(opts_table));
        }
        let unsupported_platforms: Vec<String> = self
            .unsupported_platforms
            .into_iter()
            .filter(|platform| !self.platforms.contains_key(platform))
            .collect();
        if !unsupported_platforms.is_empty() {
            table.insert(
                "unsupported_platforms".to_string(),
                unsupported_platforms.into(),
            );
        }
        if !self.platforms.is_empty() {
            table.insert("platforms".to_string(), self.platforms.clone().into());
        }
        if let Some(uv) = self.uv {
            table.insert(
                "uv".into(),
                toml::Value::try_from(uv).expect("uv lock contains TOML values"),
            );
        }
        if let Some(aube) = self.aube {
            table.insert(
                "aube".to_string(),
                toml::Value::try_from(aube).expect("aube graph serialization"),
            );
        }
        if let Some(provenance) = self.provenance {
            table.insert(
                "provenance".to_string(),
                toml::Value::try_from(provenance).expect("package provenance serialization"),
            );
        }
        table.into()
    }
}

fn lockfile_tool_from_tool_version(tv: &ToolVersion) -> Result<LockfileTool> {
    let mut platforms = BTreeMap::new();

    // Convert tool version lock_platforms to lockfile platforms
    for (platform, platform_info) in &tv.lock_platforms {
        platforms.insert(platform.clone(), platform_info.clone());
    }

    // Resolve lockfile options from the backend
    let options = if let Ok(backend) = tv.request.backend() {
        let target = PlatformTarget::from_current();
        backend.lockfile_options(&tv.request, &target)?
    } else {
        BTreeMap::new()
    };

    Ok(LockfileTool {
        version: tv.version.clone(),
        backend: Some(tv.ba().stored_full()),
        specifiers: BTreeSet::from([tv.request.version()]),
        options,
        platforms,
        aube: tv.aube_lock.clone(),
        uv: tv.uv_lock.clone(),
        provenance: tv.npm_provenance.clone(),
        unsupported_platforms: tv.lock_unsupported_platforms.clone(),
    })
}

fn format(mut doc: DocumentMut) -> String {
    if let Some(tools) = doc.get_mut("tools") {
        for (_k, v) in tools.as_table_mut().unwrap().iter_mut() {
            if let toml_edit::Item::ArrayOfTables(art) = v {
                for t in art.iter_mut() {
                    t.sort_values_by(|a, _, b, _| {
                        if a == "version" {
                            return std::cmp::Ordering::Less;
                        }
                        if b == "version" {
                            return std::cmp::Ordering::Greater;
                        }
                        a.to_string().cmp(&b.to_string())
                    });
                    for kind in ["uv", "aube"] {
                        if let Some(toml_edit::Item::Table(pointer)) = t.get(kind)
                            && pointer.contains_key("path")
                        {
                            let mut inline = pointer.clone().into_inline_table();
                            inline.fmt();
                            t.insert(kind, toml_edit::value(inline));
                        }
                    }
                    // TODO: use TOML 1.1 multiline inline tables once toml_edit supports
                    // InlineTable::set_multiline(). See https://github.com/toml-rs/toml/issues/1027
                    // Convert platforms to dotted-key subtables (multi-line)
                    if let Some(toml_edit::Item::Table(platforms_table)) = t.remove("platforms") {
                        for (platform_key, platform_value) in platforms_table.iter() {
                            if let toml_edit::Item::Table(platform_info) = platform_value {
                                let dotted_key = format!("platforms.{}", platform_key);
                                let mut subtable = toml_edit::Table::new();
                                let mut keys: Vec<_> =
                                    platform_info.iter().map(|(k, _)| k.to_string()).collect();
                                keys.sort_by_key(|k| match k.as_str() {
                                    "checksum" | "checksum_source" => 0,
                                    "size" => 1,
                                    "url" => 2,
                                    "url_api" => 3,
                                    "provenance" => 4,
                                    _ => 5,
                                });
                                for k in &keys {
                                    if let Some(item) = platform_info.get(k) {
                                        if k == "repository_ids"
                                            && let toml_edit::Item::Table(ids) = item
                                        {
                                            let mut inline = toml_edit::InlineTable::new();
                                            for key in ["repository", "owner"] {
                                                if let Some(value) =
                                                    ids.get(key).and_then(|i| i.as_value())
                                                {
                                                    inline.insert(key, value.clone());
                                                }
                                            }
                                            inline.fmt();
                                            subtable.insert(k, toml_edit::value(inline));
                                        } else {
                                            subtable.insert(k, item.clone());
                                        }
                                    }
                                }
                                subtable.set_implicit(true);
                                t.insert(&dotted_key, toml_edit::Item::Table(subtable));
                            }
                        }
                    }
                }
            }
        }
    }

    doc.to_string()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod migration_cleanup_tests {
    use super::*;

    #[test]
    fn rollback_restores_relocated_sidecars() -> Result<()> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("mise.lock");
        let existing = root.path().join("existing.lock");
        let new = root.path().join("new.lock");
        fs::write(&existing, "original")?;
        let mut sidecars = graph::SidecarWrites::keeping(&target, []);
        sidecars.files.push((existing.clone(), "updated".into()));
        sidecars.files.push((new.clone(), "added".into()));
        let write = PreparedWrite {
            target,
            tmp: None,
            source_symlink: None,
            sidecars,
        };
        let result = transaction::publish_or_restore(Vec::new(), |rollback| {
            let _cleanup = write.publish_in_transaction(rollback)?;
            assert_eq!(fs::read_to_string(&new)?, "added");
            bail!("config changed")
        });
        assert_eq!(result.unwrap_err().to_string(), "config changed");
        assert_eq!(fs::read_to_string(existing)?, "original");
        assert!(!new.exists());
        Ok(())
    }

    #[test]
    fn failed_retirement_or_edit_restores_legacy_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("one.lock");
        let second = dir.path().join("two.lock");
        let target = dir.path().join("mise.lock");
        fs::write(&first, "original").unwrap();
        let cleanup = MigrationCleanup {
            sources: vec![
                (first.clone(), None, target.clone()),
                (second.clone(), None, target),
            ],
            ..Default::default()
        };
        assert!(
            cleanup
                .retire_sources(|| panic!("edit must not run"))
                .is_err()
        );
        assert_eq!(fs::read_to_string(&first).unwrap(), "original");
        fs::write(&second, "other").unwrap();
        let result = cleanup.retire_sources(|| {
            assert!(!first.exists() && !second.exists());
            bail!("failed edit")
        });
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&first).unwrap(), "original");
        assert_eq!(fs::read_to_string(&second).unwrap(), "other");
    }
}

#[cfg(test)]
mod legacy_plugin_pin_tests {
    use super::*;

    #[test]
    fn an_untrusted_legacy_lockfile_pins_no_plugins() {
        let dir = tempfile::tempdir().unwrap();
        for (subdir, legacy_trusted) in [("trusted", true), ("untrusted", false)] {
            let dir = dir.path().join(subdir);
            std::fs::create_dir_all(&dir).unwrap();
            let primary = dir.join("primary.lock");
            let legacy = dir.join("legacy.lock");
            std::fs::write(&primary, "").unwrap();
            let pin = r#"
[[bootstrap-plugins.pinned]]
url = "https://example.com/p.git#v1"
commit = "0fcd81954543cce79e4777fda01ad3d32872efcf"
"#;
            let text = format!("lockfile_version = {BOOTSTRAP_PLUGINS_LOCKFILE_VERSION}\n{pin}");
            std::fs::write(&legacy, text).unwrap();
            let lockfile =
                read_lockfile_at(&Mutex::default(), primary, Some(legacy), None, |path| {
                    legacy_trusted || path.ends_with("primary.lock")
                });
            let pinned = lockfile
                .locked_plugin("pinned", "https://example.com/p.git#v1", None, None)
                .is_some();
            assert_eq!(pinned, legacy_trusted);
        }
    }
}
