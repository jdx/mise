use crate::cache::{PruneOptions, PruneResults};
use crate::config::{Config, Settings, SettingsExt};
use crate::dirs;
use crate::duration;
use crate::file::{self, ExtractOptions, ExtractionFormat};
use crate::hash;
use crate::task::task_cache_sandbox::CacheSandboxKey;
use crate::task::task_cache_store::{
    LocalTaskCacheStore, RemoteTaskCacheConfig, TASK_CACHE_STORE_VERSION, TaskCacheStore,
    compose_task_cache_stores,
};
use crate::task::task_source_checker::{
    DirPruner, TaskCacheInputs, build_output_matcher, expand_enumeration_patterns,
    glob_has_entries, glob_walk_pruned, is_output, output_glob_patterns, symlink_walk_error_path,
    task_cache_inputs, task_cwd, task_source_paths,
};
use crate::task::{RunEntry, Task};
use crate::toolset::Toolset;
use bytesize::ByteSize;
use eyre::{Context, Report, Result, bail, eyre};
use ignore::overrides::Override;
use itertools::Itertools;
use jdx_tar::{Builder, EntryType, Header};
use mise_cache_core::RemoteCacheConfig;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

pub(crate) const CACHE_FORMAT_VERSION: u8 = 2;
const CACHE_DIR_VERSION: &str = "v2";
const ARTIFACT_CHECKSUM_FORMAT: u8 = 1;
const TASK_ACTION_VERSION: u8 = 1;

static CLEANED_PARTIAL_CACHE_DIRS: LazyLock<Mutex<BTreeSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(BTreeSet::new()));

pub use mise_config::task::TaskCacheConfig;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, usage_rs::ValueEnum)]
pub enum TaskCacheMode {
    /// Read cached results and write new results.
    #[default]
    ReadWrite,
    /// Read cached results without writing new results.
    ReadOnly,
    /// Write new results without reading cached results.
    WriteOnly,
    /// Disable task output caching for this run.
    Off,
    /// Read and write only the local cache.
    LocalOnly,
}

impl TaskCacheMode {
    pub fn from_env() -> Result<Self> {
        let Some(value) = std::env::var_os("MISE_TASK_CACHE") else {
            return Ok(Self::default());
        };
        let value = value
            .into_string()
            .map_err(|_| eyre!("MISE_TASK_CACHE must be valid UTF-8"))?;
        <Self as usage_rs::spec::ValueEnum>::from_choice(&value).ok_or_else(|| {
            eyre!(
                "invalid MISE_TASK_CACHE value {value:?}; expected read-write, read-only, \
                 write-only, off, or local-only"
            )
        })
    }

    pub fn enabled(self) -> bool {
        self != Self::Off
    }

    pub(crate) fn reads(self) -> bool {
        matches!(self, Self::ReadWrite | Self::ReadOnly | Self::LocalOnly)
    }

    pub(crate) fn writes(self) -> bool {
        matches!(self, Self::ReadWrite | Self::WriteOnly | Self::LocalOnly)
    }
}

#[derive(Debug, Serialize)]
struct CacheKeyMaterial<'a> {
    #[serde(rename = "version")]
    format: u8,
    kind: &'static str,
    task: &'a str,
    phase: crate::task::TaskRunPhase,
    run: &'a [RunEntry],
    args: Vec<String>,
    shell: &'a Option<String>,
    outputs: Vec<String>,
    root: PathBuf,
    source_hash: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    dependency_keys: Vec<String>,
    environment: BTreeMap<String, Option<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    command_inputs: Vec<CommandInput>,
    vars: BTreeMap<String, String>,
    tools: Vec<String>,
    /// The flake development shell `--flake` put above the tools, by its
    /// derivation, and whether its hook ran. Absent without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    flake: Option<String>,
    os: &'static str,
    arch: &'static str,
    /// Present when the task ran in the sandbox `cache.sandbox` derives, so
    /// its entries stay apart from those made outside it.
    #[serde(skip_serializing_if = "Option::is_none")]
    sandbox: Option<CacheSandboxKey>,
}

#[derive(Debug, Serialize)]
pub(crate) struct CommandInput {
    pub(crate) command: String,
    pub(crate) stdout_hash: String,
    pub(crate) stderr_hash: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CacheManifest {
    pub(crate) format: u8,
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) task_identity: String,
    #[serde(default)]
    pub(crate) artifact_checksum: Option<String>,
    pub(crate) roots: Vec<PathBuf>,
    pub(crate) output: Vec<TaskCacheOutput>,
    #[serde(default)]
    pub(crate) restored_bytes: u64,
    #[serde(default)]
    pub(crate) execution_duration_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "stream", content = "line")]
pub(crate) enum TaskCacheOutput {
    Stdout(String),
    Stderr(String),
}

pub(crate) enum TaskCacheRestore {
    Hit(TaskCacheHit),
    Miss(TaskCacheMissReason),
}

pub(crate) struct TaskCacheHit {
    pub(crate) output: Vec<TaskCacheOutput>,
    pub(crate) restored_bytes: u64,
    pub(crate) saved_duration: std::time::Duration,
}

#[derive(Debug, Serialize)]
pub struct TaskCacheEntry {
    pub key: String,
    #[serde(skip)]
    pub(crate) identity_verified: bool,
    pub(crate) artifact_checksum: Option<String>,
    pub current: bool,
    pub size_bytes: u64,
    pub restored_bytes: u64,
    pub execution_duration_ns: u64,
    pub last_accessed: u64,
    pub outputs: Vec<PathBuf>,
}

pub struct TaskCacheClearResult {
    pub entries: usize,
    pub size_bytes: u64,
}

pub(crate) enum TaskCacheMissReason {
    CorruptEntry,
    DependencyWithoutKey,
    EntryNotFound,
    Expired,
    Forced,
    ReadDisabled,
}

impl fmt::Display for TaskCacheMissReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CorruptEntry => "cache entry was corrupt",
            Self::DependencyWithoutKey => "dependency completed without a cache key",
            Self::EntryNotFound => "no matching cache entry",
            Self::Expired => "cache entry exceeded its age limit",
            Self::Forced => "forced execution",
            Self::ReadDisabled => "cache reads are disabled",
        })
    }
}

pub struct TaskArtifactCache {
    root: PathBuf,
    cache_dir: PathBuf,
    store: Arc<dyn TaskCacheStore>,
    key: String,
    action: Vec<u8>,
    explanation: Option<TaskCacheKeyExplanation>,
    state_path: PathBuf,
    limits: TaskCacheLimits,
    /// Absolute paths of the sources hashed into the key, with their content
    /// hashes.
    source_files: Vec<(PathBuf, String)>,
    /// When the key's inputs started being read. A source modified after this
    /// may differ from the content the key describes.
    inputs_read_at: SystemTime,
}

#[derive(Clone, Copy, Default)]
struct TaskCacheLimits {
    max_size: Option<u64>,
    max_age: Option<Duration>,
}

impl TaskCacheLimits {
    fn configured(self) -> bool {
        self.max_size.is_some() || self.max_age.is_some()
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct TaskCacheKeyExplanation {
    format: u8,
    action_version: u8,
    source_paths: Vec<PathBuf>,
    output_patterns: Vec<String>,
    output_paths: Vec<PathBuf>,
    dependency_count: usize,
    environment: BTreeMap<String, bool>,
    command_input_count: usize,
    vars: Vec<String>,
    tool_count: usize,
    os: &'static str,
    arch: &'static str,
}

pub(crate) struct TaskArtifactCacheBuilder {
    root: PathBuf,
    inputs: TaskCacheInputs,
    output_roots: Vec<PathBuf>,
    inputs_read_at: SystemTime,
}

pub(crate) struct TaskCacheContext<'a> {
    pub(crate) task: &'a Task,
    pub(crate) config: &'a Arc<Config>,
    pub(crate) toolset: &'a Toolset,
    /// The host that runs the task adds a flake shell this machine knows nothing of.
    pub(crate) host_flake: bool,
    pub(crate) resolved_env: &'a BTreeMap<String, String>,
    pub(crate) declared_env: &'a [(String, String)],
    pub(crate) dependency_keys: &'a [String],
    pub(crate) command_inputs: Vec<CommandInput>,
    pub(crate) sandbox: Option<CacheSandboxKey>,
    pub(crate) explain: bool,
    pub(crate) mode: TaskCacheMode,
}

impl TaskArtifactCache {
    /// Forget which key produced the task's outputs without needing a key, for a run that
    /// cannot compute one and may change the outputs before failing.
    pub(crate) async fn forget_current(task: &Task, config: &Arc<Config>) -> Result<()> {
        let root = task_cwd(task, config).await?;
        remove_cache_file(&task_cache_state_path(task, &root))
    }

    pub(crate) async fn prepare(
        task: &Task,
        config: &Arc<Config>,
        dry_run: bool,
    ) -> Result<Option<TaskArtifactCacheBuilder>> {
        Settings::get().ensure_experimental(mise_config::experimental::TASK_CACHE.what)?;
        let root = task_cwd(task, config).await?;
        validate_config(task, &root)?;
        let inputs_read_at = SystemTime::now();
        let output_roots = resolve_output_roots(task, &root, false)?;
        for output in &output_roots {
            ensure_no_symlink_ancestors(&root, output)?;
        }
        let Some(inputs) = task_cache_inputs(task, config, !dry_run).await? else {
            warn!(
                "task {} has sources defined but no matching files found; artifact caching disabled",
                task.name
            );
            return Ok(None);
        };
        for source in &inputs.source_paths {
            if output_roots
                .iter()
                .any(|output| source == output || source.starts_with(output))
            {
                bail!(
                    "task {} cache outputs must not contain source {}",
                    task.name,
                    source.display()
                );
            }
        }
        Ok(Some(TaskArtifactCacheBuilder {
            root,
            inputs,
            output_roots,
            inputs_read_at,
        }))
    }
}

impl TaskArtifactCacheBuilder {
    /// Finishes cache-key construction after task tools, environment, and
    /// dependency artifacts have been resolved.
    pub(crate) async fn finish(self, ctx: TaskCacheContext<'_>) -> Result<TaskArtifactCache> {
        let TaskCacheContext {
            task,
            config,
            toolset,
            host_flake,
            resolved_env,
            declared_env,
            dependency_keys,
            command_inputs,
            sandbox,
            explain,
            mode,
        } = ctx;
        let Self {
            root,
            inputs,
            output_roots,
            inputs_read_at,
        } = self;
        // The encoded action is uploaded to remote caches, so env, var, and
        // arg values enter it only as digests. Args can carry them too: dep
        // args are rendered from templates such as `{{env.TOKEN}}`, and CLI
        // args are whatever the user passed.
        let mut environment = declared_env
            .iter()
            .map(|(key, _)| (key.clone(), env_value_digest(resolved_env, key)))
            .collect::<BTreeMap<_, _>>();
        let cache_config = task.cache.as_ref().expect("cache must be configured");
        for key in &cache_config.env {
            environment.insert(key.clone(), env_value_digest(resolved_env, key));
        }
        let vars: BTreeMap<String, String> = task
            .tera_ctx(config)
            .await?
            .get("vars")
            .map(|value| serde::Deserialize::deserialize(value.clone()))
            .transpose()?
            .unwrap_or_default();
        let vars = vars
            .into_iter()
            .map(|(name, value)| (name, value_digest(&value)))
            .collect();
        // A tool's options enter as a digest, like env values: they are rendered
        // templates, and `install_env` or a URL can carry a token. That includes
        // inline backend options (`http:tool[url=...]`), so the tool is named
        // without them; they are in the digest. A tool without options keeps the
        // plain `backend@version` it always had.
        let mut tools = toolset
            .list_current_versions()
            .into_iter()
            .map(|(_, tv)| {
                let tool = format!("{}@{}", tv.ba().full_without_opts(), tv.display_version());
                Ok(match tv.request.task_cache_options()? {
                    Some(options) => {
                        let options = canonical_json(&options)?;
                        format!(
                            "{tool} options:{}",
                            value_digest(std::str::from_utf8(&options)?)
                        )
                    }
                    None => tool,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        tools.sort();
        let source_files = inputs
            .source_paths
            .iter()
            .map(|path| root.join(path))
            .zip(inputs.content_hashes)
            .collect_vec();
        let source_paths = if explain {
            inputs.source_paths.clone()
        } else {
            Vec::new()
        };
        let material = CacheKeyMaterial {
            format: TASK_ACTION_VERSION,
            kind: "task",
            task: &task.name,
            phase: task.run_phase,
            run: task.run(),
            args: task.args.iter().map(|arg| value_digest(arg)).collect(),
            shell: &task.shell,
            outputs: task.outputs.patterns(),
            root: inputs.root_identity,
            source_hash: inputs.source_hash,
            dependency_keys: dependency_keys.to_vec(),
            environment,
            command_inputs,
            vars,
            tools,
            // Matches nothing this machine stored, with its own shell or without one.
            flake: host_flake.then(|| "host".to_string()).or_else(|| {
                toolset.flake.as_ref().map(|flake| {
                    let mut vars: Vec<_> = flake.variables.iter().collect();
                    vars.sort_by_key(|(a, _)| *a);
                    let mut env_material = String::new();
                    for (k, v) in vars {
                        env_material.push_str(k);
                        env_material.push('=');
                        env_material.push_str(v);
                        env_material.push('\0');
                    }
                    let env_digest = hash::hash_blake3_to_str(&env_material);
                    // The same tools and shell run other programs in another order.
                    let below = toolset
                        .list_current_versions()
                        .into_iter()
                        .filter(|(_, tv)| flake.is_above(tv.request.source()))
                        .map(|(_, tv)| tv.ba().full_without_opts())
                        .sorted()
                        .join(",");
                    format!(
                        "{} hook:{} explicit:{} above:{below} env:{}",
                        flake.shell,
                        flake.trusted,
                        flake.is_explicit(),
                        env_digest
                    )
                })
            }),
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            sandbox,
        };
        let encoded = canonical_json(&serde_json::to_value(&material)?)?;
        let key = hash::hash_blake3_to_str(std::str::from_utf8(&encoded)?);
        let explanation = if explain {
            Some(TaskCacheKeyExplanation {
                format: CACHE_FORMAT_VERSION,
                action_version: material.format,
                source_paths,
                output_patterns: material.outputs.clone(),
                output_paths: remove_nested_roots(output_roots),
                dependency_count: material.dependency_keys.len(),
                environment: material
                    .environment
                    .iter()
                    .map(|(name, value)| (name.clone(), value.is_some()))
                    .collect(),
                command_input_count: material.command_inputs.len(),
                vars: material.vars.keys().cloned().collect(),
                tool_count: material.tools.len(),
                os: material.os,
                arch: material.arch,
            })
        } else {
            None
        };
        let state_path = task_cache_state_path(task, &root);
        let cache_dir = task_cache_dir();
        let limits = task_cache_limits()?;
        cleanup_abandoned_partial_writes_once(&cache_dir);
        let local: Arc<dyn TaskCacheStore> = Arc::new(LocalTaskCacheStore::new(cache_dir.clone()));
        let settings = Settings::get();
        let remote = if mode == TaskCacheMode::LocalOnly {
            None
        } else if let Some(base_url) = settings.task.cache.remote_url.clone() {
            let namespace = settings
                .task
                .cache
                .remote_namespace
                .as_deref()
                .map(str::trim)
                .filter(|namespace| !namespace.is_empty())
                .ok_or_else(|| {
                    eyre!(
                        "task.cache.remote_namespace is required when task.cache.remote_url is set"
                    )
                })?
                .to_string();
            let mode = crate::cache::effective_remote_cache_mode(settings.task.cache.remote_mode);
            let base_url = base_url.parse().wrap_err("invalid task.cache.remote_url")?;
            mode.map(|mode| RemoteTaskCacheConfig {
                remote: RemoteCacheConfig {
                    base_url,
                    namespace,
                    token: settings.task.cache.remote_token.clone(),
                    token_file: settings.task.cache.remote_token_file.clone(),
                    oidc_audience: settings.task.cache.remote_oidc_audience.clone(),
                    connect_timeout: settings.http_timeout(),
                    read_timeout: settings.http_timeout(),
                    download_timeout: settings.http_download_timeout(),
                    retries: settings.http_retries(),
                },
                staging_dir: cache_dir.join("remote"),
                mode,
            })
        } else {
            None
        };
        let store = compose_task_cache_stores(local, remote)?;
        if store.version() != TASK_CACHE_STORE_VERSION {
            bail!(
                "unsupported task cache store version {}; expected {}",
                store.version(),
                TASK_CACHE_STORE_VERSION
            );
        }
        Ok(TaskArtifactCache {
            root,
            cache_dir,
            store,
            key,
            action: encoded,
            explanation,
            state_path,
            limits,
            source_files,
            inputs_read_at,
        })
    }
}

/// Whether `path` can be read and its content still hashes to `expected`.
fn has_content_hash(path: &Path, expected: &str) -> bool {
    // Anything but a regular file is refused from the opened handle, so a FIFO
    // that replaced the source cannot block the read.
    let Ok(source) = file::open_regular_file(path) else {
        return false;
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(source).is_ok() && hasher.finalize().to_hex().as_str() == expected
}

fn source_changed_since(path: &Path, since: SystemTime) -> bool {
    // Sources are hashed through symlinks, so a write to a link's target must count
    // as well as a change to the link itself.
    [fs::symlink_metadata(path), fs::metadata(path)]
        .into_iter()
        .any(|metadata| {
            let Ok(metadata) = metadata else {
                return true;
            };
            metadata.modified().is_ok_and(|modified| modified > since)
                || status_changed_since(&metadata, since)
        })
}

#[cfg(unix)]
fn status_changed_since(metadata: &fs::Metadata, since: SystemTime) -> bool {
    use std::os::unix::fs::MetadataExt;
    let changed = SystemTime::UNIX_EPOCH
        + Duration::new(
            metadata.ctime().max(0) as u64,
            metadata.ctime_nsec().clamp(0, 999_999_999) as u32,
        );
    changed > since
}

#[cfg(not(unix))]
fn status_changed_since(_metadata: &fs::Metadata, _since: SystemTime) -> bool {
    false
}

/// Digest of an env, var, or arg value as recorded in the cache action, so the
/// action changes with the value without carrying the value itself.
fn value_digest(value: &str) -> String {
    format!("blake3:{}", hash::hash_blake3_to_str(value))
}

fn env_value_digest(env: &BTreeMap<String, String>, key: &str) -> Option<String> {
    env.get(key).map(|value| value_digest(value))
}

pub(super) fn canonical_json(value: &serde_json::Value) -> Result<Vec<u8>> {
    fn write(value: &serde_json::Value, output: &mut Vec<u8>) -> Result<()> {
        match value {
            serde_json::Value::Null => output.extend_from_slice(b"null"),
            serde_json::Value::Bool(value) => {
                output.extend_from_slice(if *value { b"true" } else { b"false" })
            }
            serde_json::Value::Number(value) => {
                output.extend_from_slice(value.to_string().as_bytes())
            }
            serde_json::Value::String(value) => serde_json::to_writer(output, value)?,
            serde_json::Value::Array(values) => {
                output.push(b'[');
                for (index, value) in values.iter().enumerate() {
                    if index != 0 {
                        output.push(b',');
                    }
                    write(value, output)?;
                }
                output.push(b']');
            }
            serde_json::Value::Object(values) => {
                output.push(b'{');
                let mut keys = values.keys().collect::<Vec<_>>();
                keys.sort_unstable();
                for (index, key) in keys.into_iter().enumerate() {
                    if index != 0 {
                        output.push(b',');
                    }
                    serde_json::to_writer(&mut *output, key)?;
                    output.push(b':');
                    write(&values[key], output)?;
                }
                output.push(b'}');
            }
        }
        Ok(())
    }

    let mut output = Vec::new();
    write(value, &mut output)?;
    Ok(output)
}

impl TaskArtifactCache {
    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    pub(crate) fn explanation(&self) -> Option<&TaskCacheKeyExplanation> {
        self.explanation.as_ref()
    }

    /// Returns a source that was modified, replaced, removed or newly selected
    /// after the key was computed. The key describes the content read at that
    /// time, so a result recorded under it could belong to different content.
    /// Comparing timestamps instead of hashing again also catches a file that
    /// was written and then restored, and a status change (ctime) cannot be set
    /// back by a restore. With `task.source_freshness_hash_contents`, a file
    /// whose timestamps moved counts only if its content differs too, so
    /// rewriting a source with the same bytes keeps the result cacheable.
    pub(crate) async fn source_changed_since_key(
        &self,
        task: &Task,
        config: &Arc<Config>,
    ) -> Option<PathBuf> {
        let compare_contents = Settings::get().task.source_freshness_hash_contents;
        if let Some((path, _)) = self.source_files.iter().find(|(path, hash)| {
            source_changed_since(path, self.inputs_read_at)
                && !(compare_contents && has_content_hash(path, hash))
        }) {
            return Some(path.clone());
        }
        // A file that started matching a glob is not in the recorded set.
        let known = self
            .source_files
            .iter()
            .map(|(path, _)| path)
            .collect::<BTreeSet<_>>();
        match task_source_paths(task, config).await {
            Ok(paths) => paths
                .into_iter()
                .map(|path| self.root.join(path))
                .find(|path| !known.contains(path)),
            Err(err) => {
                // Without a rescan the result cannot be tied to the key's inputs.
                warn!(
                    "task {}: could not rescan sources, so its result is not cached: {err}",
                    task.name
                );
                Some(self.root.clone())
            }
        }
    }

    pub(crate) async fn current_output(&self) -> Option<Vec<TaskCacheOutput>> {
        let _entry_lock = self.entry_lock().ok()?;
        if !file::read_to_string(&self.state_path).is_ok_and(|key| key.trim() == self.key)
            || self.exceeded_max_age().ok()?
        {
            return None;
        }
        let entry = self
            .store
            .get(&self.key, self.action.len() as u64)
            .await
            .ok()??;
        let manifest = self.read_manifest(&entry.manifest).ok()?;
        if !manifest.roots.is_empty() && entry.artifact.is_none() {
            return None;
        }
        verify_artifact_checksum(
            &manifest,
            entry.artifact.as_ref().map(|artifact| artifact.path()),
        )
        .ok()?;
        self.store.touch(&self.key);
        Some(manifest.output)
    }

    /// Whether the outputs in the working tree were last produced or restored under this key.
    /// Raw and interactive tasks store no artifact, so this marker is all they skip on.
    pub(crate) fn is_current(&self) -> bool {
        file::read_to_string(&self.state_path).is_ok_and(|key| key.trim() == self.key)
    }

    /// Forget which key produced the working tree outputs, before a run that may
    /// change them and fail before marking its own key current. A marker that is
    /// already gone, including one a concurrent `mise cache clear` removed, is fine.
    pub(crate) fn clear_current(&self) -> Result<()> {
        remove_cache_file(&self.state_path)
    }

    pub(crate) fn mark_current(&self) -> Result<()> {
        if let Some(parent) = self.state_path.parent() {
            file::create_dir_all(parent)?;
        }
        file::write(&self.state_path, &self.key)
    }

    pub(crate) async fn restore(&self, task: &Task) -> Result<TaskCacheRestore> {
        let _entry_lock = self.entry_lock()?;
        let entry = match self.store.get(&self.key, self.action.len() as u64).await {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                return Ok(TaskCacheRestore::Miss(TaskCacheMissReason::EntryNotFound));
            }
            Err(err) => {
                warn!("ignoring unreadable task cache entry {}: {err}", self.key);
                let _ = self.store.remove(&self.key).await;
                return Ok(TaskCacheRestore::Miss(TaskCacheMissReason::CorruptEntry));
            }
        };
        if self.exceeded_max_age()? {
            if let Err(err) = self
                .store
                .remove_local(&self.key, self.action.len() as u64)
                .await
            {
                warn!(
                    "failed to remove expired local task cache entry {}: {err}",
                    self.key
                );
            }
            return Ok(TaskCacheRestore::Miss(TaskCacheMissReason::Expired));
        }
        let restore = || -> Result<TaskCacheHit> {
            let manifest = self.read_manifest(&entry.manifest)?;
            for root in &manifest.roots {
                ensure_safe_relative(root)?;
            }
            if remove_nested_roots(manifest.roots.clone()) != manifest.roots {
                bail!("task cache manifest contains duplicate or nested roots");
            }
            verify_artifact_checksum(
                &manifest,
                entry.artifact.as_ref().map(|artifact| artifact.path()),
            )?;
            if manifest.roots.is_empty() {
                self.store.touch(&self.key);
                return Ok(TaskCacheHit {
                    output: manifest.output,
                    restored_bytes: manifest.restored_bytes,
                    saved_duration: std::time::Duration::from_nanos(manifest.execution_duration_ns),
                });
            }
            // Serialize restores targeting the same working directory across
            // mise processes so validation and renames form one cooperative
            // critical section. Result-only entries never mutate the task root.
            let _output_lock = crate::lock_file::LockFile::new(
                &self.root.join(".mise-task-artifact-cache-output"),
            )
            .lock()?;
            let archive_path = entry
                .artifact
                .as_ref()
                .map(|artifact| artifact.path())
                .ok_or_else(|| eyre!("task cache archive is missing"))?;

            let staging = tempfile::Builder::new()
                .prefix(".mise-task-cache-")
                .tempdir_in(&self.root)?;
            file::untar(
                archive_path,
                staging.path(),
                ExtractionFormat::TarZst,
                &ExtractOptions {
                    preserve_mtime: false,
                    ..Default::default()
                },
            )?;
            for rel in &manifest.roots {
                let restored = staging.path().join(rel);
                if !restored.exists() && fs::symlink_metadata(&restored).is_err() {
                    bail!("task cache archive is missing {}", rel.display());
                }
                ensure_no_symlink_ancestors(staging.path(), rel)?;
                ensure_no_symlink_ancestors(&self.root, rel)?;
            }
            let output_matcher = build_output_matcher(&self.root, &task.outputs.patterns())?;
            ensure_declared_outputs(task, staging.path(), &manifest.roots, &output_matcher)?;

            let mut remove = resolve_output_roots(task, &self.root, false)?;
            remove.extend(manifest.roots.iter().cloned());
            let remove = remove_nested_roots(remove);
            for rel in &remove {
                ensure_no_symlink_ancestors(&self.root, rel)?;
            }
            install_transactionally(
                &self.root,
                staging.path(),
                &manifest.roots,
                &remove,
                Some(&output_matcher),
            )?;
            self.store.touch(&self.key);
            Ok(TaskCacheHit {
                output: manifest.output,
                restored_bytes: manifest.restored_bytes,
                saved_duration: std::time::Duration::from_nanos(manifest.execution_duration_ns),
            })
        };

        match restore() {
            Ok(output) => Ok(TaskCacheRestore::Hit(output)),
            Err(err) => {
                warn!("ignoring corrupt task cache entry {}: {err}", self.key);
                let _ = self.store.remove(&self.key).await;
                Ok(TaskCacheRestore::Miss(TaskCacheMissReason::CorruptEntry))
            }
        }
    }

    fn exceeded_max_age(&self) -> Result<bool> {
        let Some(max_age) = self.limits.max_age else {
            return Ok(false);
        };
        Ok(task_cache_limit_entry(&self.cache_dir, &self.key)?
            .is_some_and(|entry| entry.last_accessed.elapsed().unwrap_or_default() > max_age))
    }

    /// Stores a successful task's declared outputs and captured logs.
    pub(crate) async fn store(
        &self,
        task: &Task,
        output: &[TaskCacheOutput],
        execution_duration: std::time::Duration,
    ) -> Result<()> {
        let roots = resolve_output_roots(task, &self.root, true)?;
        let roots = remove_nested_roots(roots);
        for root in &roots {
            ensure_no_symlink_ancestors(&self.root, root)?;
        }

        let entry_lock = self.entry_lock()?;
        let write = self.store.begin_write(&self.key)?;

        let output_bytes = output.iter().fold(0_u64, |total, line| {
            let bytes = match line {
                TaskCacheOutput::Stdout(line) | TaskCacheOutput::Stderr(line) => line.len() as u64,
            };
            total.saturating_add(bytes)
        });
        let archive_bytes = if !roots.is_empty() {
            let output_matcher = build_output_matcher(&self.root, &task.outputs.patterns())?;
            write_archive(
                write.artifact_path(),
                &self.root,
                &roots,
                &output_matcher,
                &DirPruner::for_outputs(&self.root, &task.outputs.patterns()),
            )?
        } else {
            0
        };
        let mut manifest = CacheManifest {
            format: CACHE_FORMAT_VERSION,
            key: self.key.clone(),
            task_identity: task_cache_identity(task, &self.root),
            artifact_checksum: None,
            roots,
            output: output.to_vec(),
            restored_bytes: archive_bytes.saturating_add(output_bytes),
            execution_duration_ns: execution_duration.as_nanos().min(u64::MAX as u128) as u64,
        };
        manifest.artifact_checksum = Some(calculate_artifact_checksum(
            &manifest,
            (!manifest.roots.is_empty()).then_some(write.artifact_path()),
        )?);
        self.store
            .commit(
                &self.key,
                &self.action,
                &write,
                &serde_json::to_vec(&manifest)?,
                !manifest.roots.is_empty(),
            )
            .await?;
        drop(entry_lock);
        if self.limits.configured()
            && let Err(err) = enforce_task_cache_limits(&self.cache_dir, self.limits)
        {
            warn!(
                "failed to enforce task cache limits in {}: {err}",
                self.cache_dir.display()
            );
        }
        Ok(())
    }

    fn entry_lock(&self) -> Result<fslock::LockFile> {
        task_cache_entry_lock(&self.cache_dir, &self.key)
    }

    fn read_manifest(&self, contents: &[u8]) -> Result<CacheManifest> {
        let manifest: CacheManifest = serde_json::from_slice(contents)?;
        if manifest.format != CACHE_FORMAT_VERSION || manifest.key != self.key {
            bail!("task cache manifest does not match cache key");
        }
        Ok(manifest)
    }
}

fn cleanup_abandoned_partial_writes_once(cache_dir: &Path) {
    if !cache_dir.is_dir() {
        return;
    }
    let should_clean = CLEANED_PARTIAL_CACHE_DIRS
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .insert(cache_dir.to_path_buf());
    if should_clean && let Err(err) = cleanup_abandoned_partial_writes(cache_dir) {
        CLEANED_PARTIAL_CACHE_DIRS
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(cache_dir);
        warn!(
            "failed to clean abandoned task cache writes in {}: {err}",
            cache_dir.display()
        );
    }
}

fn cleanup_abandoned_partial_writes(cache_dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(cache_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let mut candidates = BTreeMap::<String, Vec<PathBuf>>::new();
    for entry in entries {
        let path = entry?.path();
        if let Some(key) = partial_cache_key(&path) {
            candidates.entry(key.to_string()).or_default().push(path);
        }
    }
    for (key, paths) in candidates {
        let _entry_lock = task_cache_entry_lock(cache_dir, &key)?;
        for path in paths {
            if path.exists() {
                remove_cache_file(&path)?;
            }
        }
    }
    Ok(())
}

fn partial_cache_key(path: &Path) -> Option<&str> {
    let filename = path.file_name()?.to_str()?;
    let stem = filename
        .strip_suffix(".tar.zst")
        .or_else(|| filename.strip_suffix(".json"))?;
    let (key, nonce) = stem.split_once(".part-")?;
    (!key.is_empty() && !nonce.is_empty()).then_some(key)
}

fn task_cache_limits() -> Result<TaskCacheLimits> {
    let settings = Settings::get();
    let max_age = settings
        .task
        .cache_max_age
        .as_deref()
        .map(duration::parse_duration)
        .transpose()
        .wrap_err("invalid task.cache_max_age")?
        .filter(|age| !age.is_zero());
    let max_size = settings
        .task
        .cache_max_size
        .as_deref()
        .map(|size| {
            size.parse::<ByteSize>()
                .map(|size| size.as_u64())
                .map_err(|err| eyre!(err))
        })
        .transpose()
        .wrap_err("invalid task.cache_max_size")?
        .filter(|size| *size > 0);
    Ok(TaskCacheLimits { max_size, max_age })
}

struct TaskCacheLimitEntry {
    key: String,
    size: u64,
    /// The manifest, plus the archive when the entry has one.
    files: u64,
    last_accessed: SystemTime,
}

fn enforce_task_cache_limits(cache_dir: &Path, limits: TaskCacheLimits) -> Result<()> {
    evict_task_cache_entries(cache_dir, limits, None).map(|_| ())
}

/// Removes the least recently used entries until the cache is within `limits`.
///
/// An entry's archive and manifest go together, aged by the entry's last use:
/// the later modification time of the two, which a restore or a current-output
/// replay refreshes. With `prune` set, removals are announced as `mise cache
/// prune` reports them, and a dry run only reports.
fn evict_task_cache_entries(
    cache_dir: &Path,
    limits: TaskCacheLimits,
    prune: Option<&PruneOptions>,
) -> Result<PruneResults> {
    let mut results = PruneResults::default();
    let mut entries = task_cache_limit_entries(cache_dir)?;
    entries.sort_by(|a, b| {
        a.last_accessed
            .cmp(&b.last_accessed)
            .then_with(|| a.key.cmp(&b.key))
    });
    let mut total_size = entries
        .iter()
        .fold(0_u64, |total, entry| total.saturating_add(entry.size));
    let mut remove = BTreeSet::new();
    if let Some(max_age) = limits.max_age {
        for entry in &entries {
            if entry.last_accessed.elapsed().unwrap_or_default() > max_age {
                remove.insert(entry.key.clone());
                total_size = total_size.saturating_sub(entry.size);
            }
        }
    }
    if let Some(max_size) = limits.max_size {
        for entry in &entries {
            if total_size <= max_size {
                break;
            }
            if remove.insert(entry.key.clone()) {
                total_size = total_size.saturating_sub(entry.size);
            }
        }
    }
    for entry in entries.iter().filter(|entry| remove.contains(&entry.key)) {
        let manifest = cache_dir.join(format!("{}.json", entry.key));
        if prune.is_some_and(|opts| opts.dry_run) {
            announce_prune(&manifest, prune);
            results += PruneResults {
                size: entry.size,
                count: entry.files,
            };
            continue;
        }
        let _entry_lock = task_cache_entry_lock(cache_dir, &entry.key)?;
        let Some(current) = task_cache_limit_entry(cache_dir, &entry.key)? else {
            continue;
        };
        if current.last_accessed > entry.last_accessed {
            continue;
        }
        announce_prune(&manifest, prune);
        remove_cache_file(&cache_dir.join(format!("{}.tar.zst", entry.key)))?;
        remove_cache_file(&manifest)?;
        results += PruneResults {
            size: current.size,
            count: current.files,
        };
    }
    Ok(results)
}

fn announce_prune(path: &Path, prune: Option<&PruneOptions>) {
    match prune {
        Some(opts) if opts.dry_run || opts.verbose => {
            info!("pruning {}", file::display_path(path))
        }
        Some(_) => debug!("pruning {}", file::display_path(path)),
        None => {}
    }
}

/// Prunes the task artifact cache for `mise cache prune` and the automatic
/// sweep.
///
/// The generic sweep ages each file by its access time, which can take an
/// entry's archive and leave its manifest, a corrupt entry. This removes
/// entries whole by their last use, the measure `task.cache_max_age` uses, and
/// applies that setting when it is set; otherwise `age`, the prune age.
pub(crate) fn prune_task_cache(cache_dir: &Path, opts: &PruneOptions) -> Result<PruneResults> {
    let max_age = task_cache_limits()?.max_age.unwrap_or(opts.age);
    prune_task_cache_entries(cache_dir, max_age, opts)
}

fn prune_task_cache_entries(
    cache_dir: &Path,
    max_age: Duration,
    opts: &PruneOptions,
) -> Result<PruneResults> {
    if !cache_dir.is_dir() {
        return Ok(PruneResults::default());
    }
    let limits = TaskCacheLimits {
        max_age: Some(max_age),
        max_size: None,
    };
    let mut results = evict_task_cache_entries(cache_dir, limits, Some(opts))?;
    // What is left and belongs to no entry: an archive whose manifest is gone,
    // an abandoned partial write, or the remote store's staging directory.
    for dir_entry in fs::read_dir(cache_dir)? {
        let path = dir_entry?.path();
        let Ok(metadata) = path.symlink_metadata() else {
            continue;
        };
        if metadata.is_dir() {
            results += crate::cache::prune(&path, opts)?;
            continue;
        }
        let partial_key = partial_cache_key(&path);
        let key = partial_key.or_else(|| {
            let filename = path.file_name()?.to_str()?;
            filename
                .strip_suffix(".tar.zst")
                .or_else(|| filename.strip_suffix(".json"))
        });
        if partial_key.is_none()
            && key.is_some_and(|key| cache_dir.join(format!("{key}.json")).exists())
        {
            // Part of an entry that is still in use.
            continue;
        }
        if metadata.modified()?.elapsed().unwrap_or_default() <= max_age {
            continue;
        }
        announce_prune(&path, Some(opts));
        if !opts.dry_run {
            let _entry_lock = key
                .map(|key| task_cache_entry_lock(cache_dir, key))
                .transpose()?;
            // A writer may have published this key while the lock was awaited.
            // Look again at what the lock now protects.
            if partial_key.is_none()
                && key.is_some_and(|key| cache_dir.join(format!("{key}.json")).exists())
            {
                continue;
            }
            let Ok(current) = path.symlink_metadata() else {
                continue;
            };
            if current
                .modified()
                .is_ok_and(|modified| modified.elapsed().unwrap_or_default() <= max_age)
            {
                continue;
            }
            remove_cache_file(&path)?;
        }
        results += PruneResults {
            size: metadata.len(),
            count: 1,
        };
    }
    Ok(results)
}

fn task_cache_limit_entries(cache_dir: &Path) -> Result<Vec<TaskCacheLimitEntry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(cache_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json")
            || partial_cache_key(&path).is_some()
        {
            continue;
        }
        let Some(key) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if let Some(entry) = task_cache_limit_entry(cache_dir, key)? {
            entries.push(entry);
        }
    }
    Ok(entries)
}

fn task_cache_limit_entry(cache_dir: &Path, key: &str) -> Result<Option<TaskCacheLimitEntry>> {
    let manifest_path = cache_dir.join(format!("{key}.json"));
    let manifest = match fs::metadata(&manifest_path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let archive = fs::metadata(cache_dir.join(format!("{key}.tar.zst"))).ok();
    let last_accessed = archive
        .as_ref()
        .and_then(|metadata| metadata.modified().ok())
        .into_iter()
        .chain(manifest.modified().ok())
        .max()
        .unwrap_or(UNIX_EPOCH);
    Ok(Some(TaskCacheLimitEntry {
        key: key.to_string(),
        files: 1 + u64::from(archive.is_some()),
        size: manifest
            .len()
            .saturating_add(archive.map_or(0, |metadata| metadata.len())),
        last_accessed,
    }))
}

pub(crate) fn calculate_artifact_checksum(
    manifest: &CacheManifest,
    archive_path: Option<&Path>,
) -> Result<String> {
    #[derive(Serialize)]
    struct ArtifactChecksumMaterial<'a> {
        format: u8,
        roots: &'a [PathBuf],
        output: &'a [TaskCacheOutput],
        restored_bytes: u64,
        execution_duration_ns: u64,
        archive_checksum: Option<String>,
    }

    let archive_checksum = archive_path
        .map(|path| hash::file_hash_blake3(path, None))
        .transpose()?;
    let material = ArtifactChecksumMaterial {
        format: ARTIFACT_CHECKSUM_FORMAT,
        roots: &manifest.roots,
        output: &manifest.output,
        restored_bytes: manifest.restored_bytes,
        execution_duration_ns: manifest.execution_duration_ns,
        archive_checksum,
    };
    let encoded = serde_json::to_string(&material)?;
    Ok(format!("blake3:{}", hash::hash_blake3_to_str(&encoded)))
}

fn verify_artifact_checksum(manifest: &CacheManifest, archive_path: Option<&Path>) -> Result<()> {
    let Some(expected) = &manifest.artifact_checksum else {
        return Ok(());
    };
    let archive_path = if manifest.roots.is_empty() {
        None
    } else {
        Some(archive_path.ok_or_else(|| eyre!("task cache archive is missing"))?)
    };
    let actual = calculate_artifact_checksum(manifest, archive_path)?;
    if actual != *expected {
        bail!("task cache artifact checksum mismatch");
    }
    Ok(())
}

pub fn task_cache_entries(task: &Task, root: &Path) -> Result<Vec<TaskCacheEntry>> {
    Ok(task_cache_entries_for(&[(task, root)])?
        .pop()
        .unwrap_or_default())
}

/// Lists the cache entries of several tasks while reading the cache directory once.
///
/// Returns one list per requested task, in the order given. The directory holds the
/// manifests of every task, so scanning it per task would cost tasks × entries.
pub fn task_cache_entries_for(tasks: &[(&Task, &Path)]) -> Result<Vec<Vec<TaskCacheEntry>>> {
    Settings::get().ensure_experimental(mise_config::experimental::TASK_CACHE.what)?;
    let mut results = tasks.iter().map(|_| Vec::new()).collect::<Vec<_>>();
    let cache_dir = task_cache_dir();
    if !cache_dir.is_dir() {
        return Ok(results);
    }
    struct Requested {
        identity: String,
        current_key: Option<String>,
    }
    let requested = tasks
        .iter()
        .map(|(task, root)| Requested {
            identity: task_cache_identity(task, root),
            current_key: file::read_to_string(task_cache_state_path(task, root))
                .ok()
                .map(|key| key.trim().to_string()),
        })
        .collect_vec();
    // which requested tasks a manifest belongs to, and whether by verified identity
    let owners = |manifest: &CacheManifest| {
        requested
            .iter()
            .enumerate()
            .filter_map(|(idx, req)| {
                let by_identity = manifest.task_identity == req.identity;
                let by_legacy_current = manifest.task_identity.is_empty()
                    && req.current_key.as_deref() == Some(manifest.key.as_str());
                (by_identity || by_legacy_current).then_some((idx, by_identity))
            })
            .collect_vec()
    };
    let read_manifest = |path: &Path| -> Option<CacheManifest> {
        // manifests are renamed into place, so an unlocked read sees a whole file or none
        let contents = fs::read(path).ok()?;
        match serde_json::from_slice(&contents) {
            Ok(manifest) => Some(manifest),
            Err(err) => {
                warn!(
                    "ignoring unreadable task cache manifest {}: {err}",
                    path.display()
                );
                None
            }
        }
    };
    for entry in fs::read_dir(&cache_dir)? {
        let entry = entry?;
        let manifest_path = entry.path();
        if manifest_path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        if manifest_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.contains(".part-"))
        {
            continue;
        }
        let Some(key) = manifest_path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        // Skip other tasks' entries without taking their lock.
        let Some(manifest) = read_manifest(&manifest_path) else {
            continue;
        };
        if owners(&manifest).is_empty() {
            continue;
        }
        // Re-read under the lock so a concurrent rewrite or removal is observed.
        let _entry_lock = task_cache_entry_lock(&cache_dir, key)?;
        let Some(manifest) = read_manifest(&manifest_path) else {
            continue;
        };
        let owners = owners(&manifest);
        if owners.is_empty() {
            continue;
        }
        let archive_path = cache_dir.join(format!("{}.tar.zst", manifest.key));
        let Ok(manifest_metadata) = fs::metadata(&manifest_path) else {
            continue;
        };
        let archive_metadata = fs::metadata(&archive_path).ok();
        let last_accessed = archive_metadata
            .as_ref()
            .and_then(|metadata| metadata.modified().ok())
            .into_iter()
            .chain(manifest_metadata.modified().ok())
            .filter_map(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
            .max()
            .unwrap_or_default();
        let size_bytes = manifest_metadata
            .len()
            .saturating_add(archive_metadata.map_or(0, |metadata| metadata.len()));
        for (idx, identity_verified) in owners {
            results[idx].push(TaskCacheEntry {
                current: requested[idx].current_key.as_deref() == Some(manifest.key.as_str()),
                key: manifest.key.clone(),
                identity_verified,
                artifact_checksum: manifest.artifact_checksum.clone(),
                size_bytes,
                restored_bytes: manifest.restored_bytes,
                execution_duration_ns: manifest.execution_duration_ns,
                last_accessed,
                outputs: manifest.roots.clone(),
            });
        }
    }
    for entries in &mut results {
        entries.sort_by(|a, b| {
            b.last_accessed
                .cmp(&a.last_accessed)
                .then_with(|| a.key.cmp(&b.key))
        });
    }
    Ok(results)
}

pub fn clear_task_cache(task: &Task, root: &Path) -> Result<TaskCacheClearResult> {
    clear_task_caches(&[(task, root)])
}

/// Clears the cache entries of several tasks while reading the cache directory twice
/// in total: once to list their entries and once to find their partial writes.
pub fn clear_task_caches(tasks: &[(&Task, &Path)]) -> Result<TaskCacheClearResult> {
    let entries = task_cache_entries_for(tasks)?;
    let cache_dir = task_cache_dir();
    let mut size_bytes = 0_u64;
    let mut entry_count = 0;
    let mut legacy_entries = 0;
    // A manifest can belong to more than one requested task; remove it once.
    let mut removed = BTreeSet::new();
    for entry in entries.iter().flatten() {
        if !entry.identity_verified {
            legacy_entries += 1;
            continue;
        }
        if !removed.insert(entry.key.clone()) {
            continue;
        }
        size_bytes = size_bytes.saturating_add(entry.size_bytes);
        entry_count += 1;
        let _entry_lock = task_cache_entry_lock(&cache_dir, &entry.key)?;
        remove_cache_file(&cache_dir.join(format!("{}.tar.zst", entry.key)))?;
        remove_cache_file(&cache_dir.join(format!("{}.json", entry.key)))?;
    }
    if legacy_entries > 0 {
        warn!(
            "skipping {legacy_entries} legacy task cache entries because ownership cannot be verified; use `mise cache clear` to remove them"
        );
    }
    let identities = tasks
        .iter()
        .map(|(task, root)| task_cache_identity(task, root))
        .collect::<BTreeSet<_>>();
    let partial_entries = match fs::read_dir(&cache_dir) {
        Ok(entries) => Some(entries),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    for entry in partial_entries.into_iter().flatten() {
        let entry = entry?;
        let manifest_path = entry.path();
        let Some(stem) = manifest_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| stem.contains(".part-"))
        else {
            continue;
        };
        if manifest_path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(key) = stem.split_once(".part-").map(|(key, _)| key) else {
            continue;
        };
        let _entry_lock = task_cache_entry_lock(&cache_dir, key)?;
        let Ok(contents) = fs::read(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<CacheManifest>(&contents) else {
            continue;
        };
        if !identities.contains(&manifest.task_identity) {
            continue;
        }
        let archive_path = cache_dir.join(format!("{stem}.tar.zst"));
        size_bytes = size_bytes
            .saturating_add(fs::metadata(&manifest_path).map_or(0, |metadata| metadata.len()))
            .saturating_add(fs::metadata(&archive_path).map_or(0, |metadata| metadata.len()));
        entry_count += 1;
        remove_cache_file(&manifest_path)?;
        remove_cache_file(&archive_path)?;
    }
    for (task, root) in tasks {
        remove_cache_file(&task_cache_state_path(task, root))?;
    }
    Ok(TaskCacheClearResult {
        entries: entry_count,
        size_bytes,
    })
}

fn remove_cache_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn task_cache_entry_lock(cache_dir: &Path, key: &str) -> Result<fslock::LockFile> {
    crate::lock_file::LockFile::new(&cache_dir.join(format!("{key}.json")))
        .with_callback(|path| debug!("waiting for task cache entry lock {}", path.display()))
        .lock()
}

fn task_cache_identity(task: &Task, root: &Path) -> String {
    hash::hash_blake3_to_str(&format!(
        "{}\0{}\0{:?}\0{}",
        root.display(),
        task.name,
        task.run_phase,
        task.config_source.display()
    ))
}

fn task_cache_state_path(task: &Task, root: &Path) -> PathBuf {
    dirs::STATE
        .join("task-artifacts")
        .join(format!("{}.key", task_cache_identity(task, root)))
}

impl TaskCacheKeyExplanation {
    pub(crate) fn to_json(&self, task: &str, cache_key: &str) -> Result<String> {
        #[derive(Serialize)]
        struct Output<'a> {
            task: &'a str,
            cache_key: &'a str,
            #[serde(flatten)]
            explanation: &'a TaskCacheKeyExplanation,
        }

        Ok(serde_json::to_string(&Output {
            task,
            cache_key,
            explanation: self,
        })?)
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        let mut lines = vec![
            "cache key inputs:".to_string(),
            format!("  cache format: {}", self.format),
            format!("  action version: {}", self.action_version),
            "  task definition: included".to_string(),
            format!("  sources: {} files", self.source_paths.len()),
        ];
        lines.extend(
            self.source_paths
                .iter()
                .map(|path| format!("    source: {}", display_cache_path(path))),
        );
        lines.push(format!("  output patterns: {}", self.output_patterns.len()));
        lines.extend(
            self.output_patterns
                .iter()
                .map(|pattern| format!("    pattern: {}", display_cache_text(pattern))),
        );
        lines.push(format!("  resolved outputs: {}", self.output_paths.len()));
        lines.extend(
            self.output_paths
                .iter()
                .map(|path| format!("    output: {}", display_cache_path(path))),
        );
        lines.push(format!(
            "  dependencies: {} artifact keys",
            self.dependency_count
        ));
        lines.extend(self.environment.iter().map(|(name, is_set)| {
            let state = if *is_set { "set" } else { "unset" };
            format!("  environment {name}: {state}")
        }));
        lines.push(format!("  command inputs: {}", self.command_input_count));
        lines.extend(self.vars.iter().map(|name| format!("  variable: {name}")));
        lines.push(format!("  tools: {} resolved versions", self.tool_count));
        lines.push(format!("  platform: {}-{}", self.os, self.arch));
        lines
    }
}

fn display_cache_path(path: &Path) -> String {
    display_cache_text(&crate::file::display_path(path))
}

fn display_cache_text(text: &str) -> String {
    text.escape_debug().to_string()
}

/// Returns the versioned directory containing task artifact cache entries.
pub(crate) fn task_cache_dir() -> PathBuf {
    Settings::get()
        .task
        .cache_dir
        .clone()
        .unwrap_or_else(|| dirs::CACHE.join("task-artifacts"))
        .join(CACHE_DIR_VERSION)
}

pub(crate) fn validate_config(task: &Task, root: &Path) -> Result<()> {
    if task.sources.is_empty() {
        bail!("task {} cache requires at least one source", task.name);
    }
    if task.outputs.is_auto() {
        bail!(
            "task {} cache requires explicit outputs or outputs = []",
            task.name
        );
    }
    if let Some(command) = task.cache.as_ref().and_then(|cache| {
        cache
            .command_inputs
            .iter()
            .find(|command| command.trim().is_empty())
    }) {
        bail!(
            "task {} cache command input must not be empty: {command:?}",
            task.name
        );
    }
    validate_output_patterns(task, root)
}

/// Check that every output the task declares is a path beneath `root` that mise can
/// archive and put back, which is what storing or sending the outputs relies on.
pub(crate) fn validate_output_patterns(task: &Task, root: &Path) -> Result<()> {
    let patterns = task.outputs.patterns();
    if !patterns.is_empty() && output_glob_patterns(&patterns).is_empty() {
        bail!(
            "task {} cache outputs require at least one non-excluded pattern",
            task.name
        );
    }
    for output in &patterns {
        let path = if let Some(body) = output.strip_prefix('!') {
            PathBuf::from(body)
        } else if let Some(body) = output.strip_prefix("\\!") {
            PathBuf::from(format!("!{body}"))
        } else {
            PathBuf::from(&output)
        };
        ensure_safe_relative(&path).wrap_err_with(|| {
            format!(
                "task {} cache output must stay within {}: {output}",
                task.name,
                root.display()
            )
        })?;
    }
    build_output_matcher(root, &patterns)
        .wrap_err_with(|| format!("task {} has an invalid cache output pattern", task.name))?;
    Ok(())
}

/// Archive the outputs `task` declares, as they are beneath `root` now, into `path`: the
/// archive a cache entry holds. An output that does not exist is left out.
pub fn pack_outputs(task: &Task, root: &Path, path: &Path) -> Result<()> {
    validate_output_patterns(task, root)?;
    let roots = remove_nested_roots(resolve_output_roots(task, root, false)?);
    for output in &roots {
        ensure_no_symlink_ancestors(root, output)?;
    }
    let roots = existing_outputs(root, roots)?;
    let patterns = task.outputs.patterns();
    write_archive(
        path,
        root,
        &roots,
        &build_output_matcher(root, &patterns)?,
        &DirPruner::for_outputs(root, &patterns),
    )?;
    Ok(())
}

/// The `outputs` that exist beneath `root`. One that cannot be looked at is an error,
/// not a missing output: the machine that gets the archive removes what it lacks.
fn existing_outputs(root: &Path, outputs: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    let mut existing = Vec::new();
    for output in outputs {
        match fs::symlink_metadata(root.join(&output)) {
            Ok(_) => existing.push(output),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(err) => {
                return Err(err)
                    .wrap_err_with(|| format!("failed to inspect output {}", output.display()));
            }
        }
    }
    Ok(existing)
}

/// The outputs `task` declares that exist beneath `root`, as [`pack_outputs`] selects
/// them: files, symbolic links and directories, without what the task's patterns exclude.
pub(crate) fn output_entries(task: &Task, root: &Path) -> Result<Vec<PathBuf>> {
    let patterns = task.outputs.patterns();
    let matcher = build_output_matcher(root, &patterns)?;
    let pruner = DirPruner::for_outputs(root, &patterns);
    let roots = remove_nested_roots(resolve_output_roots(task, root, false)?);
    let mut entries = BTreeSet::new();
    for output in existing_outputs(root, roots)? {
        let output = root.join(output);
        if fs::symlink_metadata(&output)?.file_type().is_symlink() {
            if is_output(&matcher, &output, false) {
                entries.insert(output);
            }
            continue;
        }
        for entry in pruner.walk_dir(&output, false) {
            let entry = entry?;
            if is_output(&matcher, entry.path(), entry.file_type().is_dir()) {
                entries.insert(entry.into_path());
            }
        }
    }
    Ok(entries.into_iter().collect())
}

/// Replace the outputs of `task` beneath `root` with those in `archive`, which
/// [`pack_outputs`] wrote on another machine. The archive is held to the task's declared
/// outputs the way a cache entry is: one that holds anything else changes nothing and fails.
/// A declared output the archive lacks is removed, so `root` ends up with the outputs the
/// other machine had; what the task's patterns exclude beneath an output stays as it is
/// here. Returns what the archive held, as paths relative to `root`.
pub(crate) fn install_output_archive(
    task: &Task,
    root: &Path,
    archive: &Path,
) -> Result<Vec<PathBuf>> {
    validate_output_patterns(task, root)?;
    let _output_lock =
        crate::lock_file::LockFile::new(&root.join(".mise-task-artifact-cache-output")).lock()?;
    let staging = tempfile::Builder::new()
        .prefix(".mise-task-cache-")
        .tempdir_in(root)?;
    file::untar(
        archive,
        staging.path(),
        ExtractionFormat::TarZst,
        &ExtractOptions {
            preserve_mtime: false,
            ..Default::default()
        },
    )?;
    let roots = remove_nested_roots(resolve_output_roots(task, staging.path(), false)?)
        .into_iter()
        .filter(|output| fs::symlink_metadata(staging.path().join(output)).is_ok())
        .collect_vec();
    // `ensure_declared_outputs` checks what is beneath the roots; nothing may be beside them.
    let mut received = Vec::new();
    for entry in WalkDir::new(staging.path())
        .min_depth(1)
        .follow_links(false)
    {
        let entry = entry?;
        let rel = entry.path().strip_prefix(staging.path())?;
        if !roots
            .iter()
            .any(|output| rel.starts_with(output) || output.starts_with(rel))
        {
            bail!("the archive contains undeclared output {}", rel.display());
        }
        received.push(rel.to_path_buf());
    }
    for rel in &roots {
        ensure_no_symlink_ancestors(staging.path(), rel)?;
        ensure_no_symlink_ancestors(root, rel)?;
    }
    let output_matcher = build_output_matcher(root, &task.outputs.patterns())?;
    ensure_declared_outputs(task, staging.path(), &roots, &output_matcher)?;
    let mut remove = resolve_output_roots(task, root, false)?;
    remove.extend(roots.iter().cloned());
    let remove = remove_nested_roots(remove);
    for rel in &remove {
        ensure_no_symlink_ancestors(root, rel)?;
    }
    // An output directory the archive lacks goes, but not what the task excludes beneath
    // it: that is put back into a directory of its own.
    let mut install = roots;
    for rel in &remove {
        if !install.iter().any(|output| output.starts_with(rel))
            && holds_excluded(&root.join(rel), &output_matcher)?
        {
            file::create_dir_all(staging.path().join(rel))?;
            install.push(rel.clone());
        }
    }
    install_transactionally(
        root,
        staging.path(),
        &install,
        &remove,
        Some(&output_matcher),
    )?;
    Ok(received)
}

/// Whether the directory `output` holds a file or symbolic link that `matcher` excludes
/// from the task's outputs.
fn holds_excluded(output: &Path, matcher: &Override) -> Result<bool> {
    if !fs::symlink_metadata(output).is_ok_and(|metadata| metadata.is_dir()) {
        return Ok(false);
    }
    for entry in WalkDir::new(output).follow_links(false) {
        let entry = entry?;
        if !entry.file_type().is_dir() && !is_output(matcher, entry.path(), false) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn ensure_safe_relative(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        bail!("path must be a non-empty relative path");
    }
    if path.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        bail!("path must not escape the task directory");
    }
    if !path.components().any(|c| matches!(c, Component::Normal(_))) {
        bail!("path must identify an output beneath the task directory");
    }
    Ok(())
}

pub(crate) fn resolve_output_roots(
    task: &Task,
    root: &Path,
    require_matches: bool,
) -> Result<Vec<PathBuf>> {
    let mut resolved = BTreeSet::new();
    let patterns = task.outputs.patterns();
    let matcher = build_output_matcher(root, &patterns)?;
    let pruner = crate::task::task_source_checker::DirPruner::for_outputs(root, &patterns);
    for output in output_glob_patterns(&patterns) {
        ensure_safe_relative(Path::new(&output))?;
        if crate::task::task_source_checker::is_glob_pattern(&output) {
            let mut glob_matched = false;
            for expanded in expand_enumeration_patterns(&output)? {
                ensure_safe_relative(Path::new(&expanded))?;
                let full = root.join(expanded);
                let mut walker = glob_walk_pruned(&full, false, &pruner)?;
                for entry in walker.by_ref() {
                    let path = match entry {
                        Ok(entry) => entry.into_path(),
                        Err(err) => match symlink_walk_error_path(&err) {
                            Some(path) => path.to_path_buf(),
                            None => return Err(err.into()),
                        },
                    };
                    glob_matched = true;
                    let rel = path.strip_prefix(root)?.to_path_buf();
                    ensure_safe_relative(&rel)?;
                    let is_dir = fs::symlink_metadata(&path)?.is_dir();
                    if is_output(&matcher, &path, is_dir) {
                        resolved.insert(rel);
                    }
                }
                if !glob_matched && walker.pruned() {
                    glob_matched = glob_has_entries(&full, true);
                }
            }
            if require_matches && !glob_matched {
                bail!("output pattern {output:?} matched no files");
            }
        } else {
            let rel = PathBuf::from(&output);
            let abs = root.join(&rel);
            let is_dir = fs::symlink_metadata(&abs)
                .map(|metadata| metadata.is_dir())
                .unwrap_or(false);
            if !is_output(&matcher, &abs, is_dir) {
                continue;
            }
            if require_matches && !abs.exists() && fs::symlink_metadata(&abs).is_err() {
                bail!("output {} does not exist", rel.display());
            }
            resolved.insert(rel);
        }
    }
    Ok(resolved.into_iter().collect())
}

fn remove_nested_roots(mut roots: Vec<PathBuf>) -> Vec<PathBuf> {
    roots.sort_by_key(|path| path.components().count());
    let mut result = Vec::<PathBuf>::new();
    for root in roots {
        if !result.iter().any(|parent| root.starts_with(parent)) {
            result.push(root);
        }
    }
    result.sort();
    result
}

fn ensure_no_symlink_ancestors(root: &Path, rel: &Path) -> Result<()> {
    let mut current = root.to_path_buf();
    let component_count = rel.components().count();
    for component in rel.components().take(component_count.saturating_sub(1)) {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                bail!(
                    "output path {} traverses symlink ancestor {}",
                    rel.display(),
                    current.display()
                );
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// Reject a staged entry that would install anything the task does not declare
/// as an output. An entry's roots and contents come from the cache, which for a
/// remote cache is whoever serves or publishes it, so they are held to the same
/// selection `store` applies when it writes an entry: otherwise an entry could
/// create files such as `mise.local.toml` or a git hook next to the outputs.
fn ensure_declared_outputs(
    task: &Task,
    staging: &Path,
    roots: &[PathBuf],
    matcher: &Override,
) -> Result<()> {
    let declared = resolve_output_roots(task, staging, false)?;
    for root in roots {
        if !declared.contains(root) {
            bail!(
                "task cache entry contains undeclared output {}",
                root.display()
            );
        }
        let staged_root = staging.join(root);
        if fs::symlink_metadata(&staged_root)?.file_type().is_symlink() {
            continue;
        }
        for entry in WalkDir::new(&staged_root).follow_links(false) {
            let entry = entry?;
            let rel = entry.path().strip_prefix(staging)?;
            let is_dir = entry.file_type().is_dir();
            if is_output(matcher, &matcher.path().join(rel), is_dir) {
                continue;
            }
            // `store` archives only selected entries, so an excluded directory is
            // staged only as the parent of one; its contents are checked in turn.
            if is_dir && fs::read_dir(entry.path())?.next().is_some() {
                continue;
            }
            bail!(
                "task cache entry contains undeclared output {}",
                rel.display()
            );
        }
    }
    Ok(())
}

fn install_transactionally(
    root: &Path,
    staging: &Path,
    install_roots: &[PathBuf],
    remove_roots: &[PathBuf],
    output_matcher: Option<&Override>,
) -> Result<()> {
    let backup = tempfile::Builder::new()
        .prefix(".mise-task-cache-backup-")
        .tempdir_in(root)?;
    let mut backed_up = Vec::new();
    for rel in remove_roots {
        let from = root.join(rel);
        match fs::symlink_metadata(&from) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                let err = eyre!(
                    "failed to inspect existing output {}: {err}",
                    from.display()
                );
                return rollback_after_error(backup, root, &[], &backed_up, err);
            }
        }
        let to = backup.path().join(rel);
        let backup_output = (|| -> Result<()> {
            if let Some(parent) = to.parent() {
                file::create_dir_all(parent)?;
            }
            fs::rename(&from, &to).wrap_err_with(|| format!("failed to back up {}", rel.display()))
        })();
        if let Err(err) = backup_output {
            return rollback_after_error(backup, root, &[], &backed_up, err);
        }
        backed_up.push(rel.clone());
    }

    if let Some(matcher) = output_matcher
        && let Err(err) = copy_excluded_outputs(backup.path(), staging, &backed_up, matcher)
    {
        return rollback_after_error(backup, root, &[], &backed_up, err);
    }

    let mut installed = Vec::new();
    for rel in install_roots {
        let from = staging.join(rel);
        let to = root.join(rel);
        let install = (|| -> Result<()> {
            ensure_no_symlink_ancestors(root, rel)?;
            if let Some(parent) = to.parent() {
                file::create_dir_all(parent)?;
            }
            fs::rename(&from, &to)
                .wrap_err_with(|| format!("failed to install cached output {}", rel.display()))
        })();
        if let Err(err) = install {
            return rollback_after_error(backup, root, &installed, &backed_up, err);
        }
        installed.push(rel.clone());
    }
    Ok(())
}

/// Merge files excluded from the cache back into the staged artifact before
/// replacing output roots. This keeps local-only output files intact on a
/// cache hit while selected files still come entirely from the artifact.
fn copy_excluded_outputs(
    backup: &Path,
    staging: &Path,
    roots: &[PathBuf],
    matcher: &Override,
) -> Result<()> {
    let mut directories = Vec::new();
    for root in roots {
        let backup_root = backup.join(root);
        let root_metadata = fs::symlink_metadata(&backup_root)?;
        if root_metadata.file_type().is_symlink() {
            if !is_output(matcher, &matcher.path().join(root), false) {
                let to = staging.join(root);
                if let Some(parent) = to.parent() {
                    file::create_dir_all(parent)?;
                }
                if fs::symlink_metadata(&to).is_err() {
                    file::make_symlink(&fs::read_link(&backup_root)?, &to)?;
                }
            }
            continue;
        }
        for entry in WalkDir::new(&backup_root).follow_links(false) {
            let entry = entry?;
            let from = entry.path();
            let rel = from.strip_prefix(backup)?;
            let metadata = fs::symlink_metadata(from)?;
            if is_output(matcher, &matcher.path().join(rel), metadata.is_dir()) {
                continue;
            }
            let to = staging.join(rel);
            ensure_no_symlink_ancestors(staging, rel)?;
            // The staged node comes from the cache entry; never write through its symlinks.
            if fs::symlink_metadata(&to).is_ok_and(|staged| staged.file_type().is_symlink()) {
                file::remove_all(&to)?;
            }
            if metadata.is_dir() {
                file::create_dir_all(&to)?;
                directories.push((
                    to,
                    metadata.permissions(),
                    metadata.accessed()?,
                    metadata.modified()?,
                ));
            } else if metadata.file_type().is_symlink() {
                if let Some(parent) = to.parent() {
                    file::create_dir_all(parent)?;
                }
                if fs::symlink_metadata(&to).is_err() {
                    file::make_symlink(&fs::read_link(from)?, &to)?;
                }
            } else if metadata.is_file() {
                if let Some(parent) = to.parent() {
                    file::create_dir_all(parent)?;
                }
                fs::copy(from, &to)?;
                fs::set_permissions(&to, metadata.permissions())?;
                file::set_times(&to, Some(metadata.accessed()?), Some(metadata.modified()?))?;
            }
        }
    }
    for (path, permissions, accessed, modified) in directories.into_iter().rev() {
        fs::set_permissions(&path, permissions)?;
        file::set_times(&path, Some(accessed), Some(modified))?;
    }
    Ok(())
}

fn rollback_after_error(
    backup: tempfile::TempDir,
    root: &Path,
    installed: &[PathBuf],
    backed_up: &[PathBuf],
    err: Report,
) -> Result<()> {
    if rollback_install(root, backup.path(), installed, backed_up) {
        Err(err)
    } else {
        let backup = backup.keep();
        Err(err).wrap_err_with(|| {
            format!(
                "cache restore rollback was incomplete; original outputs were preserved at {}",
                backup.display()
            )
        })
    }
}

fn rollback_install(
    root: &Path,
    backup: &Path,
    installed: &[PathBuf],
    backed_up: &[PathBuf],
) -> bool {
    let mut complete = true;
    for rel in installed.iter().rev() {
        if let Err(err) = file::remove_all(root.join(rel)) {
            complete = false;
            warn!(
                "failed to remove partial cache restore {}: {err}",
                rel.display()
            );
        }
    }
    for rel in backed_up.iter().rev() {
        let from = backup.join(rel);
        let to = root.join(rel);
        if let Some(parent) = to.parent()
            && let Err(err) = file::create_dir_all(parent)
        {
            complete = false;
            warn!(
                "failed to prepare cache restore rollback {}: {err}",
                rel.display()
            );
            continue;
        }
        if let Err(err) = fs::rename(&from, &to) {
            complete = false;
            warn!("failed to roll back cached output {}: {err}", rel.display());
        }
    }
    complete
}

fn write_archive(
    path: &Path,
    root: &Path,
    roots: &[PathBuf],
    output_matcher: &Override,
    pruner: &DirPruner,
) -> Result<u64> {
    let file = File::create(path)?;
    let encoder = zstd::Encoder::new(file, 0)?;
    let mut archive = Builder::new(encoder);
    let mut entries = BTreeMap::<PathBuf, PathBuf>::new();
    for rel_root in roots {
        let abs_root = root.join(rel_root);
        let root_metadata = fs::symlink_metadata(&abs_root)?;
        if root_metadata.file_type().is_symlink() {
            if is_output(output_matcher, &abs_root, false) {
                entries.insert(rel_root.clone(), abs_root);
            }
            continue;
        }
        for entry in pruner.walk_dir(&abs_root, false) {
            let entry = entry?;
            let abs = entry.path().to_path_buf();
            let rel = abs.strip_prefix(root)?.to_path_buf();
            ensure_safe_relative(&rel)?;
            if is_output(output_matcher, &abs, entry.file_type().is_dir()) {
                entries.insert(rel, abs);
            }
        }
    }

    let mut restored_bytes = 0_u64;
    for (rel, abs) in entries {
        let metadata = fs::symlink_metadata(&abs)?;
        let mut header = Header::new_gnu(if metadata.file_type().is_symlink() {
            EntryType::Symlink
        } else if metadata.is_dir() {
            EntryType::Directory
        } else {
            EntryType::File
        });
        header.set_mode(metadata_mode(&metadata));
        header.set_mtime(
            metadata
                .modified()
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        );
        if metadata.file_type().is_symlink() {
            header.set_size(0);
            archive.append_link(&mut header, &rel, fs::read_link(&abs)?)?;
        } else if metadata.is_dir() {
            header.set_size(0);
            archive.append_data(&mut header, &rel, std::io::empty())?;
        } else if metadata.is_file() {
            header.set_size(metadata.len());
            archive.append_data(&mut header, &rel, File::open(&abs)?)?;
            restored_bytes = restored_bytes.saturating_add(metadata.len());
        } else {
            bail!("unsupported output file type: {}", rel.display());
        }
    }
    let encoder = archive.into_inner()?;
    encoder.finish()?;
    Ok(restored_bytes)
}

#[cfg(unix)]
fn metadata_mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode()
}

#[cfg(not(unix))]
fn metadata_mode(metadata: &fs::Metadata) -> u32 {
    if metadata.permissions().readonly() {
        0o444
    } else {
        0o644
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn sources_changed_after_the_key_are_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.txt");
        fs::write(&path, "old").unwrap();
        let after_write = SystemTime::now() + Duration::from_secs(60);
        assert!(!source_changed_since(&path, after_write));
        let before_write = SystemTime::now() - Duration::from_secs(60);
        assert!(source_changed_since(&path, before_write));
        // content restored later still counts: the timestamps moved
        fs::write(&path, "old").unwrap();
        assert!(source_changed_since(&path, before_write));
        fs::remove_file(&path).unwrap();
        assert!(source_changed_since(&path, after_write));
    }

    #[test]
    fn config_deserializes_and_rejects_unknown_fields() {
        let config: TaskCacheConfig = toml::from_str(
            "enabled = true\naudit = true\nsandbox = true\nenv = ['PROFILE']\ncommand_inputs = ['node --version']",
        )
        .unwrap();
        assert!(config.enabled);
        assert!(config.audit);
        assert!(config.sandbox);
        assert_eq!(config.env, ["PROFILE"]);
        assert_eq!(config.command_inputs, ["node --version"]);
        assert!(toml::from_str::<TaskCacheConfig>("remote = true").is_err());
    }

    #[test]
    fn entry_locks_serialize_same_key_without_blocking_other_keys() {
        let cache_dir = tempfile::tempdir().unwrap();
        let held = task_cache_entry_lock(cache_dir.path(), "shared").unwrap();
        let _other = task_cache_entry_lock(cache_dir.path(), "independent").unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let cache_path = cache_dir.path().to_path_buf();

        let waiter = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _lock = task_cache_entry_lock(&cache_path, "shared").unwrap();
            acquired_tx.send(()).unwrap();
        });

        started_rx.recv().unwrap();
        assert!(acquired_rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(held);
        acquired_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        waiter.join().unwrap();
    }

    #[test]
    fn abandoned_partial_writes_are_removed_without_touching_complete_entries() {
        let cache_dir = tempfile::tempdir().unwrap();
        let abandoned_manifest = cache_dir.path().join("abandoned.part-deadbeef.json");
        let abandoned_archive = cache_dir.path().join("abandoned.part-deadbeef.tar.zst");
        let complete_manifest = cache_dir.path().join("complete.json");
        let unrelated = cache_dir.path().join("abandoned.part-deadbeef.txt");
        fs::write(&abandoned_manifest, "partial manifest").unwrap();
        fs::write(&abandoned_archive, "partial archive").unwrap();
        fs::write(&complete_manifest, "complete manifest").unwrap();
        fs::write(&unrelated, "unrelated").unwrap();

        cleanup_abandoned_partial_writes(cache_dir.path()).unwrap();

        assert!(!abandoned_manifest.exists());
        assert!(!abandoned_archive.exists());
        assert!(complete_manifest.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn active_partial_writes_are_not_removed_while_locked() {
        let cache_dir = tempfile::tempdir().unwrap();
        let partial_manifest = cache_dir.path().join("active.part-deadbeef.json");
        let partial_archive = cache_dir.path().join("active.part-deadbeef.tar.zst");
        fs::write(&partial_manifest, "partial manifest").unwrap();
        fs::write(&partial_archive, "partial archive").unwrap();
        let held = task_cache_entry_lock(cache_dir.path(), "active").unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let cache_path = cache_dir.path().to_path_buf();

        let cleanup = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            cleanup_abandoned_partial_writes(&cache_path).unwrap();
            finished_tx.send(()).unwrap();
        });

        started_rx.recv().unwrap();
        assert!(finished_rx.recv_timeout(Duration::from_millis(50)).is_err());
        assert!(partial_manifest.exists());
        assert!(partial_archive.exists());
        drop(held);
        finished_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cleanup.join().unwrap();
        assert!(!partial_manifest.exists());
        assert!(!partial_archive.exists());
    }

    #[test]
    fn missing_cache_directory_remains_eligible_for_partial_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let cache_dir = root.path().join("later-cache");
        cleanup_abandoned_partial_writes_once(&cache_dir);

        fs::create_dir(&cache_dir).unwrap();
        let abandoned = cache_dir.join("abandoned.part-deadbeef.json");
        fs::write(&abandoned, "partial manifest").unwrap();
        cleanup_abandoned_partial_writes_once(&cache_dir);

        assert!(!abandoned.exists());
    }

    #[test]
    fn cache_limits_remove_oldest_entries_by_size_and_age() {
        let cache_dir = tempfile::tempdir().unwrap();
        let write_entry = |key: &str, modified: SystemTime| {
            let manifest = cache_dir.path().join(format!("{key}.json"));
            let archive = cache_dir.path().join(format!("{key}.tar.zst"));
            fs::write(&manifest, [0_u8; 10]).unwrap();
            fs::write(&archive, [0_u8; 5]).unwrap();
            file::set_times(&manifest, None, Some(modified)).unwrap();
            file::set_times(&archive, None, Some(modified)).unwrap();
        };
        write_entry("oldest", UNIX_EPOCH + Duration::from_secs(100));
        write_entry("middle", UNIX_EPOCH + Duration::from_secs(200));
        write_entry("newest", SystemTime::now());

        enforce_task_cache_limits(
            cache_dir.path(),
            TaskCacheLimits {
                max_size: Some(30),
                max_age: None,
            },
        )
        .unwrap();

        assert!(!cache_dir.path().join("oldest.json").exists());
        assert!(cache_dir.path().join("middle.json").exists());
        assert!(cache_dir.path().join("newest.json").exists());

        enforce_task_cache_limits(
            cache_dir.path(),
            TaskCacheLimits {
                max_size: None,
                max_age: Some(Duration::from_secs(24 * 60 * 60)),
            },
        )
        .unwrap();

        assert!(!cache_dir.path().join("middle.json").exists());
        assert!(cache_dir.path().join("newest.json").exists());
    }

    #[test]
    fn prune_removes_task_cache_entries_whole_by_last_use() {
        let cache_dir = tempfile::tempdir().unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        let long_ago = SystemTime::now() - 60 * day;
        let write = |name: &str, accessed: SystemTime, modified: SystemTime| {
            let path = cache_dir.path().join(name);
            fs::write(&path, [0_u8; 5]).unwrap();
            file::set_times(&path, Some(accessed), Some(modified)).unwrap();
            path
        };
        // Used today, though restoring the cache left its archive's access
        // time behind: the case that left a manifest without its archive.
        let used = [
            write("used.json", long_ago, SystemTime::now()),
            write("used.tar.zst", long_ago, SystemTime::now()),
        ];
        let unused = [
            write("unused.json", long_ago, long_ago),
            write("unused.tar.zst", long_ago, long_ago),
        ];
        let orphan = write("orphan.tar.zst", long_ago, long_ago);
        let partial = write("busy.part-deadbeef.json", long_ago, long_ago);
        let opts = |dry_run| PruneOptions {
            dry_run,
            verbose: false,
            age: 30 * day,
            exclude: vec![],
        };

        let dry = prune_task_cache_entries(cache_dir.path(), 30 * day, &opts(true)).unwrap();
        assert_eq!(dry.count, 4);
        assert!(unused.iter().chain([&orphan, &partial]).all(|p| p.exists()));

        let removed = prune_task_cache_entries(cache_dir.path(), 30 * day, &opts(false)).unwrap();
        assert_eq!(removed, PruneResults { size: 20, count: 4 });
        assert!(used.iter().all(|p| p.exists()));
        assert!(!unused.iter().chain([&orphan, &partial]).any(|p| p.exists()));

        // `task.cache_max_age` replaces the prune age when it is set.
        let kept = prune_task_cache_entries(cache_dir.path(), 90 * day, &opts(false)).unwrap();
        assert_eq!(kept.count, 0);
        let stale = write("stale.json", long_ago, long_ago);
        prune_task_cache_entries(cache_dir.path(), 90 * day, &opts(false)).unwrap();
        assert!(stale.exists());
        prune_task_cache_entries(cache_dir.path(), day, &opts(false)).unwrap();
        assert!(!stale.exists());
    }

    #[test]
    fn older_manifests_default_stats_metadata() {
        let manifest: CacheManifest = serde_json::from_value(serde_json::json!({
            "format": 2,
            "key": "cache-key",
            "roots": [],
            "output": [],
        }))
        .unwrap();

        assert_eq!(manifest.restored_bytes, 0);
        assert_eq!(manifest.execution_duration_ns, 0);
        assert_eq!(manifest.task_identity, "");
        assert_eq!(manifest.artifact_checksum, None);
    }

    #[test]
    fn artifact_checksum_is_independent_of_cache_key_and_task_identity() {
        let mut manifest = CacheManifest {
            format: CACHE_FORMAT_VERSION,
            key: "first-key".into(),
            task_identity: "first-task".into(),
            artifact_checksum: None,
            roots: Vec::new(),
            output: vec![TaskCacheOutput::Stdout("result\n".into())],
            restored_bytes: 7,
            execution_duration_ns: 42,
        };
        let first = calculate_artifact_checksum(&manifest, None).unwrap();
        manifest.key = "second-key".into();
        manifest.task_identity = "second-task".into();
        let second = calculate_artifact_checksum(&manifest, None).unwrap();

        assert_eq!(first, second);
        assert!(first.starts_with("blake3:"));

        manifest.artifact_checksum = Some(second);
        let stale_archive = tempfile::NamedTempFile::new().unwrap();
        fs::write(stale_archive.path(), "stale archive").unwrap();
        verify_artifact_checksum(&manifest, Some(stale_archive.path())).unwrap();
    }

    #[test]
    fn cache_explanation_omits_environment_and_variable_values() {
        let explanation = TaskCacheKeyExplanation {
            format: CACHE_FORMAT_VERSION,
            action_version: 1,
            source_paths: vec![
                PathBuf::from("input.txt"),
                PathBuf::from("src/\x1b[2J\nfile.rs"),
            ],
            output_patterns: vec!["dist".into(), "!dist/private/**".into()],
            output_paths: vec![PathBuf::from("dist")],
            dependency_count: 1,
            environment: BTreeMap::from([("MISSING".into(), false), ("TOKEN".into(), true)]),
            command_input_count: 2,
            vars: vec!["password".into()],
            tool_count: 4,
            os: "linux",
            arch: "x86_64",
        };

        let output = explanation.lines().join("\n");
        assert!(output.contains("environment TOKEN: set"));
        assert!(output.contains("environment MISSING: unset"));
        assert!(output.contains("variable: password"));
        assert!(output.contains("sources: 2 files"));
        assert!(output.contains("source: input.txt"));
        // `display_cache_path` settles separators for display and then `escape_debug`s the
        // result, so on Windows the separator arrives doubled alongside the escaped control
        // characters this assertion is really about.
        #[cfg(windows)]
        assert!(
            output.contains(r"source: src\\\u{1b}[2J\nfile.rs"),
            "{output}"
        );
        #[cfg(not(windows))]
        assert!(
            output.contains(r"source: src/\u{1b}[2J\nfile.rs"),
            "{output}"
        );
        assert!(output.contains("pattern: !dist/private/**"));
        assert!(output.contains("output: dist"));
        assert!(output.contains("dependencies: 1 artifact keys"));
        assert!(output.contains("command inputs: 2"));
        assert!(output.contains("tools: 4 resolved versions"));
        assert!(!output.contains("secret"));
        assert!(!output.contains("hunter2"));

        let json = explanation.to_json("build", "cache-key").unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["task"], "build");
        assert_eq!(value["cache_key"], "cache-key");
        assert_eq!(value["source_paths"][0], "input.txt");
        assert_eq!(value["environment"]["TOKEN"], true);
        assert_eq!(value["environment"]["MISSING"], false);
        assert_eq!(value["command_input_count"], 2);
        assert!(!json.contains("secret"));
        assert!(!json.contains("hunter2"));
    }

    #[test]
    fn cache_miss_reasons_are_human_readable() {
        assert_eq!(
            TaskCacheMissReason::CorruptEntry.to_string(),
            "cache entry was corrupt"
        );
        assert_eq!(
            TaskCacheMissReason::DependencyWithoutKey.to_string(),
            "dependency completed without a cache key"
        );
        assert_eq!(
            TaskCacheMissReason::EntryNotFound.to_string(),
            "no matching cache entry"
        );
        assert_eq!(
            TaskCacheMissReason::Expired.to_string(),
            "cache entry exceeded its age limit"
        );
        assert_eq!(TaskCacheMissReason::Forced.to_string(), "forced execution");
        assert_eq!(
            TaskCacheMissReason::ReadDisabled.to_string(),
            "cache reads are disabled"
        );
    }

    #[test]
    fn safe_relative_paths_reject_escapes() {
        assert!(ensure_safe_relative(Path::new("dist/app")).is_ok());
        assert!(ensure_safe_relative(Path::new("../dist")).is_err());
        assert!(ensure_safe_relative(Path::new("/tmp/dist")).is_err());
        assert!(ensure_safe_relative(Path::new("")).is_err());
        assert!(ensure_safe_relative(Path::new(".")).is_err());
    }

    #[test]
    fn nested_output_roots_are_collapsed() {
        assert_eq!(
            remove_nested_roots(vec![
                PathBuf::from("dist/a.js"),
                PathBuf::from("dist"),
                PathBuf::from("coverage"),
            ]),
            vec![PathBuf::from("coverage"), PathBuf::from("dist")]
        );
    }

    #[test]
    fn output_roots_allow_glob_matches_that_are_all_excluded() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("dist")).unwrap();
        fs::write(root.path().join("dist/vendor.js"), "vendor").unwrap();
        let task = Task {
            outputs: crate::task::task_sources::TaskOutputs::Files(vec![
                "dist/*.js".to_string(),
                "!dist/vendor.js".to_string(),
            ]),
            ..Default::default()
        };

        assert_eq!(
            resolve_output_roots(&task, root.path(), true).unwrap(),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn output_roots_support_brace_globs() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("dist/client")).unwrap();
        fs::create_dir_all(root.path().join("dist/server")).unwrap();
        fs::write(root.path().join("dist/client/app.js"), "client").unwrap();
        fs::write(root.path().join("dist/server/app.js"), "server").unwrap();
        let task = Task {
            outputs: crate::task::task_sources::TaskOutputs::Files(vec![
                "dist/{client,server}/**/*.js".to_string(),
            ]),
            ..Default::default()
        };

        assert_eq!(
            resolve_output_roots(&task, root.path(), true).unwrap(),
            [
                PathBuf::from("dist/client/app.js"),
                PathBuf::from("dist/server/app.js"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn output_roots_include_dangling_symlinks() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("links")).unwrap();
        symlink("missing", root.path().join("links/broken")).unwrap();
        let task = Task {
            outputs: crate::task::task_sources::TaskOutputs::Files(vec!["links/**/*".to_string()]),
            ..Default::default()
        };

        assert_eq!(
            resolve_output_roots(&task, root.path(), true).unwrap(),
            [PathBuf::from("links/broken")]
        );
    }

    #[test]
    fn output_roots_reject_unsafe_brace_expansions() {
        let root = tempfile::tempdir().unwrap();
        let task = Task {
            outputs: crate::task::task_sources::TaskOutputs::Files(vec![
                "{..,ok}/secret.txt".to_string(),
            ]),
            ..Default::default()
        };

        assert!(resolve_output_roots(&task, root.path(), false).is_err());
    }

    #[test]
    fn failed_install_restores_previous_outputs() {
        let root = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir_in(root.path()).unwrap();
        fs::create_dir(root.path().join("dist")).unwrap();
        fs::write(root.path().join("dist/result.txt"), "old").unwrap();
        fs::create_dir(staging.path().join("dist")).unwrap();
        fs::write(staging.path().join("dist/result.txt"), "new").unwrap();

        assert!(
            install_transactionally(
                root.path(),
                staging.path(),
                &[PathBuf::from("dist"), PathBuf::from("missing")],
                &[PathBuf::from("dist")],
                None,
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(root.path().join("dist/result.txt")).unwrap(),
            "old"
        );
    }

    #[test]
    fn install_preserves_outputs_excluded_from_cache() {
        let root = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir_in(root.path()).unwrap();
        fs::create_dir_all(root.path().join("dist/private")).unwrap();
        fs::write(root.path().join("dist/result.txt"), "old").unwrap();
        fs::write(root.path().join("dist/result.map"), "local map").unwrap();
        fs::write(root.path().join("dist/private/token"), "local token").unwrap();
        fs::create_dir(staging.path().join("dist")).unwrap();
        fs::write(staging.path().join("dist/result.txt"), "cached").unwrap();
        let matcher = build_output_matcher(
            root.path(),
            &[
                "dist".to_string(),
                "!dist/**/*.map".to_string(),
                "!dist/private/**".to_string(),
            ],
        )
        .unwrap();

        install_transactionally(
            root.path(),
            staging.path(),
            &[PathBuf::from("dist")],
            &[PathBuf::from("dist")],
            Some(&matcher),
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(root.path().join("dist/result.txt")).unwrap(),
            "cached"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("dist/result.map")).unwrap(),
            "local map"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("dist/private/token")).unwrap(),
            "local token"
        );
    }

    #[test]
    fn staged_artifacts_are_limited_to_declared_outputs() {
        let root = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir_in(root.path()).unwrap();
        fs::create_dir_all(staging.path().join("dist/private")).unwrap();
        fs::create_dir(staging.path().join("nested")).unwrap();
        fs::write(staging.path().join("dist/result.txt"), "cached").unwrap();
        fs::write(staging.path().join("dist/private/keep"), "cached").unwrap();
        fs::write(staging.path().join("mise.local.toml"), "planted").unwrap();
        fs::write(staging.path().join("nested/dist"), "planted").unwrap();
        let check = |outputs: &[&str], roots: &[&str]| {
            let outputs = outputs.iter().map(|o| o.to_string()).collect::<Vec<_>>();
            let matcher = build_output_matcher(root.path(), &outputs).unwrap();
            let task = Task {
                outputs: crate::task::task_sources::TaskOutputs::Files(outputs),
                ..Default::default()
            };
            let roots = roots.iter().map(PathBuf::from).collect::<Vec<_>>();
            ensure_declared_outputs(&task, staging.path(), &roots, &matcher)
        };

        assert!(check(&["dist"], &["dist"]).is_ok());
        assert!(check(&["dist/**/*.txt"], &["dist/result.txt"]).is_ok());
        assert!(check(&["dist", "!dist/private", "dist/private/keep"], &["dist"]).is_ok());
        assert!(check(&["dist"], &["dist", "mise.local.toml"]).is_err());
        assert!(check(&["dist"], &["nested/dist"]).is_err());
        assert!(check(&[], &["mise.local.toml"]).is_err());
        assert!(check(&["dist", "!dist/private/**"], &["dist"]).is_err());

        // An excluded directory may only be the parent of selected entries.
        fs::remove_file(staging.path().join("dist/private/keep")).unwrap();
        assert!(check(&["dist"], &["dist"]).is_ok());
        assert!(check(&["dist", "!dist/private"], &["dist"]).is_err());
        fs::create_dir(staging.path().join("dist/private/nested")).unwrap();
        assert!(check(&["dist", "!dist/private"], &["dist"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn install_does_not_write_excluded_outputs_through_staged_symlinks() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir_in(root.path()).unwrap();
        fs::create_dir(root.path().join("dist")).unwrap();
        fs::write(root.path().join("dist/local.cfg"), "local").unwrap();
        fs::create_dir(staging.path().join("dist")).unwrap();
        symlink(
            outside.path().join("target"),
            staging.path().join("dist/local.cfg"),
        )
        .unwrap();
        let matcher = build_output_matcher(
            root.path(),
            &["dist".to_string(), "!dist/local.cfg".to_string()],
        )
        .unwrap();

        install_transactionally(
            root.path(),
            staging.path(),
            &[PathBuf::from("dist")],
            &[PathBuf::from("dist")],
            Some(&matcher),
        )
        .unwrap();

        assert!(!outside.path().join("target").exists());
        let restored = root.path().join("dist/local.cfg");
        assert!(fs::symlink_metadata(&restored).unwrap().is_file());
        assert_eq!(fs::read_to_string(restored).unwrap(), "local");
    }

    #[test]
    fn incomplete_rollback_preserves_backup_directory() {
        let root = tempfile::tempdir().unwrap();
        let backup = tempfile::tempdir_in(root.path()).unwrap();
        let backup_path = backup.path().to_path_buf();
        fs::create_dir(backup.path().join("blocked")).unwrap();
        fs::write(backup.path().join("blocked/output"), "old").unwrap();
        fs::write(root.path().join("blocked"), "not a directory").unwrap();

        let err = rollback_after_error(
            backup,
            root.path(),
            &[],
            &[PathBuf::from("blocked/output")],
            eyre!("install failed"),
        )
        .unwrap_err();

        assert!(err.to_string().contains("original outputs were preserved"));
        assert_eq!(
            fs::read_to_string(backup_path.join("blocked/output")).unwrap(),
            "old"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_ancestors_are_rejected() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), root.path().join("build")).unwrap();

        assert!(ensure_no_symlink_ancestors(root.path(), Path::new("build/dist")).is_err());
        assert!(ensure_no_symlink_ancestors(root.path(), Path::new("build")).is_ok());
    }
}
