use crate::args::BackendArg;
use crate::backend::backend_type::BackendType;
use crate::backend::options::VersionOrder;
use crate::config::{Settings, SettingsExt};
use crate::http::HTTP;
use crate::toolset::{RawBackendOptions, ToolVersion, ToolVersionOptions};
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::{dirs, file};
use heck::ToShoutySnakeCase;
use indexmap::IndexMap;
use jdx_err::{Context, Result, bail, ensure};
use serde::Serialize as _;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::env::consts::OS;
use std::fmt::Display;
use std::fs::File;
use std::io::Read;
use std::iter::Iterator;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock as Lazy, Mutex};
use std::time::Duration;
use strum::IntoEnumIterator;
use url::Url;

// the registry is generated from registry/ in the project root
static BAKED_REGISTRY: Registry = include!(concat!(env!("OUT_DIR"), "/registry.rs"));

#[cfg(any(test, debug_assertions))]
pub fn baked_registry() -> &'static Registry {
    &BAKED_REGISTRY
}

pub static REGISTRY: Lazy<&'static Registry> = Lazy::new(|| {
    if !Settings::get().registry_floating {
        return &BAKED_REGISTRY;
    }

    if !registry_cache_path().exists() {
        return &BAKED_REGISTRY;
    }

    match load_cached_floating_registry() {
        Ok(registry) if !registry.missing_version_order => Box::leak(Box::new(registry)),
        Ok(_) => {
            warn!(
                "cached floating mise registry predates version-order metadata, using baked-in registry"
            );
            &BAKED_REGISTRY
        }
        Err(err) => {
            warn!("failed to load floating mise registry, using baked-in registry: {err:#}");
            &BAKED_REGISTRY
        }
    }
});

const MISE_REGISTRY_ARCHIVE_URL: &str = "https://mise.jdx.dev/registry/latest.tar.zst";
const MAX_REGISTRY_ARCHIVE_ENTRIES: usize = 4096;
const MAX_REGISTRY_ARCHIVE_ENTRY_SIZE: u64 = 1024 * 1024;
const MAX_REGISTRY_ARCHIVE_SIZE: u64 = 16 * 1024 * 1024;

pub struct Registry {
    entries: &'static [(&'static str, RegistryTool)],
    lookup: RegistryLookup,
    missing_version_order: bool,
}

enum RegistryLookup {
    Static(phf::Map<&'static str, usize>),
    Dynamic(HashMap<&'static str, usize>),
}

impl Registry {
    pub fn get(&self, name: &str) -> Option<&'static RegistryTool> {
        self.lookup.get(name).map(|index| &self.entries[*index].1)
    }

    pub(crate) fn contains_key(&self, name: &str) -> bool {
        self.lookup.get(name).is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &'static RegistryTool)> {
        self.entries.iter().map(|(name, tool)| (*name, tool))
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &'static str> {
        self.entries.iter().map(|(name, _)| *name)
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &'static RegistryTool> {
        self.entries.iter().map(|(_, tool)| tool)
    }

    fn dynamic(entries: BTreeMap<String, RegistryTool>, missing_version_order: bool) -> Self {
        let entries = entries
            .into_iter()
            .map(|(name, tool)| (leak_string(name), tool))
            .collect::<Vec<_>>();
        let entries = leak_vec(entries);
        let lookup = entries
            .iter()
            .enumerate()
            .map(|(index, (name, _))| (*name, index))
            .collect();
        Self {
            entries,
            lookup: RegistryLookup::Dynamic(lookup),
            missing_version_order,
        }
    }
}

impl RegistryLookup {
    fn get(&self, name: &str) -> Option<&usize> {
        match self {
            Self::Static(lookup) => lookup.get(name),
            Self::Dynamic(lookup) => lookup.get(name),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RegistryTool {
    pub short: &'static str,
    pub description: Option<&'static str>,
    /// Project homepage or repository, when the one inferred from the backends is wrong
    pub url: Option<&'static str>,
    /// Set when the tool is no longer recommended. The value is the reason and the
    /// suggested replacement, shown as a warning when the tool is installed.
    pub deprecated: Option<&'static str>,
    pub(crate) version_order: VersionOrder,
    /// Names a version can be requested by, mapped to the version they stand
    /// for, such as `stable = "latest"`
    pub version_aliases: &'static [(&'static str, &'static str)],
    pub backends: &'static [RegistryBackend],
    pub bins: &'static [&'static str],
    /// How the tool's commands print their completion scripts: what `[completions]` would
    /// declare for them, used where no config and no packslip release says otherwise.
    pub completions: &'static [RegistryCompletion],
    #[allow(unused)]
    pub aliases: &'static [&'static str],
    pub overrides: &'static [&'static str],
    pub test: &'static Option<RegistryToolTest>,
    pub os: &'static [&'static str],
    pub idiomatic_files: &'static [RegistryIdiomaticFile],
    pub detect: &'static [&'static str],
}

#[derive(Debug, Clone)]
pub struct RegistryIdiomaticFile {
    pub path: &'static str,
    pub version_regex: Option<&'static str>,
    pub version_json_path: Option<&'static str>,
    pub version_expr: Option<&'static str>,
}

impl RegistryIdiomaticFile {
    pub(crate) fn has_parser(&self) -> bool {
        self.version_regex.is_some()
            || self.version_json_path.is_some()
            || self.version_expr.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionSource {
    Run(&'static str),
    File(&'static str),
}

/// The completion script for one of a tool's commands.
#[derive(Debug, Clone)]
pub struct RegistryCompletion {
    /// The command that is completed.
    pub command: &'static str,
    pub source: CompletionSource,
    /// The shells it prints a script for; all of them when empty.
    pub shells: &'static [&'static str],
    /// The environment variables set for a [`CompletionSource::Run`] alone, in whose values
    /// `{shell}` stands for the shell.
    pub env: &'static [(&'static str, &'static str)],
}

impl RegistryCompletion {
    /// Whether this prints a script for `shell`, one of
    /// [`mise_config::completions::SHELLS`].
    pub fn covers(&self, shell: &str) -> bool {
        if self.shells.is_empty() {
            mise_config::completions::SHELLS.contains(&shell)
        } else {
            self.shells.contains(&shell)
        }
    }
}

#[derive(Debug, Clone)]
pub struct RegistryToolTest {
    pub cmd: &'static str,
    pub expected: &'static str,
    pub tools: &'static [&'static str],
}

#[derive(Debug, Clone)]
pub struct RegistryBackend {
    pub full: &'static str,
    pub platforms: &'static [&'static str],
    pub min_version: Option<&'static str>,
    /// Exclusive upper bound, for a backend that only serves older releases
    /// (e.g. a frozen 1.x line published separately from later majors).
    pub max_version: Option<&'static str>,
    /// The first version whose release assets carry GitHub attestations. From
    /// it on, a missing attestation is a downgrade, not a tool that doesn't
    /// publish them. `github:` and `aqua:` backends only; for `aqua:` the
    /// recipe must also declare the attestations. Only the one version being installed is compared, never
    /// a version list, so unlike `min_version` any `version_order` works: a
    /// version that is neither semver nor a list of numbers is not required.
    pub attestations_since: Option<&'static str>,
    /// The deployment environment the project signs its releases in.
    /// `packslip:` backends only. Not one of `options`, which older mise
    /// releases reading the floating registry refuse when they don't know one.
    pub signing_environment: Option<SigningEnvironment>,
    pub options: &'static [(&'static str, &'static str)],
}

/// A backend's `signing_environment`: what the signing certificate of a
/// release must name, from the version the project started signing that way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigningEnvironment {
    pub name: &'static str,
    /// The first version held to it, compared as `attestations_since` is;
    /// every version when missing.
    pub since: Option<&'static str>,
}

/// `parts`, each a string of ASCII digits, padded with `0` to `len` and keyed
/// so that comparing keys compares the numbers, however many digits they have.
fn padded_numbers<'a>(parts: &[&'a str], len: usize) -> Vec<(usize, &'a str)> {
    (0..len)
        .map(|i| {
            let digits = parts.get(i).copied().unwrap_or("0").trim_start_matches('0');
            (digits.len(), digits)
        })
        .collect()
}

/// Whether `version` is at or after the boundary of an `attestations_since` or
/// a `signing_environment`. A
/// semantic version is compared with it, and so is a version made only of
/// dot-separated numbers (`0.72`, `2.50.0.1`), a missing number counting as 0.
/// Anything else (a ref, a channel, a pre-release the boundary can't place) is
/// not: the boundary never orders opaque versions.
pub(crate) fn version_is_at_or_after(since: &semver::Version, version: &str) -> bool {
    let version = version.trim_start_matches(['v', 'V']);
    if let Ok(version) = semver::Version::parse(version) {
        return !version.cmp_precedence(since).is_lt();
    }
    let parts: Vec<&str> = version.split('.').collect();
    if !parts
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    // A pre-release boundary sorts before its release, and a list of numbers
    // equal to that release is required either way, so only the three numbers
    // of the boundary matter.
    let since = [since.major, since.minor, since.patch].map(|n| n.to_string());
    let since: Vec<&str> = since.iter().map(String::as_str).collect();
    let len = parts.len().max(since.len());
    padded_numbers(&parts, len) >= padded_numbers(&since, len)
}

impl RegistryBackend {
    /// Whether the concrete, installed `version` must carry GitHub artifact
    /// attestations (see [`version_is_at_or_after`]).
    fn requires_github_attestations(&self, version: &str) -> bool {
        let Some(since) = self.attestations_since else {
            return false;
        };
        let since = semver::Version::parse(since).expect("validated registry attestations_since");
        version_is_at_or_after(&since, version)
    }

    /// The deployment environment the concrete `version` must have been signed in.
    fn required_signing_environment(&self, version: &str) -> Option<&'static str> {
        let environment = self.signing_environment?;
        let required = self.supports_version(version)
            && environment.since.is_none_or(|since| {
                let since =
                    semver::Version::parse(since).expect("validated registry signing_environment");
                version_is_at_or_after(&since, version)
            });
        required.then_some(environment.name)
    }

    /// Whether this entry's version range shares any version with `other`'s.
    /// Ranges are `[min_version, max_version)`, open where a bound is missing.
    fn overlaps(&self, other: &Self) -> bool {
        let parse = |v: Option<&str>| {
            v.map(|v| semver::Version::parse(v).expect("validated registry version bound"))
        };
        // `lower < upper`, where a missing lower bound is -inf and a missing upper +inf.
        let below = |lower: Option<&str>, upper: Option<&str>| match (parse(lower), parse(upper)) {
            (Some(lower), Some(upper)) => lower.cmp_precedence(&upper).is_lt(),
            _ => true,
        };
        below(self.min_version, other.max_version) && below(other.min_version, self.max_version)
    }

    pub(crate) fn supports_version(&self, request: &str) -> bool {
        if self.min_version.is_none() && self.max_version.is_none() {
            return true;
        }
        // Validated when loading both bundled and floating registries. These
        // boundaries are explicitly restricted to semver tools; they never order
        // backend version lists or interpret opaque lockfile versions.
        let minimum = self
            .min_version
            .map(|v| semver::Version::parse(v).expect("validated registry min_version"));
        let maximum = self
            .max_version
            .map(|v| semver::Version::parse(v).expect("validated registry max_version"));
        let request = request.strip_prefix("prefix:").unwrap_or(request);
        let request = request.trim_start_matches(['v', 'V']);
        if let Ok(version) = semver::Version::parse(request) {
            return minimum
                .as_ref()
                .is_none_or(|minimum| !version.cmp_precedence(minimum).is_lt())
                && maximum
                    .as_ref()
                    .is_none_or(|maximum| version.cmp_precedence(maximum).is_lt());
        }
        // A numeric prefix is excluded only when the entire prefix is outside
        // the bounds. Let the backend resolve prefixes that overlap a boundary.
        let parts = request.split('.').collect::<Vec<_>>();
        if !(1..=2).contains(&parts.len()) {
            return true;
        }
        let Some(parts) = parts
            .into_iter()
            .map(|part| {
                if part.is_empty()
                    || !part.bytes().all(|c| c.is_ascii_digit())
                    || (part.len() > 1 && part.starts_with('0'))
                {
                    return None;
                }
                part.parse::<u64>().ok()
            })
            .collect::<Option<Vec<_>>>()
        else {
            return true;
        };
        let below_minimum = minimum.is_some_and(|minimum| {
            let minimum_parts = [minimum.major, minimum.minor];
            for (part, minimum) in parts.iter().zip(minimum_parts) {
                match part.cmp(&minimum) {
                    std::cmp::Ordering::Less => return true,
                    std::cmp::Ordering::Greater => return false,
                    std::cmp::Ordering::Equal => {}
                }
            }
            false
        });
        // The prefix's lowest release (`1.58` -> 1.58.0) at or above the
        // maximum puts it out of range. Pre-releases of the boundary version
        // (`2.0.0-rc.1` under `2`) are deliberately not counted: routing `2`
        // to a backend capped at 2.0.0 would keep a lock on that backend when
        // a config moves from `1` to `2`, asking it for releases it never
        // publishes. An exact pre-release is still routed by its own version.
        let at_or_above_maximum = maximum.is_some_and(|maximum| {
            let lowest = semver::Version::new(parts[0], parts.get(1).copied().unwrap_or(0), 0);
            !lowest.cmp_precedence(&maximum).is_lt()
        });
        !below_minimum && !at_or_above_maximum
    }
}

fn registry_cache_path() -> PathBuf {
    dirs::CACHE.join("mise-registry").join("registry.tar.zst")
}

fn load_cached_floating_registry() -> Result<Registry> {
    parse_registry_archive(&registry_cache_path())
        .wrap_err("failed to load cached floating mise registry")
}

fn cache_is_fresh(path: &Path, ttl: Duration) -> bool {
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .and_then(|modified| modified.elapsed().map_err(std::io::Error::other))
        .is_ok_and(|age| age < ttl)
}

/// Refresh the floating mise registry before anything initializes [`REGISTRY`].
/// Fast and offline commands use the cached archive (or the baked registry) without networking.
pub async fn refresh() {
    let settings = Settings::get();
    if !settings.registry_floating || settings.prefer_offline() {
        return;
    }

    let cache_path = registry_cache_path();
    if cache_is_fresh(&cache_path, settings.registry_cache_ttl()) {
        match parse_registry_archive(&cache_path) {
            Ok(registry) if !registry.missing_version_order => return,
            Ok(_) => warn!(
                "cached floating mise registry predates version-order metadata; refreshing it"
            ),
            Err(_) => warn!("cached floating mise registry is invalid; refreshing it"),
        }
    }

    if let Err(err) = download_registry_archive(&cache_path).await {
        warn!("failed to refresh floating mise registry: {err:#}");
    }
}

async fn download_registry_archive(cache_path: &Path) -> Result<()> {
    let download_path = cache_path.with_extension(format!("download-{}", std::process::id()));
    let pr = MultiProgressReport::get().add_pre_backend("mise registry");
    if let Err(err) = HTTP
        .download_file(MISE_REGISTRY_ARCHIVE_URL, &download_path, Some(pr.as_ref()))
        .await
    {
        let _ = file::remove_file(&download_path);
        pr.abandon();
        return Err(err);
    }

    let result = (|| {
        parse_registry_archive(&download_path)
            .wrap_err("downloaded mise registry archive is invalid")?;
        replace_registry_cache(&download_path, cache_path)?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            pr.finish();
            Ok(())
        }
        Err(err) => {
            let _ = file::remove_file(&download_path);
            pr.abandon();
            Err(err)
        }
    }
}

#[cfg(not(windows))]
fn replace_registry_cache(download_path: &Path, cache_path: &Path) -> Result<()> {
    file::rename(download_path, cache_path)
}

#[cfg(windows)]
fn replace_registry_cache(download_path: &Path, cache_path: &Path) -> Result<()> {
    let backup_path = cache_path.with_extension(format!("backup-{}", std::process::id()));
    let had_cache = cache_path.exists();
    if backup_path.exists() {
        file::remove_file(&backup_path)?;
    }
    if had_cache {
        file::rename(cache_path, &backup_path)?;
    }
    if let Err(install_err) = file::rename(download_path, cache_path) {
        if had_cache && let Err(restore_err) = file::rename(&backup_path, cache_path) {
            return Err(install_err).wrap_err(format!(
                "failed to install downloaded registry and restore cached registry: {restore_err:#}"
            ));
        }
        return Err(install_err).wrap_err("failed to install downloaded registry");
    }
    if had_cache {
        file::remove_file(&backup_path)?;
    }
    Ok(())
}

fn parse_registry_archive(path: &Path) -> Result<Registry> {
    let file = File::open(path)?;
    let decoder = zstd::Decoder::new(file)?;
    let mut archive = jdx_tar::Archive::new(decoder);
    let mut sources = BTreeMap::new();
    let mut archive_size = 0_u64;

    for (index, entry) in archive.entries()?.enumerate() {
        let mut entry = entry?;
        track_registry_archive_entry(index, entry.size(), &mut archive_size)?;
        if entry.entry_type() != jdx_tar::EntryType::File {
            continue;
        }
        let path = entry.path()?;
        let components = path
            .components()
            .map(|component| component.as_os_str())
            .collect::<Vec<_>>();
        if components.len() != 2 || components[0] != "registry" {
            continue;
        }
        let file_path = PathBuf::from(components[1]);
        if file_path
            .extension()
            .is_none_or(|extension| extension != "toml")
        {
            continue;
        }
        let short = file_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| jdx_err::err!("invalid registry filename: {}", path.display()))?
            .to_string();
        let mut source = String::new();
        entry.read_to_string(&mut source)?;
        sources.insert(short, source);
    }

    ensure!(
        !sources.is_empty(),
        "archive does not contain registry entries"
    );
    registry_from_sources(sources)
}

fn track_registry_archive_entry(
    index: usize,
    entry_size: u64,
    archive_size: &mut u64,
) -> Result<()> {
    ensure!(
        index < MAX_REGISTRY_ARCHIVE_ENTRIES,
        "registry archive contains too many entries"
    );
    ensure!(
        entry_size <= MAX_REGISTRY_ARCHIVE_ENTRY_SIZE,
        "registry archive entry is too large"
    );
    *archive_size = archive_size
        .checked_add(entry_size)
        .ok_or_else(|| jdx_err::err!("registry archive size overflow"))?;
    ensure!(
        *archive_size <= MAX_REGISTRY_ARCHIVE_SIZE,
        "registry archive is too large"
    );
    Ok(())
}

fn registry_from_sources(sources: BTreeMap<String, String>) -> Result<Registry> {
    let mut entries = BTreeMap::new();
    let mut missing_version_order = false;
    for (short, source) in sources {
        let value: toml::Value = toml::from_str(&source)
            .wrap_err_with(|| format!("failed to parse registry/{short}.toml"))?;
        let (tool, tool_missing_version_order) = parse_registry_tool(&short, &value)
            .wrap_err_with(|| format!("invalid registry/{short}.toml"))?;
        missing_version_order |= tool_missing_version_order;
        entries.insert(short, tool.clone());
        for alias in tool.aliases {
            entries.insert((*alias).to_string(), tool.clone());
        }
    }
    Ok(Registry::dynamic(entries, missing_version_order))
}

fn parse_registry_tool(short: &str, value: &toml::Value) -> Result<(RegistryTool, bool)> {
    let table = value
        .as_table()
        .ok_or_else(|| jdx_err::err!("registry tool must be a TOML table"))?;
    let backends = table
        .get("backends")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| jdx_err::err!("backends must be an array"))?
        .iter()
        .map(parse_registry_backend)
        .collect::<Result<Vec<_>>>()?;
    ensure!(!backends.is_empty(), "backends must not be empty");

    let missing_version_order = !table.contains_key("version_order");
    let version_order = match table.get("version_order").and_then(toml::Value::as_str) {
        Some("source") => VersionOrder::Source,
        Some("semver") => VersionOrder::Semver,
        Some(_) => bail!("version_order must be \"source\" or \"semver\""),
        None => VersionOrder::Source,
    };

    ensure!(
        version_order == VersionOrder::Semver
            || backends
                .iter()
                .all(|b| b.min_version.is_none() && b.max_version.is_none()),
        "backend min_version and max_version require version_order = \"semver\""
    );

    for (i, a) in backends.iter().enumerate() {
        for b in backends[i + 1..].iter().filter(|b| b.full == a.full) {
            ensure!(
                a.options == b.options
                    || !a.overlaps(b)
                    || platforms_disjoint(a.platforms, b.platforms),
                "backend {} is listed more than once with different options for overlapping min_version/max_version ranges",
                a.full
            );
        }
    }

    let version_aliases = table
        .get("version_aliases")
        .map(|value| {
            value
                .as_table()
                .ok_or_else(|| jdx_err::err!("version_aliases must be a table"))?
                .iter()
                .map(|(from, to)| {
                    let to = to.as_str().ok_or_else(|| {
                        jdx_err::err!("version_aliases must contain only strings")
                    })?;
                    Ok((leak_string(from.to_string()), leak_string(to.to_string())))
                })
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?
        .unwrap_or_default();
    let aliases = string_array(table.get("aliases"), "aliases")?;
    let bins = if table.contains_key("bins") {
        string_array(table.get("bins"), "bins")?
    } else {
        BAKED_REGISTRY
            .get(short)
            .map(|tool| tool.bins.to_vec())
            .unwrap_or_default()
    };
    let overrides = string_array(table.get("overrides"), "overrides")?;
    let os = string_array(table.get("os"), "os")?;
    let mut idiomatic_files = parse_registry_idiomatic_files(table.get("idiomatic_files"))?;
    // Archives published before the floor was deprecated list it with no marker.
    if short == "cmake" {
        idiomatic_files.retain(|file| file.path != "CMakeLists.txt");
    }
    let detect = string_array(table.get("detect"), "detect")?;
    let description = table
        .get("description")
        .map(|value| {
            value
                .as_str()
                .map(|value| leak_string(value.to_string()))
                .ok_or_else(|| jdx_err::err!("description must be a string"))
        })
        .transpose()?;
    let url = table
        .get("url")
        .map(|value| {
            value
                .as_str()
                .filter(|value| crate::registry_url::is_project_url(value))
                .map(|value| leak_string(value.to_string()))
                .ok_or_else(|| {
                    jdx_err::err!("url must be a project homepage or repository URL, not {value}")
                })
        })
        .transpose()?;
    let deprecated = table
        .get("deprecated")
        .map(|value| {
            value
                .as_str()
                .map(|value| leak_string(value.to_string()))
                .ok_or_else(|| jdx_err::err!("deprecated must be a string"))
        })
        .transpose()?;
    let test = table.get("test").map(parse_registry_test).transpose()?;
    // The published archive hides options from the clients that reject them: files are
    // under the second key, and `env` under the third (scripts/registry-completions.py).
    let completions = parse_registry_completions(
        table
            .get("completions_v3")
            .or_else(|| table.get("completions_v2"))
            .or_else(|| table.get("completions")),
    )?;

    let tool = RegistryTool {
        short: leak_string(short.to_string()),
        description,
        url,
        deprecated,
        version_order,
        version_aliases: leak_vec(version_aliases),
        backends: leak_vec(backends),
        bins: leak_vec(bins),
        completions: leak_vec(completions),
        aliases: leak_vec(aliases),
        overrides: leak_vec(overrides),
        test: Box::leak(Box::new(test)),
        os: leak_vec(os),
        idiomatic_files: leak_vec(idiomatic_files),
        detect: leak_vec(detect),
    };
    Ok((tool, missing_version_order))
}

fn parse_registry_idiomatic_files(
    value: Option<&toml::Value>,
) -> Result<Vec<RegistryIdiomaticFile>> {
    value
        .map(|value| {
            value
                .as_array()
                .ok_or_else(|| jdx_err::err!("idiomatic_files must be an array"))?
                .iter()
                // A file an older registry marked `deprecated` is no longer read.
                .filter(|file| file.get("deprecated").is_none())
                .map(parse_registry_idiomatic_file)
                .collect()
        })
        .transpose()
        .map(Option::unwrap_or_default)
}

crate::remove_by!("2027.10.0", "registry-idiomatic-file-deprecated");

fn parse_registry_idiomatic_file(value: &toml::Value) -> Result<RegistryIdiomaticFile> {
    match value {
        toml::Value::String(path) => Ok(RegistryIdiomaticFile {
            path: leak_string(path.clone()),
            version_regex: None,
            version_json_path: None,
            version_expr: None,
        }),
        toml::Value::Table(table) => {
            for key in table.keys() {
                ensure!(
                    matches!(
                        key.as_str(),
                        "path" | "version_regex" | "version_json_path" | "version_expr"
                    ),
                    "unknown idiomatic file field: {key}"
                );
            }
            let string = |key: &str| -> Result<Option<&'static str>> {
                table
                    .get(key)
                    .map(|value| {
                        value
                            .as_str()
                            .map(|value| leak_string(value.to_string()))
                            .ok_or_else(|| jdx_err::err!("idiomatic_files.{key} must be a string"))
                    })
                    .transpose()
            };
            let path = string("path")?
                .ok_or_else(|| jdx_err::err!("idiomatic_files.path must be a string"))?;
            Ok(RegistryIdiomaticFile {
                path,
                version_regex: string("version_regex")?,
                version_json_path: string("version_json_path")?,
                version_expr: string("version_expr")?,
            })
        }
        _ => Err(jdx_err::err!(
            "idiomatic_files entries must be strings or tables"
        )),
    }
}

/// A backend as the baked registry stores it: build.rs writes `pipx:` as
/// `pypi:`, the name registry filtering looks for.
fn registry_backend_full(full: &str) -> &'static str {
    leak_string(crate::backend::canonical_backend_full(full).into_owned())
}

fn parse_registry_backend(value: &toml::Value) -> Result<RegistryBackend> {
    match value {
        toml::Value::String(full) => Ok(RegistryBackend {
            full: registry_backend_full(full),
            platforms: &[],
            min_version: None,
            max_version: None,
            attestations_since: None,
            signing_environment: None,
            options: &[],
        }),
        toml::Value::Table(table) => {
            let full = table
                .get("full")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| jdx_err::err!("backend full must be a string"))?;
            let platforms = string_array(table.get("platforms"), "backend platforms")?;
            let version_bound = |key: &str| {
                table
                    .get(key)
                    .map(|value| {
                        let value = value
                            .as_str()
                            .ok_or_else(|| jdx_err::err!("backend {key} must be a string"))?;
                        let version = semver::Version::parse(value).wrap_err_with(|| {
                            format!("backend {key} must be a semantic version")
                        })?;
                        Ok::<_, jdx_err::Report>((leak_string(value.to_string()), version))
                    })
                    .transpose()
            };
            let min_version = version_bound("min_version")?;
            let max_version = version_bound("max_version")?;
            if let (Some((_, minimum)), Some((_, maximum))) = (&min_version, &max_version) {
                ensure!(
                    minimum.cmp_precedence(maximum).is_lt(),
                    "backend min_version must be lower than max_version"
                );
            }
            let min_version = min_version.map(|(value, _)| value);
            let max_version = max_version.map(|(value, _)| value);
            let attestations_since = table
                .get("attestations_since")
                .map(|value| {
                    let value = value.as_str().ok_or_else(|| {
                        jdx_err::err!("backend attestations_since must be a string")
                    })?;
                    ensure!(
                        full.starts_with("github:") || full.starts_with("aqua:"),
                        "backend attestations_since is only supported for github: and aqua: backends"
                    );
                    semver::Version::parse(value)
                        .wrap_err("backend attestations_since must be a semantic version")?;
                    Ok::<_, jdx_err::Report>(leak_string(value.to_string()))
                })
                .transpose()?;
            let signing_environment = table
                .get("signing_environment")
                .map(|value| {
                    ensure!(
                        full.starts_with("packslip:"),
                        "backend signing_environment is only supported for packslip: backends"
                    );
                    let name = value
                        .get("name")
                        .and_then(toml::Value::as_str)
                        .filter(|name| !name.trim().is_empty())
                        .ok_or_else(|| {
                            jdx_err::err!("backend signing_environment must have a name")
                        })?;
                    let since = value
                        .get("since")
                        .map(|since| {
                            let since = since.as_str().ok_or_else(|| {
                                jdx_err::err!("backend signing_environment since must be a string")
                            })?;
                            semver::Version::parse(since).wrap_err(
                                "backend signing_environment since must be a semantic version",
                            )?;
                            Ok::<_, jdx_err::Report>(leak_string(since.to_string()))
                        })
                        .transpose()?;
                    Ok::<_, jdx_err::Report>(SigningEnvironment {
                        name: leak_string(name.to_string()),
                        since,
                    })
                })
                .transpose()?;
            let options = table
                .get("options")
                .and_then(toml::Value::as_table)
                .map(|options| {
                    options
                        .iter()
                        .map(|(key, value)| {
                            let mut serialized = String::new();
                            value.serialize(toml::ser::ValueSerializer::new(&mut serialized))?;
                            Ok((leak_string(key.clone()), leak_string(serialized)))
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?
                .unwrap_or_default();
            Ok(RegistryBackend {
                full: registry_backend_full(full),
                platforms: leak_vec(platforms),
                min_version,
                max_version,
                attestations_since,
                signing_environment,
                options: leak_vec(options),
            })
        }
        _ => bail!("backend must be a string or table"),
    }
}

#[path = "../build/registry_completions.rs"]
mod registry_completions;

fn parse_registry_completions(value: Option<&toml::Value>) -> Result<Vec<RegistryCompletion>> {
    Ok(registry_completions::parse(value)
        .map_err(jdx_err::Report::msg)?
        .into_iter()
        .map(|entry| {
            let value = leak_string(entry.value.to_owned());
            RegistryCompletion {
                command: leak_string(entry.command.to_owned()),
                source: if entry.file {
                    CompletionSource::File(value)
                } else {
                    CompletionSource::Run(value)
                },
                shells: leak_vec(
                    entry
                        .shells
                        .into_iter()
                        .map(|s| leak_string(s.to_owned()))
                        .collect(),
                ),
                env: leak_vec(
                    entry
                        .env
                        .into_iter()
                        .map(|(k, v)| (leak_string(k.to_owned()), leak_string(v.to_owned())))
                        .collect(),
                ),
            }
        })
        .collect())
}

fn parse_registry_test(value: &toml::Value) -> Result<RegistryToolTest> {
    let table = value
        .as_table()
        .ok_or_else(|| jdx_err::err!("test must be a table"))?;
    let cmd = table
        .get("cmd")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| jdx_err::err!("test.cmd must be a string"))?;
    let expected = table
        .get("expected")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| jdx_err::err!("test.expected must be a string"))?;
    let tools = string_array(table.get("tools"), "test.tools")?;
    Ok(RegistryToolTest {
        cmd: leak_string(cmd.to_string()),
        expected: leak_string(expected.to_string()),
        tools: leak_vec(tools),
    })
}

fn string_array(value: Option<&toml::Value>, name: &str) -> Result<Vec<&'static str>> {
    value
        .map(|value| {
            value
                .as_array()
                .ok_or_else(|| jdx_err::err!("{name} must be an array"))?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(|value| leak_string(value.to_string()))
                        .ok_or_else(|| jdx_err::err!("{name} must contain only strings"))
                })
                .collect()
        })
        .transpose()
        .map(Option::unwrap_or_default)
}

fn leak_string(value: String) -> &'static str {
    Box::leak(value.into_boxed_str())
}

fn leak_vec<T>(value: Vec<T>) -> &'static [T] {
    Box::leak(value.into_boxed_slice())
}

// Cache for environment variable overrides
static ENV_BACKENDS: Lazy<Mutex<HashMap<String, &'static str>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Whether any tool's backends may come from a MISE_BACKENDS_* override. When
/// none can, a caller walking the whole registry can skip the per-tool check.
pub(crate) fn has_backend_overrides() -> bool {
    !ENV_BACKENDS.lock().unwrap().is_empty() || crate::env::backend_override_vars_set()
}

impl RegistryTool {
    pub fn provides_bin(&self, bin_name: &str) -> bool {
        let exe_suffix = std::env::consts::EXE_SUFFIX;
        let bin_name = if exe_suffix.is_empty() {
            bin_name
        } else {
            let suffix_start = bin_name.len().saturating_sub(exe_suffix.len());
            match (bin_name.get(..suffix_start), bin_name.get(suffix_start..)) {
                (Some(name), Some(suffix)) if suffix.eq_ignore_ascii_case(exe_suffix) => name,
                _ => bin_name,
            }
        };
        self.bins.iter().any(|bin| {
            if cfg!(windows) {
                bin.eq_ignore_ascii_case(bin_name)
            } else {
                *bin == bin_name
            }
        })
    }

    pub fn backends(&self) -> Vec<&'static str> {
        match self.env_backend_override() {
            Some(backend) => vec![backend],
            None => self.registry_backends_where(|_| true),
        }
    }

    /// The MISE_BACKENDS_<TOOL> override for this tool, if one is set, e.g.
    /// MISE_BACKENDS_GRAPHITE='github:withgraphite/homebrew-tap[exe=gt]'.
    fn env_backend_override(&self) -> Option<&'static str> {
        let env_key = format!("MISE_BACKENDS_{}", self.short.to_shouty_snake_case());

        // Check cache first
        {
            let cache = ENV_BACKENDS.lock().unwrap();
            if let Some(&backend) = cache.get(&env_key) {
                return Some(backend);
            }
        }

        // Check environment variable
        if crate::env::backend_override_vars_set()
            && let Ok(env_value) = env::var(&env_key)
        {
            // Store in cache with 'static lifetime
            let leaked = Box::leak(env_value.into_boxed_str());
            let mut cache = ENV_BACKENDS.lock().unwrap();
            cache.insert(env_key, leaked);
            return Some(leaked);
        }
        None
    }

    /// The registry's backends for this tool that `keep` accepts and that this
    /// platform and configuration allow, ignoring any MISE_BACKENDS_* override.
    /// `keep` runs first, so a caller after a few backends skips the other
    /// checks for the rest.
    pub(crate) fn registry_backends_where(&self, keep: impl Fn(&str) -> bool) -> Vec<&'static str> {
        self.registry_backend_entries_where(|rb| keep(rb.full))
    }

    /// [`Self::registry_backends_where`] over whole entries, so `keep` can
    /// look at an entry's version range. A backend that several entries name
    /// (each for its own range of versions) is listed once, where it first
    /// passes.
    fn registry_backend_entries_where(
        &self,
        keep: impl Fn(&RegistryBackend) -> bool,
    ) -> Vec<&'static str> {
        let mut seen = HashSet::new();
        self.eligible_entries(keep)
            .into_iter()
            .map(|rb| rb.full)
            .filter(|full| seen.insert(*full))
            .collect()
    }

    /// The entries `keep` accepts whose backend this platform and
    /// configuration allow, in preference order.
    fn eligible_entries(
        &self,
        keep: impl Fn(&RegistryBackend) -> bool,
    ) -> Vec<&'static RegistryBackend> {
        // Which of these the settings allow is asked each time: a sync of
        // another project's skills goes by that project's.
        static BACKEND_TYPES: Lazy<HashSet<String>> = Lazy::new(|| {
            let mut backend_types = BackendType::iter()
                .map(|b| b.to_string())
                .collect::<HashSet<_>>();
            if cfg!(windows) {
                backend_types.remove("asdf");
            }
            backend_types
        });
        let settings = Settings::get();
        let experimental = settings.experimental;
        let prefer_nix =
            settings.nix.prefer && settings.experimental_enabled(&mise_config::experimental::NIX);
        let mut entries: Vec<_> = self
            .backends
            .iter()
            .filter(|rb| keep(rb))
            .filter(|rb| prefer_nix || !rb.full.starts_with("nix:"))
            .filter(|rb| backend_matches_platform(rb.platforms, &settings))
            .filter(|rb| {
                rb.full.split(':').next().is_some_and(|b| {
                    BACKEND_TYPES.contains(b) && crate::backend::is_backend_name_allowed(b)
                })
            })
            // Filter out experimental backends if experimental mode is disabled
            .filter(|rb| {
                if experimental {
                    return true;
                }
                let backend_type = BackendType::guess(rb.full);
                !backend_type.is_experimental()
            })
            .collect();
        // Keep the registry order for every other backend. An explicit
        // override or locked choice is resolved before this preference.
        if prefer_nix {
            entries.sort_by_key(|rb| !rb.full.starts_with("nix:"));
        }
        entries
    }

    /// The entries that each serve a range of this tool's versions, when its
    /// backends are split by version: in priority order, until their ranges
    /// together cover every version. `None`
    /// when a single backend serves every version, or a `MISE_BACKENDS_*`
    /// override picks the backend.
    pub(crate) fn version_range_owners(&self) -> Option<Vec<&'static RegistryBackend>> {
        if self.env_backend_override().is_some() {
            return None;
        }
        let parse = |v: &str| semver::Version::parse(v).expect("validated registry version bound");
        let mut owners = vec![];
        for rb in self.eligible_entries(|_| true) {
            // An entry whose whole range earlier entries already serve owns
            // no version.
            let (min, max) = (rb.min_version.map(parse), rb.max_version.map(parse));
            if !owners.is_empty() && covers(&owners, min.as_ref(), max.as_ref()) {
                continue;
            }
            owners.push(rb);
            if covers_every_version(&owners) {
                break;
            }
        }
        (owners.len() > 1).then_some(owners)
    }

    /// The range owners whose versions `request` can match: those whose range
    /// it reaches, until they together cover everything it asks for.
    pub(crate) fn version_range_owners_for(
        &self,
        owners: Vec<&'static RegistryBackend>,
        request: &str,
    ) -> Vec<&'static RegistryBackend> {
        let range = request_range(request);
        let mut kept = vec![];
        for owner in owners.into_iter().filter(|o| o.supports_version(request)) {
            kept.push(owner);
            if range
                .as_ref()
                .is_some_and(|(lo, hi)| covers(&kept, Some(lo), Some(hi)))
            {
                break;
            }
        }
        kept
    }

    /// The entry that serves the concrete `version`: the first eligible one
    /// whose range contains it.
    pub(crate) fn version_owner(&self, version: &str) -> Option<&'static RegistryBackend> {
        self.eligible_entries(|rb| rb.supports_version(version))
            .into_iter()
            .next()
    }

    /// Filter only requests known to be older than a backend's introduction.
    /// Channels and unresolved aliases retain the ordinary backend priority.
    pub fn backends_for_version(&self, version: Option<&str>) -> Vec<&'static str> {
        let Some(version) = version else {
            return self.backends();
        };
        match self.env_backend_override() {
            Some(backend) => vec![backend],
            None => self.registry_backend_entries_where(|rb| rb.supports_version(version)),
        }
    }

    /// Whether any entry bounds the versions its backend serves.
    pub(crate) fn has_version_bounds(&self) -> bool {
        self.backends
            .iter()
            .any(|rb| rb.min_version.is_some() || rb.max_version.is_some())
    }

    /// Whether any entry naming `full` serves `version`. A backend the
    /// registry does not list (an override, say) serves every version.
    pub(crate) fn backend_supports_version(&self, full: &str, version: &str) -> bool {
        let entries = self.entries_for(full);
        entries.is_empty() || entries.iter().any(|rb| rb.supports_version(version))
    }

    /// Whether the entries for `full` give different version ranges
    /// different values for any of `keys`, so its version list can depend on
    /// the range.
    pub(crate) fn options_vary_by_version(&self, full: &str, keys: &[&str]) -> bool {
        let entries = self.entries_for(full);
        let listing = |rb: &RegistryBackend| {
            rb.options
                .iter()
                .filter(|(k, _)| keys.contains(k))
                .collect::<Vec<_>>()
        };
        entries.iter().any(|rb| listing(rb) != listing(entries[0]))
    }

    /// The entries that name `full`: those for this platform, or every one
    /// when none is for this platform.
    fn entries_for(&self, full: &str) -> Vec<&'static RegistryBackend> {
        let settings = Settings::get();
        // the registry stores `pipx:` as `pypi:`, so a `pipx:` request finds its entry too
        let full = crate::backend::canonical_backend_full(full);
        let entries: Vec<_> = self.backends.iter().filter(|rb| rb.full == full).collect();
        let here: Vec<_> = entries
            .iter()
            .copied()
            .filter(|rb| backend_matches_platform(rb.platforms, &settings))
            .collect();
        if here.is_empty() { entries } else { here }
    }

    pub fn is_supported_os(&self) -> bool {
        self.is_supported_os_on(OS)
    }

    /// Whether one of this tool's backends serves the current platform. A
    /// tool whose backends are all limited to other platforms has nothing to
    /// install here, even when `os` lists this OS. A `MISE_BACKENDS_<TOOL>`
    /// override always counts.
    pub fn is_supported_platform(&self) -> bool {
        if self.env_backend_override().is_some() {
            return true;
        }
        let settings = Settings::get();
        self.backends.is_empty()
            || self
                .backends
                .iter()
                .any(|rb| backend_matches_platform(rb.platforms, &settings))
    }

    /// Like [`Self::is_supported_os`], for a platform other than the current
    /// one (such as a `mise lock` target). `os` is the target's normalized name.
    pub fn is_supported_os_on(&self, os: &str) -> bool {
        self.os.is_empty() || self.os.contains(&os)
    }

    pub(crate) fn ba(&self) -> Option<BackendArg> {
        self.backends()
            .first()
            .map(|f| BackendArg::new(self.short.to_string(), Some(f.to_string())))
    }

    /// The entry for `full` that serves `version`. Several entries can name
    /// one backend, each with its own range and options; without a version,
    /// or when none of them serves it, the first entry answers.
    pub(crate) fn get_backend(
        &self,
        full: &str,
        version: Option<&str>,
    ) -> Option<&RegistryBackend> {
        let entries = self.entries_for(full);
        version
            .and_then(|version| entries.iter().find(|rb| rb.supports_version(version)))
            .or(entries.first())
            .copied()
    }

    /// The registry options for `full` at `version`.
    pub(crate) fn backend_options(&self, full: &str, version: Option<&str>) -> ToolVersionOptions {
        let mut opts = IndexMap::new();

        if let Some(backend) = self.get_backend(full, version) {
            for (k, v) in backend.options {
                let value = v.parse::<toml::Value>().unwrap_or_else(|e| {
                    panic!("failed to parse registry option {k} as a TOML value: {e}")
                });
                opts.insert(k.to_string(), value);
            }
        }

        ToolVersionOptions {
            opts: RawBackendOptions::from(opts),
            ..Default::default()
        }
    }

    /// The version `version` stands for, when `full` is one of this entry's
    /// backends. A backend the user picked instead may give the name its own
    /// meaning.
    pub(crate) fn version_alias(&self, full: &str, version: &str) -> Option<&'static str> {
        let full = crate::backend::canonical_backend_full(full);
        self.backends.iter().find(|b| b.full == full)?;
        self.version_aliases
            .iter()
            .find(|(from, _)| *from == version)
            .map(|(_, to)| *to)
    }

    pub(crate) fn version_order(&self, full: &str) -> Option<VersionOrder> {
        matches!(
            BackendType::guess(full),
            BackendType::Aqua
                | BackendType::Forgejo
                | BackendType::Github
                | BackendType::Gitlab
                | BackendType::Http
        )
        .then_some(self.version_order)
    }
}

/// Whether the `[min_version, max_version)` ranges of `entries` leave no
/// version out.
fn covers_every_version(entries: &[&RegistryBackend]) -> bool {
    covers(entries, None, None)
}

/// Whether the `[min_version, max_version)` ranges of `entries` together
/// contain every version in `[lo, hi)`, where a missing `lo` is -inf and a
/// missing `hi` is +inf.
fn covers(
    entries: &[&RegistryBackend],
    lo: Option<&semver::Version>,
    hi: Option<&semver::Version>,
) -> bool {
    let parse = |v: &str| semver::Version::parse(v).expect("validated registry version bound");
    let mut ranges = entries
        .iter()
        .map(|rb| (rb.min_version.map(parse), rb.max_version.map(parse)))
        .collect::<Vec<_>>();
    // Missing lower bounds (-inf) first.
    ranges.sort_by(|(a, _), (b, _)| match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (Some(a), Some(b)) => a.cmp_precedence(b),
    });
    /// How far up from `lo` the ranges reach without a gap.
    enum Reach {
        NegInf,
        At(semver::Version),
        PosInf,
    }
    let reached = |reach: &Reach| match (reach, hi) {
        (Reach::PosInf, _) => true,
        (_, None) | (Reach::NegInf, Some(_)) => false,
        (Reach::At(reach), Some(hi)) => !reach.cmp_precedence(hi).is_lt(),
    };
    let mut reach = lo.map_or(Reach::NegInf, |lo| Reach::At(lo.clone()));
    for (min, max) in ranges {
        if reached(&reach) {
            return true;
        }
        let gap = match (&min, &reach) {
            (None, _) | (Some(_), Reach::PosInf) => false,
            (Some(_), Reach::NegInf) => true,
            (Some(min), Reach::At(reach)) => min.cmp_precedence(reach).is_gt(),
        };
        if gap {
            return false;
        }
        reach = match (max, reach) {
            (None, _) => Reach::PosInf,
            (Some(max), Reach::At(reach)) if max.cmp_precedence(&reach).is_le() => Reach::At(reach),
            (Some(_), Reach::PosInf) => Reach::PosInf,
            (Some(max), _) => Reach::At(max),
        };
    }
    reached(&reach)
}

/// The versions a request covers, as `[lo, hi)`: `2` is `[2.0.0, 3.0.0)`,
/// `1.58` is `[1.58.0, 1.59.0)` and `1.58.1` is `[1.58.1, 1.58.2)`. `None`
/// for anything else, such as `latest` or a non-numeric prefix.
fn request_range(request: &str) -> Option<(semver::Version, semver::Version)> {
    let request = request.strip_prefix("prefix:").unwrap_or(request);
    let request = request.trim_start_matches(['v', 'V']);
    if let Ok(version) = semver::Version::parse(request) {
        let next = semver::Version::new(version.major, version.minor, version.patch + 1);
        return Some((version, next));
    }
    let parts = request
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    match parts[..] {
        [major] => Some((
            semver::Version::new(major, 0, 0),
            semver::Version::new(major + 1, 0, 0),
        )),
        [major, minor] => Some((
            semver::Version::new(major, minor, 0),
            semver::Version::new(major, minor + 1, 0),
        )),
        _ => None,
    }
}

#[path = "../build/registry_platform.rs"]
mod registry_platform;
use registry_platform::platforms_disjoint;

fn backend_matches_platform(platforms: &[&str], settings: &Settings) -> bool {
    platforms.is_empty()
        || registry_platform::matches_platform(platforms, settings.os(), settings.arch())
}

/// Whether the mise registry says `full` (a backend, without options) publishes
/// GitHub artifact attestations for `version`. Checked for every registry
/// entry that lists the backend, so it applies to `gh` and `github:cli/cli`
/// alike.
pub(crate) fn requires_github_attestations(full: &str, version: &str) -> bool {
    // Declared backends, not `backends()`: a `MISE_BACKENDS_<TOOL>` override
    // changes which backend is chosen, not what the registry says about one.
    // Both registries count, so a floating registry can add requirements but
    // never drop one baked into this mise release.
    // Keyed case-insensitively: GitHub treats `Aubepkg/aube` and
    // `aubepkg/aube` as the same repository.
    static REQUIREMENTS: Lazy<HashMap<String, Vec<&'static RegistryBackend>>> = Lazy::new(|| {
        let mut map: HashMap<String, Vec<&'static RegistryBackend>> = HashMap::new();
        for (_, tool) in BAKED_REGISTRY.iter().chain(REGISTRY.iter()) {
            for backend in tool.backends {
                if backend.attestations_since.is_some() {
                    map.entry(backend.full.to_ascii_lowercase())
                        .or_default()
                        .push(backend);
                }
            }
        }
        map
    });
    REQUIREMENTS
        .get(&full.to_ascii_lowercase())
        .is_some_and(|backends| {
            backends
                .iter()
                .any(|backend| backend.requires_github_attestations(version))
        })
}

/// The deployment environment the mise registry says `version` of `full` (a
/// backend, without options) was signed in, for a request whose signer options
/// are `signer`. As for attestations, every entry that lists the backend
/// counts, and a floating registry that says nothing does not drop what this
/// mise release ships.
pub(crate) fn required_signing_environment(
    full: &str,
    version: &str,
    signer: &[(&str, &toml::Value)],
) -> Option<&'static str> {
    let entries: Vec<_> = REGISTRY
        .iter()
        .chain(BAKED_REGISTRY.iter())
        .flat_map(|(_, tool)| tool.backends)
        .filter(|backend| backend.full.eq_ignore_ascii_case(full))
        .collect();
    signing_environment_among(&entries, version, signer)
}

/// [`required_signing_environment`] among the `entries` of one backend. An
/// environment is one of the repository whose workflow the registry names, so
/// a signer option no entry has, which is the user's own, retires it. The
/// option is looked for in every entry, not only in the one that names the
/// environment: a request can carry the defaults of another version range,
/// platform or registry copy, and those are no choice of the user's.
fn signing_environment_among(
    entries: &[&RegistryBackend],
    version: &str,
    signer: &[(&str, &toml::Value)],
) -> Option<&'static str> {
    let name = entries
        .iter()
        .find_map(|backend| backend.required_signing_environment(version))?;
    let from_registry = |key: &str, value: &toml::Value| {
        entries
            .iter()
            .flat_map(|backend| backend.options)
            .filter(|(name, _)| *name == key)
            .any(|(_, text)| text.parse::<toml::Value>().is_ok_and(|v| v == *value))
    };
    signer
        .iter()
        .all(|(key, value)| from_registry(key, value))
        .then_some(name)
}

/// Whether installing `tv` from `full` must carry GitHub artifact attestations.
/// The requested version counts as well as the resolved one: the release
/// metadata that resolves a request comes from the forge, or from a mirror
/// `url_replacements` names, and a renamed or unplaceable answer must not drop
/// a requirement the request itself meets.
pub(crate) fn tool_version_requires_github_attestations(full: &str, tv: &ToolVersion) -> bool {
    requires_github_attestations(full, &tv.version)
        || requires_github_attestations(full, &tv.request.version())
}

pub(crate) fn shorts_for_full(full: &str) -> &'static Vec<&'static str> {
    static EMPTY: Vec<&'static str> = vec![];
    static FULL_TO_SHORT: Lazy<HashMap<&'static str, Vec<&'static str>>> = Lazy::new(|| {
        let mut map: HashMap<&'static str, Vec<&'static str>> = HashMap::new();
        for (short, rt) in REGISTRY.iter() {
            for full in rt.backends() {
                map.entry(full).or_default().push(short);
            }
        }
        map
    });
    FULL_TO_SHORT.get(full).unwrap_or(&EMPTY)
}

/// The remote of a registry asdf or vfox plugin that mise trusts. An asdf
/// plugin counts only when jdx or mise-plugins hosts it: the baked registry
/// lists no other, but a floating registry cache written by an older registry
/// still can, and a third-party account can be renamed and its name claimed.
fn trusted_registry_plugin_remote(full: &str) -> Option<String> {
    if !full.starts_with("asdf:") && !full.starts_with("vfox:") {
        return None;
    }
    let remote = normalize_remote(&full_to_url(full)).ok()?;
    (!full.starts_with("asdf:") || is_first_party_remote(&remote)).then_some(remote)
}

fn is_first_party_remote(normalized_remote: &str) -> bool {
    normalized_remote.starts_with("github.com/jdx/")
        || normalized_remote.starts_with("github.com/mise-plugins/")
}

pub(crate) fn is_trusted_plugin(name: &str, remote: &str) -> bool {
    let Ok(normalized_url) = normalize_remote(remote) else {
        return false;
    };
    if normalized_url.starts_with("github.com/mise-plugins/") {
        return true;
    }

    let official_registry_plugin_remotes = || {
        static REMOTES: Lazy<HashSet<String>> = Lazy::new(|| {
            REGISTRY
                .values()
                .flat_map(|tool| tool.backends.iter().map(|backend| backend.full))
                .filter_map(trusted_registry_plugin_remote)
                .collect()
        });
        &*REMOTES
    };

    let name_matches_official_remote = REGISTRY.get(name).is_some_and(|tool| {
        tool.backends
            .iter()
            .map(|backend| backend.full)
            .filter_map(trusted_registry_plugin_remote)
            .any(|official_remote| official_remote == normalized_url)
    });

    name_matches_official_remote || official_registry_plugin_remotes().contains(&normalized_url)
}

pub(crate) fn normalize_remote(remote: &str) -> jdx_err::Result<String> {
    let url = Url::parse(remote)?;
    let host = url
        .host_str()
        .ok_or_else(|| jdx_err::err!("URL has no host: {remote}"))?;
    let path = url.path().trim_end_matches(".git");
    Ok(format!("{host}{path}"))
}

pub fn full_to_url(full: &str) -> String {
    if let Some(source) = full.strip_prefix("vfox:packslip:") {
        return format!("packslip:{source}");
    }
    if full.starts_with("packslip:") {
        return full.to_string();
    }
    if url_like(full) {
        return full.to_string();
    }
    let (_backend, url) = full.split_once(':').unwrap_or(("", full));
    if url_like(url) {
        url.to_string()
    } else {
        format!("https://github.com/{url}.git")
    }
}

pub(crate) fn url_like(s: &str) -> bool {
    s.starts_with("https://")
        || s.starts_with("http://")
        || s.starts_with("git@")
        || s.starts_with("ssh://")
        || s.starts_with("git://")
}

impl Display for RegistryTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.short)
    }
}

/// Returns true when `name` passes the configured tool filter.
///
/// `None` means no allowlist is configured, so `disable_tools` excludes
/// individual tools. `Some(empty)` is an explicit empty allowlist and disables
/// every tool. When an allowlist is configured, it is authoritative and
/// `disable_tools` is not applied.
pub fn tool_enabled<T: Ord>(
    enable_tools: Option<&BTreeSet<T>>,
    disable_tools: &BTreeSet<T>,
    name: &T,
) -> bool {
    match enable_tools {
        Some(enable_tools) => enable_tools.contains(name),
        None => !disable_tools.contains(name),
    }
}

#[cfg(test)]
mod tests {
    use super::{BTreeMap, baked_registry, registry_from_sources};
    use crate::config::Config;
    use crate::env::is_backend_override_key;

    #[test]
    fn test_backend_override_key_prefix() {
        assert!(is_backend_override_key("MISE_BACKENDS_NODE"));
        assert!(!is_backend_override_key("MISE_BACKEND_NODE"));
        assert!(!is_backend_override_key("MISE_BACKENDS"));
        // Windows variable names are case-insensitive; Unix ones are not.
        assert_eq!(is_backend_override_key("mise_backends_node"), cfg!(windows));
    }

    #[test]
    fn registry_min_version_boundaries() {
        let backend = super::RegistryBackend {
            full: "packslip:github.com/example/tool",
            platforms: &[],
            min_version: Some("1.58.1"),
            max_version: None,
            attestations_since: None,
            signing_environment: None,
            options: &[],
        };
        for request in [
            "0",
            "1.5",
            "1.57",
            "prefix:1.57",
            "1.58.0",
            "v1.58.0",
            "V1.58.0",
            "prefix:V1.57",
            "1.58.1-rc.1",
        ] {
            assert!(!backend.supports_version(request), "{request}");
        }
        for request in [
            "1",
            "1.58",
            "prefix:1.58",
            "1.58.1",
            "V1.58.1",
            "1.58.1+build.2",
            "2.0.0",
            "latest",
            "nightly",
            "ref:main",
            "lts/iron",
            "0.nightly",
            "1.58.0.2",
            "01.57",
            "",
        ] {
            assert!(backend.supports_version(request), "{request}");
        }
    }

    #[test]
    fn registry_max_version_boundaries() {
        let backend = super::RegistryBackend {
            full: "aqua:example/tool-legacy",
            platforms: &[],
            min_version: None,
            max_version: Some("2.0.0"),
            attestations_since: None,
            signing_environment: None,
            options: &[],
        };
        for request in [
            "2",
            "2.0",
            "prefix:2",
            "2.0.0",
            "v2.0.0",
            "V2.0.0",
            "2.5.1",
            "2.0.0+build.1",
            "3",
            "10.1",
        ] {
            assert!(!backend.supports_version(request), "{request}");
        }
        for request in [
            "0",
            "1",
            "1.9",
            "prefix:1.22",
            "1.9.9",
            "1.22.22",
            // Precedes 2.0.0 under semver, like `min_version` excludes
            // `1.58.1-rc.1` from a backend starting at 1.58.1.
            "2.0.0-rc.1",
            "latest",
            "nightly",
            "ref:main",
            "lts/iron",
            "2.0.0.1",
            "02",
            "",
        ] {
            assert!(backend.supports_version(request), "{request}");
        }

        // The boundary's pre-releases are routed by exact version only: the
        // prefix `2` goes to the next backend even though `2.0.0-rc.1` sorts
        // below the maximum, so a lock on this backend doesn't follow `2`.
        assert!(backend.supports_version("2.0.0-rc.1"));
        assert!(!backend.supports_version("2"));

        // A prefix overlapping the boundary keeps the backend.
        let backend = super::RegistryBackend {
            max_version: Some("1.58.1"),
            ..backend
        };
        for request in ["1", "1.58", "1.58.0"] {
            assert!(backend.supports_version(request), "{request}");
        }
        for request in ["1.58.1", "1.59", "2"] {
            assert!(!backend.supports_version(request), "{request}");
        }

        let bounded = super::RegistryBackend {
            min_version: Some("1.0.0"),
            max_version: Some("2.0.0"),
            ..backend
        };
        for request in ["1", "1.5", "1.9.9"] {
            assert!(bounded.supports_version(request), "{request}");
        }
        for request in ["0", "0.9.9", "2", "2.0.0"] {
            assert!(!bounded.supports_version(request), "{request}");
        }
    }

    #[test]
    fn registry_max_version_parsing_and_validation() {
        use super::*;
        let parse = |order: &str, legacy: &str| {
            let source = format!(
                r#"
version_order = "{order}"
backends = [
  {{ full = "aqua:example/tool-next", min_version = "2.0.0" }},
  {{ full = "aqua:example/tool-legacy", {legacy} }},
]
"#
            );
            parse_registry_tool("example", &toml::from_str::<toml::Value>(&source).unwrap())
        };
        let (tool, _) = parse("semver", r#"max_version = "2.0.0""#).unwrap();
        assert_eq!(tool.backends[1].max_version, Some("2.0.0"));
        assert_eq!(tool.backends[0].max_version, None);
        assert_eq!(
            tool.backends_for_version(Some("1")),
            ["aqua:example/tool-legacy"]
        );
        assert_eq!(
            tool.backends_for_version(Some("4.1.0")),
            ["aqua:example/tool-next"]
        );
        assert_eq!(
            tool.backends_for_version(Some("latest")),
            ["aqua:example/tool-next", "aqua:example/tool-legacy"]
        );
        // What keeps a lock on the legacy backend from serving a newer request.
        assert!(!tool.backend_supports_version("aqua:example/tool-legacy", "4"));
        assert!(tool.backend_supports_version("aqua:example/tool-legacy", "1.22.22"));

        assert!(parse("semver", r#"min_version = "1.0.0", max_version = "2.0.0""#).is_ok());
        for legacy in [
            r#"min_version = "2.0.0", max_version = "2.0.0""#,
            r#"min_version = "3.0.0", max_version = "2.0.0""#,
            r#"max_version = "latest""#,
            r#"max_version = "2""#,
            r#"max_version = "02.0.0""#,
            "max_version = 2",
        ] {
            assert!(parse("semver", legacy).is_err(), "{legacy}");
        }
        assert!(parse("source", r#"max_version = "2.0.0""#).is_err());
    }

    #[test]
    fn registry_backend_options_by_version_range() {
        use super::*;
        let parse = |second: &str| {
            let source = format!(
                r#"
version_order = "semver"
backends = [
  {{ full = "github:example/tool", min_version = "2.0.0", options = {{ asset_pattern = "tool-v2-*" }} }},
  {{ full = "aqua:example/tool" }},
  {{ full = "github:example/tool"{second} }},
]
"#
            );
            parse_registry_tool("example", &toml::from_str::<toml::Value>(&source).unwrap())
        };
        let (tool, _) =
            parse(r#", max_version = "2.0.0", options = { asset_pattern = "tool-*" }"#).unwrap();
        let pattern = |version: Option<&str>| {
            tool.backend_options("github:example/tool", version)
                .get("asset_pattern")
                .map(str::to_string)
        };
        assert_eq!(pattern(Some("2.1.0")).as_deref(), Some("tool-v2-*"));
        assert_eq!(pattern(Some("1.4.0")).as_deref(), Some("tool-*"));
        assert_eq!(pattern(Some("1")).as_deref(), Some("tool-*"));
        // Unrouted requests use the first entry, as for any other backend.
        assert_eq!(pattern(None).as_deref(), Some("tool-v2-*"));
        assert_eq!(pattern(Some("latest")).as_deref(), Some("tool-v2-*"));

        // Its version list can differ by range, so it is cached per range.
        assert!(tool.options_vary_by_version("github:example/tool", &["asset_pattern"]));
        assert!(!tool.options_vary_by_version("aqua:example/tool", &["asset_pattern"]));
        // Options that do not shape the version list leave it shared.
        assert!(!tool.options_vary_by_version("github:example/tool", &["version_prefix"]));

        // A backend named twice is listed once, at its first eligible entry.
        assert_eq!(
            tool.backends(),
            ["github:example/tool", "aqua:example/tool"]
        );
        assert_eq!(
            tool.backends_for_version(Some("1.4.0")),
            ["aqua:example/tool", "github:example/tool"]
        );
        assert!(tool.backend_supports_version("github:example/tool", "1.4.0"));
        assert!(tool.backend_supports_version("github:example/tool", "2.1.0"));

        // The entries of one backend must not give the same version different
        // options, unless they are for different platforms...
        for (a, b, disjoint) in [
            (&["linux", "macos"][..], &["windows"][..], true),
            (&["linux"], &["x64"], false),
            (&["linux-x64"], &["linux-arm64"], true),
            (&["linux-x64"], &["arm64"], true),
            (&["windows-x64"], &["windows-arm64"], false),
            (&["x64"], &["arm64"], false),
            (&["=windows-x64"], &["windows-arm64"], true),
            (&["windows", "!windows-arm64"], &["arm64"], true),
            (&["!windows"], &["windows-x64"], true),
            (&["!windows"], &["!linux"], false),
            (&["!windows-arm64"], &["x64"], false),
            (&["linux-x64"], &["windows-arm64"], true),
            (&["macos"], &["macos-arm64"], false),
            (&[], &["windows"], false),
        ] {
            assert_eq!(platforms_disjoint(a, b), disjoint, "{a:?} {b:?}");
        }
        // ...and repeating an entry is harmless.
        assert!(
            parse(r#", min_version = "2.0.0", options = { asset_pattern = "tool-v2-*" }"#).is_ok()
        );
        for second in [
            "",
            r#", min_version = "1.0.0""#,
            r#", max_version = "2.0.1""#,
            r#", min_version = "2.5.0", max_version = "3.0.0""#,
        ] {
            assert!(parse(second).is_err(), "{second}");
        }
    }

    #[test]
    fn registry_version_range_owners() {
        use super::*;
        let parse = |backends: &str| {
            let source = format!("version_order = \"semver\"\nbackends = [{backends}]\n");
            parse_registry_tool("example", &toml::from_str::<toml::Value>(&source).unwrap())
                .unwrap()
                .0
        };
        let fulls = |owners: Option<Vec<&RegistryBackend>>| {
            owners.map(|owners| owners.iter().map(|rb| rb.full).collect::<Vec<_>>())
        };

        // A newer backend with a fallback for older releases: the fallback
        // owns what the first does not, and nothing after it is listed.
        let tool = parse(
            r#"{ full = "github:example/new", min_version = "1.58.1" }, "aqua:example/old", "aqua:example/spare""#,
        );
        assert_eq!(
            fulls(tool.version_range_owners()),
            Some(vec!["github:example/new", "aqua:example/old"])
        );
        let owner = |v: &str| tool.version_owner(v).map(|rb| rb.full);
        assert_eq!(owner("1.58.1"), Some("github:example/new"));
        assert_eq!(owner("1.58.0"), Some("aqua:example/old"));
        assert_eq!(owner("2.0.0-rc.1"), Some("github:example/new"));

        // One backend per major; the fallback serves nothing they leave.
        let tool = parse(
            r#"{ full = "go:example.com/tool/v2/cmd/tool", min_version = "2.0.0" }, { full = "go:example.com/tool/cmd/tool", max_version = "2.0.0" }, "asdf:example/tool""#,
        );
        assert_eq!(
            fulls(tool.version_range_owners()),
            Some(vec![
                "go:example.com/tool/v2/cmd/tool",
                "go:example.com/tool/cmd/tool"
            ])
        );
        assert_eq!(
            tool.version_owner("1.19.2").map(|rb| rb.full),
            Some("go:example.com/tool/cmd/tool")
        );

        // A gap between ranges falls to the fallback. (Not an asdf one:
        // Windows drops asdf backends.)
        let tool = parse(
            r#"{ full = "aqua:example/new", min_version = "3.0.0" }, { full = "aqua:example/old", max_version = "2.0.0" }, "github:example/tool""#,
        );
        assert_eq!(
            fulls(tool.version_range_owners()),
            Some(vec![
                "aqua:example/new",
                "aqua:example/old",
                "github:example/tool"
            ])
        );
        assert_eq!(
            tool.version_owner("2.5.0").map(|rb| rb.full),
            Some("github:example/tool")
        );

        // A request inside one range lists only its owner; one that spans a
        // boundary lists both sides.
        let tool =
            parse(r#"{ full = "github:example/new", min_version = "1.58.1" }, "aqua:example/old""#);
        let for_request = |request: &str| {
            fulls(Some(tool.version_range_owners_for(
                tool.version_range_owners().unwrap(),
                request,
            )))
            .unwrap()
        };
        assert_eq!(for_request("2"), ["github:example/new"]);
        assert_eq!(for_request("1.59"), ["github:example/new"]);
        assert_eq!(for_request("1.58.1"), ["github:example/new"]);
        assert_eq!(for_request("1.57"), ["aqua:example/old"]);
        assert_eq!(
            for_request("1.58"),
            ["github:example/new", "aqua:example/old"]
        );
        assert_eq!(for_request("1"), ["github:example/new", "aqua:example/old"]);
        assert_eq!(
            for_request("nightly"),
            ["github:example/new", "aqua:example/old"]
        );

        // An entry inside an earlier entry's range owns nothing.
        let tool = parse(
            r#"{ full = "github:example/new", min_version = "2.0.0" }, { full = "asdf:example/tool", min_version = "3.0.0" }, "aqua:example/old""#,
        );
        assert_eq!(
            fulls(tool.version_range_owners()),
            Some(vec!["github:example/new", "aqua:example/old"])
        );

        // An unbounded first backend serves every version.
        let tool = parse(
            r#""aqua:example/tool", { full = "github:example/tool", max_version = "2.0.0" }"#,
        );
        assert_eq!(fulls(tool.version_range_owners()), None);
    }

    #[test]
    fn registry_backend_ranges_on_another_platform_do_not_count() {
        use super::*;
        let here = Settings::get().os().to_string();
        let elsewhere = if here == "windows" {
            "linux"
        } else {
            "windows"
        };
        let source = format!(
            r#"
version_order = "semver"
backends = [
  {{ full = "github:example/tool", platforms = ["{here}"], min_version = "2.0.0" }},
  {{ full = "github:example/tool", platforms = ["{elsewhere}"], max_version = "2.0.0", options = {{ asset_pattern = "old-*" }} }},
  "aqua:example/tool",
]
"#
        );
        let (tool, _) =
            parse_registry_tool("example", &toml::from_str::<toml::Value>(&source).unwrap())
                .unwrap();
        // Only the other platform's entry serves 1.x, so a lock on the github
        // backend must not hold for it here.
        assert!(!tool.backend_supports_version("github:example/tool", "1.4.0"));
        assert!(tool.backend_supports_version("github:example/tool", "2.1.0"));
        assert_eq!(
            tool.backend_options("github:example/tool", Some("1.4.0"))
                .get("asset_pattern"),
            None
        );
    }

    #[test]
    fn registry_attestations_since_boundaries() {
        let backend = super::RegistryBackend {
            full: "github:example/tool",
            platforms: &[],
            min_version: None,
            max_version: None,
            attestations_since: Some("2.50.0"),
            signing_environment: None,
            options: &[],
        };
        for version in ["2.50.0", "v2.50.0", "V2.51.3", "3.0.0", "2.50.0+build.1"] {
            assert!(backend.requires_github_attestations(version), "{version}");
        }
        // A release tagged with fewer or more numbers than semver is placed
        // by its numbers, a missing one counting as 0.
        for version in [
            "2.50",
            "v2.51",
            "3",
            "2.50.0.1",
            "2.050.00",
            "2024.01.15.1",
            "99999999999999999999.0",
        ] {
            assert!(backend.requires_github_attestations(version), "{version}");
        }
        // Earlier releases, and anything that is not a list of numbers, are
        // not required: channels and refs are never ordered.
        for version in [
            "2.49.9",
            "2.49",
            "2",
            "2.49.9.9",
            "2.50.0-rc.1",
            "2.50.",
            "2..50",
            "2.50-1",
            "nightly",
            "ref:main",
            "",
        ] {
            assert!(!backend.requires_github_attestations(version), "{version}");
        }
        let unset = super::RegistryBackend {
            attestations_since: None,
            signing_environment: None,
            ..backend
        };
        assert!(!unset.requires_github_attestations("9.9.9"));
    }

    #[test]
    fn registry_attestations_since_parsing_and_validation() {
        use super::*;
        let parse = |order: &str, full: &str, since: &str| {
            let source = format!(
                r#"
version_order = "{order}"
backends = [{{ full = "{full}", attestations_since = {since} }}]
"#
            );
            parse_registry_tool("example", &toml::from_str::<toml::Value>(&source).unwrap())
        };
        let (tool, _) = parse("semver", "github:example/tool", r#""2.50.0""#).unwrap();
        assert_eq!(tool.backends[0].attestations_since, Some("2.50.0"));
        for since in [r#""latest""#, r#""2.50""#, "true"] {
            assert!(
                parse("semver", "github:example/tool", since).is_err(),
                "{since}"
            );
        }
        // Any version order: only the installed version is compared.
        assert!(parse("source", "github:example/tool", r#""2.50.0""#).is_ok());
        // aqua recipes that declare GitHub attestations take the same cutoff.
        let (tool, _) = parse("semver", "aqua:example/tool", r#""2.50.0""#).unwrap();
        assert_eq!(tool.backends[0].attestations_since, Some("2.50.0"));
        assert!(parse("semver", "npm:example-tool", r#""2.50.0""#).is_err());
    }

    #[test]
    fn registry_signing_environment_parsing_and_boundaries() {
        use super::*;
        let parse = |full: &str, environment: &str| {
            let source = format!(
                r#"backends = [{{ full = "{full}", signing_environment = {environment} }}]"#
            );
            parse_registry_tool("example", &toml::from_str::<toml::Value>(&source).unwrap())
        };
        let packslip = "packslip:github.com/example/tool";
        let (tool, _) = parse(packslip, r#"{ name = "release", since = "2.20.0" }"#).unwrap();
        let required = |version| tool.backends[0].required_signing_environment(version);
        for version in ["2.20.0", "v2.20.0", "2.20", "3.0.0", "2.21.0-rc.1"] {
            assert_eq!(required(version), Some("release"), "{version}");
        }
        for version in ["2.19.9", "2.20.0-rc.1", "nightly"] {
            assert_eq!(required(version), None, "{version}");
        }
        let (tool, _) = parse(packslip, r#"{ name = "release" }"#).unwrap();
        let required = |version| tool.backends[0].required_signing_environment(version);
        assert_eq!(required("0.1.0"), Some("release"));
        assert_eq!(required("nightly"), Some("release"));

        for environment in [
            r#""release""#,
            r#"{ since = "2.20.0" }"#,
            r#"{ name = "" }"#,
            r#"{ name = "release", since = "2.20" }"#,
            r#"{ name = "release", since = 2 }"#,
        ] {
            assert!(parse(packslip, environment).is_err(), "{environment}");
        }
        assert!(parse("github:example/tool", r#"{ name = "release" }"#).is_err());
    }

    #[test]
    fn only_a_signer_of_the_users_own_retires_the_signing_environment() {
        use super::*;
        let source = r#"
version_order = "semver"
backends = [
  { full = "packslip:github.com/example/tool", min_version = "2.0.0", signing_environment = { name = "release" }, options = { workflow = "new.yml" } },
  { full = "packslip:github.com/example/tool", max_version = "2.0.0", options = { workflow = ["old.yml", "older.yml"] } },
]
"#;
        let (tool, _) =
            parse_registry_tool("example", &toml::from_str::<toml::Value>(source).unwrap())
                .unwrap();
        let entries: Vec<_> = tool.backends.iter().collect();
        let required = |version: &str, signer: &[(&str, &str)]| {
            let signer: Vec<_> = signer
                .iter()
                .map(|(key, value)| (*key, value.parse::<toml::Value>().unwrap()))
                .collect();
            let signer: Vec<_> = signer.iter().map(|(key, value)| (*key, value)).collect();
            signing_environment_among(&entries, version, &signer)
        };
        assert_eq!(required("2.0.0", &[]), Some("release"));
        assert_eq!(
            required("2.0.0", &[("workflow", r#""new.yml""#)]),
            Some("release")
        );
        // The defaults of the other range are the registry's too.
        assert_eq!(
            required("2.0.0", &[("workflow", r#"["old.yml", "older.yml"]"#)]),
            Some("release")
        );
        assert_eq!(required("1.9.0", &[("workflow", r#""new.yml""#)]), None);
        assert_eq!(required("2.0.0", &[("workflow", r#""mine.yml""#)]), None);
        assert_eq!(required("2.0.0", &[("identity", r#""new.yml""#)]), None);
    }

    #[test]
    fn registry_min_version_parsing_and_validation() {
        use super::*;
        let parse = |order: &str, minimum: &str| {
            let source = format!(
                r#"
version_order = "{order}"
backends = [
  {{ full = "packslip:github.com/example/tool", min_version = {minimum} }},
  "aqua:example/tool",
]
"#
            );
            parse_registry_tool("example", &toml::from_str::<toml::Value>(&source).unwrap())
        };
        let (tool, _) = parse("semver", r#""1.58.1""#).unwrap();
        assert_eq!(tool.backends[0].min_version, Some("1.58.1"));
        assert_eq!(tool.backends[1].min_version, None);
        assert_eq!(
            tool.backends_for_version(Some("1.57")),
            ["aqua:example/tool"]
        );
        assert_eq!(
            tool.backends_for_version(Some("latest")),
            ["packslip:github.com/example/tool", "aqua:example/tool"]
        );
        for minimum in [
            r#""latest""#,
            r#""1.58""#,
            r#""01.58.1""#,
            r#""1.0.0-01""#,
            r#""1.0.0-a..b""#,
            r#""1.0.0+a..b""#,
            "true",
            "12",
        ] {
            assert!(parse("semver", minimum).is_err(), "{minimum}");
        }
        assert!(parse("source", r#""1.58.1""#).is_err());
    }

    #[test]
    fn registry_min_version_schema_matches_semver_identifiers() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../schema/mise-registry-tool.json")).unwrap();
        let properties = &schema["properties"]["backends"]["items"]["oneOf"][1]["properties"];
        assert_eq!(
            properties["max_version"]["pattern"],
            properties["min_version"]["pattern"]
        );
        let pattern = properties["min_version"]["pattern"].as_str().unwrap();
        let pattern = regex::Regex::new(pattern).unwrap();
        for (version, valid) in [
            ("1.58.1", true),
            ("0.0.0", true),
            ("1.0.0-0", true),
            ("1.0.0-0alpha.1+build.01", true),
            ("1.0.0+01", true),
            ("1.0.0-a..b", false),
            ("1.0.0-01", false),
            ("1.0.0-alpha.01", false),
            ("1.0.0+a..b", false),
            ("1.0.0+", false),
            ("1.0.0-", false),
            ("01.0.0", false),
        ] {
            assert_eq!(pattern.is_match(version), valid, "{version}");
            assert_eq!(semver::Version::parse(version).is_ok(), valid, "{version}");
        }
    }

    #[test]
    fn baked_registry_infers_bins_from_preferred_aqua_backend() {
        let tool = baked_registry().get("jq").unwrap();
        assert_eq!(tool.bins, &["jq"]);
    }

    #[test]
    fn floating_registry_reuses_baked_inferred_bins() {
        let registry = registry_from_sources(BTreeMap::from([(
            "jq".to_string(),
            r#"
backends = ["aqua:jqlang/jq"]
version_order = "source"
"#
            .to_string(),
        )]))
        .unwrap();

        assert_eq!(registry.get("jq").unwrap().bins, &["jq"]);
    }

    /// The floating registry keeps a pipx-only tool such as copier: it names
    /// the backend `pypi:` as the baked registry does, which is the name the
    /// backend filter knows.
    #[test]
    fn floating_registry_names_pipx_backends_pypi() {
        let registry = registry_from_sources(BTreeMap::from([(
            "copier".to_string(),
            r#"
backends = ["pipx:copier", { full = "pipx:copier-cli", platforms = ["linux"] }]
version_order = "source"
"#
            .to_string(),
        )]))
        .unwrap();

        let tool = registry.get("copier").unwrap();
        let fulls: Vec<_> = tool.backends.iter().map(|b| b.full).collect();
        assert_eq!(fulls, ["pypi:copier", "pypi:copier-cli"]);
        // not `backends()`, which a MISE_BACKENDS_COPIER override would answer
        assert_eq!(
            tool.registry_backends_where(|_| true).first().copied(),
            Some("pypi:copier")
        );
        assert_eq!(tool.entries_for("pipx:copier").len(), 1);
    }

    fn registry_archive(entries: &[(&str, &str)]) -> tempfile::NamedTempFile {
        use std::io::Cursor;

        let file = tempfile::NamedTempFile::new().unwrap();
        let encoder = zstd::Encoder::new(file.reopen().unwrap(), 0).unwrap();
        let mut archive = jdx_tar::Builder::new(encoder);
        for (path, contents) in entries {
            let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::File);
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            archive
                .append_data(&mut header, path, Cursor::new(contents.as_bytes()))
                .unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
        file
    }

    #[test]
    fn test_dynamic_registry_parses_tools_aliases_and_options() {
        use super::*;

        let registry = registry_from_sources(BTreeMap::from([(
            "example".to_string(),
            r#"
aliases = ["example-alias"]
description = "Example tool"
url = "https://example.com/tool"
deprecated = "use example2 instead."
version_order = "semver"
bins = ["example", "example-helper"]
backends = [
  "aqua:example/tool",
  { full = "github:example/tool", platforms = ["linux-x64"], options = { bin = "example" } },
]
idiomatic_files = [
  ".example-version",
  { path = "example.json", version_json_path = ".tool.version" },
  { path = "example.txt", version_regex = 'version=(\S+)', version_expr = "versions[0]" },
  { path = "example.conf", version_regex = 'minimum=(\S+)', deprecated = "written by mise before 2026.11.0." },
]
test = { cmd = "example --version", expected = "{{version}}", tools = ["node"] }
"#
            .to_string(),
        )]))
        .unwrap();

        let tool = registry.get("example-alias").unwrap();
        assert_eq!(tool.short, "example");
        assert_eq!(tool.description, Some("Example tool"));
        assert_eq!(tool.url, Some("https://example.com/tool"));
        assert_eq!(tool.deprecated, Some("use example2 instead."));
        assert_eq!(tool.bins, &["example", "example-helper"]);
        assert!(tool.provides_bin("example"));
        assert!(!tool.provides_bin("other"));
        if cfg!(windows) {
            assert!(tool.provides_bin("EXAMPLE.EXE"));
        }
        assert_eq!(tool.backends[0].full, "aqua:example/tool");
        assert_eq!(tool.backends[1].platforms, &["linux-x64"]);
        assert_eq!(
            tool.backend_options("github:example/tool", None).get("bin"),
            Some("example")
        );
        assert_eq!(
            tool.version_order("aqua:example/tool"),
            Some(VersionOrder::Semver)
        );
        assert_eq!(tool.idiomatic_files[0].path, ".example-version");
        assert!(!tool.idiomatic_files[0].has_parser());
        assert_eq!(tool.idiomatic_files[1].path, "example.json");
        assert_eq!(
            tool.idiomatic_files[1].version_json_path,
            Some(".tool.version")
        );
        assert_eq!(
            tool.idiomatic_files[2].version_regex,
            Some(r"version=(\S+)")
        );
        assert_eq!(tool.idiomatic_files[2].version_expr, Some("versions[0]"));
        // a file an older published registry marked `deprecated` is dropped, not read
        assert_eq!(tool.idiomatic_files.len(), 3);
        assert_eq!(tool.test.as_ref().unwrap().tools, &["node"]);
        assert!(!registry.missing_version_order);
    }

    #[test]
    fn test_dynamic_registry_defaults_missing_version_order_to_source() {
        use super::*;

        let registry = registry_from_sources(BTreeMap::from([(
            "example".to_string(),
            "backends = [\"aqua:example/tool\"]".to_string(),
        )]))
        .unwrap();

        assert_eq!(
            registry
                .get("example")
                .unwrap()
                .version_order("aqua:example/tool"),
            Some(VersionOrder::Source)
        );
        assert!(registry.missing_version_order);
    }

    #[test]
    fn test_dynamic_registry_reads_completions() {
        let registry = registry_from_sources(BTreeMap::from([(
            "example".to_string(),
            r#"
backends = ["aqua:example/tool"]
version_order = "semver"

[completions_v2]
example = "example completion {shell}"
examplectl = { run = "examplectl gen {shell}", shells = ["bash", "zsh"] }
other = { file = "other.{shell}", shells = ["fish"] }
mapped = { files = { zsh = "_mapped" } }
"#
            .to_string(),
        )]))
        .unwrap();

        let completions = registry.get("example").unwrap().completions;
        assert_eq!(completions.len(), 4);
        assert_eq!(
            completions[2].source,
            super::CompletionSource::File("other.{shell}")
        );
        assert!(completions[2].covers("fish"));
        assert_eq!(
            completions[3].source,
            super::CompletionSource::File("_mapped")
        );
        assert!(!completions[3].covers("fish"));
        assert_eq!(completions[0].command, "example");
        assert_eq!(
            completions[0].source,
            super::CompletionSource::Run("example completion {shell}")
        );
        for shell in mise_config::completions::SHELLS {
            assert!(completions[0].covers(shell), "{shell}");
        }
        assert!(!completions[0].covers("nu"));
        assert_eq!(completions[1].command, "examplectl");
        assert!(completions[1].covers("zsh"));
        assert!(!completions[1].covers("fish"));
        assert!(completions.iter().all(|c| c.env.is_empty()));
    }

    #[test]
    fn test_dynamic_registry_reads_completion_env() {
        let registry = registry_from_sources(BTreeMap::from([(
            "example".to_string(),
            r#"
backends = ["aqua:example/tool"]
version_order = "semver"

[completions_v3]
example = { run = "example completions", env = { SHELL = "{shell}" }, shells = ["bash"] }
"#
            .to_string(),
        )]))
        .unwrap();

        let completions = registry.get("example").unwrap().completions;
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].env, [("SHELL", "{shell}")]);
        assert!(!completions[0].covers("zsh"));
    }

    #[test]
    fn test_dynamic_registry_rejects_invalid_completions() {
        for (completions, expected) in [
            (r#"completions = { example = { files = {} } }"#, "nonempty"),
            (
                r#"completions = { example = { files = { nu = "x" } } }"#,
                "unknown shell",
            ),
            (
                r#"completions = { example = { run = "x", file = "x" } }"#,
                "unknown key",
            ),
            (
                r#"completions = { example = { file = "x", env = { A = "b" } } }"#,
                "unknown key",
            ),
            (
                r#"completions = { example = { run = "x", env = "A=b" } }"#,
                "env must be a table",
            ),
            (
                r#"completions = { example = { run = "x", env = { A = 1 } } }"#,
                "env.A must be a string",
            ),
            (
                r#"completions = { example = { run = "x", env = { Path = "b" } } }"#,
                "must not set",
            ),
            (r#"completions = "example completion""#, "must be a table"),
            (
                r#"completions = { "a b" = "a completion" }"#,
                "not the name of a command",
            ),
            (
                "completions = { example = false }",
                "must be a command or a table",
            ),
            (r#"completions = { example = " " }"#, "must not be blank"),
            (
                r#"completions = { example = { shells = ["bash"] } }"#,
                "run must be a string",
            ),
            (
                r#"completions = { example = { run = "example completion", shells = [] } }"#,
                "shells must not be empty",
            ),
            (
                r#"completions = { example = { run = "example completion", shells = ["nu"] } }"#,
                "shells must list",
            ),
            (
                r#"completions = { example = { run = "example completion", shells = ["zsh", "zsh"] } }"#,
                "must not list a shell twice",
            ),
            (
                r#"completions = { example = { run = "example completion", shell = ["bash"] } }"#,
                "unknown key",
            ),
        ] {
            let source = format!(
                "backends = [\"aqua:example/tool\"]\nversion_order = \"semver\"\n{completions}"
            );
            let err = match super::parse_registry_tool(
                "example",
                &toml::from_str::<toml::Value>(&source).unwrap(),
            ) {
                Ok(_) => panic!("{completions} was accepted"),
                Err(err) => format!("{err:#}"),
            };
            assert!(err.contains(expected), "{completions}: {err}");
        }
    }

    #[test]
    fn test_dynamic_registry_drops_the_retired_cmake_floor_file() {
        let registry = registry_from_sources(BTreeMap::from([(
            "cmake".to_string(),
            r#"
backends = ["aqua:Kitware/CMake"]
version_order = "semver"
idiomatic_files = [{ path = "CMakeLists.txt", version_regex = 'cmake_minimum_required\((\S+)' }]
"#
            .to_string(),
        )]))
        .unwrap();

        assert!(registry.get("cmake").unwrap().idiomatic_files.is_empty());
    }

    #[test]
    fn test_dynamic_registry_rejects_unknown_idiomatic_file_fields() {
        use super::*;

        let err = registry_from_sources(BTreeMap::from([(
            "example".to_string(),
            r#"
backends = ["aqua:example/tool"]
version_order = "source"
idiomatic_files = [{ path = ".example-version", parser = "shell" }]
"#
            .to_string(),
        )]))
        .err()
        .unwrap();

        assert!(
            format!("{err:#}").contains("unknown idiomatic file field: parser"),
            "{err:#}"
        );
    }

    #[test]
    fn test_dynamic_registry_rejects_download_template_url() {
        use super::*;

        let err = registry_from_sources(BTreeMap::from([(
            "example".to_string(),
            r#"
backends = ["aqua:example/tool"]
version_order = "source"
url = "https://example.com/tool-{{ version }}.tar.gz"
"#
            .to_string(),
        )]))
        .err()
        .unwrap();

        assert!(
            format!("{err:#}").contains("url must be a project homepage or repository URL"),
            "{err:#}"
        );
    }

    #[test]
    fn test_registry_archive_only_reads_top_level_registry_directory() {
        use super::*;

        let archive = registry_archive(&[
            (
                "registry/example.toml",
                "backends = [\"aqua:good/tool\"]\nversion_order = \"source\"",
            ),
            (
                "e2e/registry/example.toml",
                "backends = [\"aqua:wrong/tool\"]",
            ),
        ]);
        let registry = parse_registry_archive(archive.path()).unwrap();

        assert_eq!(
            registry.get("example").unwrap().backends[0].full,
            "aqua:good/tool"
        );
    }

    #[test]
    fn test_registry_archive_rejects_nested_registry_directory() {
        use super::*;

        let archive = registry_archive(&[(
            "e2e/registry/example.toml",
            "backends = [\"aqua:wrong/tool\"]",
        )]);

        assert!(parse_registry_archive(archive.path()).is_err());
    }

    #[test]
    fn test_registry_archive_limits() {
        use super::*;

        let mut size = 0;
        assert!(
            track_registry_archive_entry(MAX_REGISTRY_ARCHIVE_ENTRIES, 0, &mut size)
                .unwrap_err()
                .to_string()
                .contains("too many entries")
        );
        assert!(
            track_registry_archive_entry(0, MAX_REGISTRY_ARCHIVE_ENTRY_SIZE + 1, &mut size)
                .unwrap_err()
                .to_string()
                .contains("entry is too large")
        );
        size = MAX_REGISTRY_ARCHIVE_SIZE;
        assert!(
            track_registry_archive_entry(0, 1, &mut size)
                .unwrap_err()
                .to_string()
                .contains("archive is too large")
        );
    }

    #[test]
    fn test_tool_disabled() {
        use super::*;
        let name = "cargo";

        assert!(tool_enabled(None, &BTreeSet::new(), &name));
        assert!(!tool_enabled(
            Some(&BTreeSet::new()),
            &BTreeSet::new(),
            &name
        ));
        assert!(tool_enabled(
            Some(&BTreeSet::from(["cargo"])),
            &BTreeSet::new(),
            &name
        ));
        assert!(!tool_enabled(None, &BTreeSet::from(["cargo"]), &name));
        assert!(tool_enabled(
            Some(&BTreeSet::from(["cargo"])),
            &BTreeSet::from(["cargo"]),
            &name
        ));
    }

    #[test]
    fn test_registry_iteration_is_sorted() {
        use super::*;

        // The interactive tool selector and --all test-tool path consume registry
        // iteration order directly, so keep PHF lookup separate from sorted output.
        let keys = REGISTRY.keys().collect::<Vec<_>>();
        let mut sorted = keys.clone();
        sorted.sort_unstable();

        assert!(!keys.is_empty());
        assert_eq!(keys, sorted);
    }

    #[test]
    fn test_backend_platform_exclusions() {
        use super::registry_platform::matches_platform;
        let matches = |selectors: &[&str]| matches_platform(selectors, "windows", "arm64");
        assert!(!matches(&["windows-x64", "!windows-arm64"]));
        assert!(!matches(&["!arm64", "windows"]));
        assert!(!matches(&["!windows"]));
        assert!(matches(&["!windows-x64", "!linux"]));
        assert!(matches(&["windows-x64", "!x64"]));
        assert!(!matches(&["=windows-x64"]));
        assert!(matches(&["=windows-arm64"]));
        assert!(matches_platform(&["=windows-x64"], "windows", "x64"));
        assert!(!matches_platform(
            &["windows", "!windows-arm64"],
            "linux",
            "x64"
        ));
    }

    #[test]
    fn test_backend_platform_matching_normalizes_settings() {
        use super::*;

        for (raw_os, raw_arch, selector) in [
            ("windows", "x86_64", "windows-x64"),
            ("windows", "amd64", "x64"),
            ("linux", "aarch64", "linux-arm64"),
            ("darwin", "x86_64", "macos-x64"),
        ] {
            let settings = Settings {
                os: Some(raw_os.to_string()),
                arch: Some(raw_arch.to_string()),
                ..Default::default()
            };

            assert!(
                backend_matches_platform(&[selector], &settings),
                "{raw_os}-{raw_arch} should match normalized selector {selector}"
            );
        }
    }

    // A tool's `os` list drops it from the tool request set before any backend is consulted, so a
    // list that no longer matches what the backend can do makes mise refuse a tool that works.
    //
    // All 52 entries whose `os` line left out `windows` were put through `mise install` on Windows
    // and then had whatever landed on disk executed. Five of them produced a working Windows
    // executable -- `entire.exe version` reports `OS/Arch: windows/amd64`, `gitsign.exe --version`
    // reports `gitsign version v0.17.1` -- while their `os` line still said linux and macos only.
    // `acli`, `mimirtool` and `specstory` joined them later, measured the same way, once the
    // vendored aqua snapshot stopped restricting them.
    //
    // Installing is not evidence on its own: eight more installed successfully and unpacked no
    // Windows executable at all (`libsql-server` extracts a source tarball), so they keep their
    // restriction. So do the few the sweep could not settle for reasons that have nothing to do
    // with Windows -- `cocoapods` needs a ruby that is not there, `swift` overflowed the capture.
    // Unsettled is not the same as wrong, and only measured entries were changed.
    //
    // Read from `BAKED_REGISTRY` rather than `REGISTRY`: the claim under test is about the
    // `registry/*.toml` files in this commit, and `REGISTRY` hands back a cached floating registry
    // instead whenever `registry_floating` is on and the cache exists. That would let the test pass
    // against data this commit does not contain.
    //
    // Windows-only on purpose: off Windows every name here is allowed either way, so the assertion
    // would hold without the change and prove nothing.
    #[cfg(windows)]
    #[test]
    fn tools_that_run_on_windows_are_not_restricted_away_from_it() {
        use super::*;

        for short in [
            "entireio-cli",
            "gitsign",
            "go-swagger",
            "grpc-health-probe",
            "httpie-go",
            "acli",
            "mimirtool",
            "specstory",
        ] {
            let rt = BAKED_REGISTRY.get(short).unwrap();
            assert!(rt.is_supported_os(), "{short}: os = {:?}", rt.os);
        }

        // The controls, and they are the point: this is not "remove every os list". Each was
        // checked the same way and each stays. `kpt` ships no Windows asset at all.
        //
        // `docker-slim` is a control twice over: it is also the fixture in
        // `e2e-win/exec_os_unsupported_tool.Tests.ps1`, which asserts the exact message mise prints
        // for a tool this platform is not listed for. Dropping its `os` line would leave that test
        // with nothing to observe, so it fails here first, by name.
        for short in ["docker-slim", "kpt"] {
            let rt = BAKED_REGISTRY.get(short).unwrap();
            assert!(!rt.is_supported_os(), "{short}: os = {:?}", rt.os);
        }
    }

    // `mod tests` imports nothing at this level -- each test brings its own `use super::*` -- so
    // this one names the path.
    fn settings_for(os: &str, arch: &str) -> crate::config::Settings {
        crate::config::Settings {
            os: Some(os.to_string()),
            arch: Some(arch.to_string()),
            ..Default::default()
        }
    }

    // Windows arm64 runs amd64 binaries under emulation. The aqua backend already assumes this in
    // `is_platform_supported`, so a registry selector of `windows-x64` was dropping backends that
    // aqua itself would have accepted -- measured with `MISE_OS`/`MISE_ARCH`, where
    // `mise registry imagemagick` returned only `conda:imagemagick` on windows/arm64 while
    // windows/x64 got `aqua:ImageMagick/ImageMagick` first.
    #[test]
    fn windows_arm64_matches_x64_selectors_the_way_aqua_does() {
        use super::*;

        let settings = settings_for("windows", "arm64");
        for selector in ["windows-x64", "x64"] {
            assert!(
                backend_matches_platform(&[selector], &settings),
                "windows-arm64 should reach the {selector} backend under emulation"
            );
        }
    }

    // The controls. Each one fails if the rule above was written more broadly than intended, and
    // together they are what distinguishes "Windows emulates amd64" from "any arm64 takes x64".
    #[test]
    fn the_x64_fallback_is_confined_to_windows_arm64() {
        use super::*;

        for (os, arch, selector) in [
            // Linux on arm64 cannot execute an x86_64 build, so no backend is the right answer.
            ("linux", "arm64", "linux-x64"),
            // macOS has Rosetta, but aqua declares no rule for it and this change invents none.
            ("macos", "arm64", "macos-x64"),
            // Right platform, wrong OS in the selector.
            ("windows", "arm64", "linux-x64"),
            // Still not alias-tolerant, which the doc comment on the function promises: these name
            // the same machine as `windows-x64` but are not the canonical spelling.
            ("windows", "arm64", "windows-amd64"),
            ("windows", "arm64", "amd64"),
            // And the emulation direction is one-way -- x64 does not get to run arm64 builds.
            ("windows", "x64", "windows-arm64"),
        ] {
            let settings = settings_for(os, arch);
            assert!(
                !backend_matches_platform(&[selector], &settings),
                "{os}-{arch} should not match {selector}"
            );
        }
    }

    // Passing the backend filter is only half of it: the http backend then looks up
    // `platforms.<key>.url`, and `platform_aliases()` has no emulation rule of its own, so
    // windows/arm64 would resolve a backend and fail to find a URL. `android-cli` declares the
    // block explicitly rather than relying on a lookup fallback, and it has to stay pointed at the
    // x64 download -- Google publishes no Windows arm64 build.
    #[test]
    fn android_cli_serves_windows_arm64_the_x64_download() {
        use super::*;

        let rt = BAKED_REGISTRY.get("android-cli").unwrap();
        for version in ["1.0.15985488", "1.1.17205650"] {
            let opts = rt.backend_options("http:android-cli", Some(version));
            for key in ["url", "checksum_url", "bin"] {
                let arm64 = opts.get_nested_string(&format!("platforms.windows-arm64.{key}"));
                let x64 = opts.get_nested_string(&format!("platforms.windows-x64.{key}"));
                assert!(arm64.is_some(), "platforms.windows-arm64.{key} is missing");
                assert_eq!(arm64, x64, "windows-arm64 {key} should be the x64 one");
            }
        }
    }

    // Google has linux-arm64 downloads for the 1.1 builds and not for the 1.0 ones. A URL that
    // 404s fails the whole `mise lock` of a project pinned to 1.0, not only that platform.
    #[test]
    fn android_cli_has_linux_arm64_from_1_1() {
        use super::*;

        let rt = BAKED_REGISTRY.get("android-cli").unwrap();
        let url = |version| {
            rt.backend_options("http:android-cli", Some(version))
                .get_nested_string("platforms.linux-arm64.url")
        };
        assert!(url("1.1.17205650").is_some_and(|url| url.contains("/linux_arm64/")));
        assert_eq!(url("1.0.15985488"), None);
    }

    // `pre-commit` ships a `.pyz` zipapp rather than a native binary, so aqua marks the package
    // `supported_envs: [darwin, linux]` and always will -- Windows has nothing to run a shebang
    // with. A short name resolves to `backends().first()` and there is no install-time fallback,
    // so without the `platforms` annotation Windows lands on that backend and stops, with the
    // registered `pipx:` one never reached. Split by platform rather than written as one test
    // because the pair is its own control: the same expression has to answer differently by
    // platform, which is the whole claim.
    //
    // Both first assert that `MISE_BACKENDS_PRE_COMMIT` is unset: `backends()` returns that
    // override ahead of every filter, so a process carrying one would make these pass or fail
    // without touching the registry at all. Asserted rather than cleared, because removing it
    // would mutate process-wide state other tests share.
    //
    // Read from `BAKED_REGISTRY` for the same reason the `os` test above does: the claim is about
    // `registry/pre-commit.toml` in this commit, and `REGISTRY` substitutes a cached floating
    // registry whenever `registry_floating` is on and the cache exists.
    #[cfg(windows)]
    #[test]
    fn pre_commit_falls_through_to_pipx_on_windows() {
        use super::*;

        assert!(env::var("MISE_BACKENDS_PRE_COMMIT").is_err());
        let backends = BAKED_REGISTRY.get("pre-commit").unwrap().backends();
        assert_eq!(
            backends.first().copied(),
            Some("pypi:pre-commit"),
            "{backends:?}"
        );
    }

    // Not `not(windows)`: mise runs on Android too, where `backend_matches_platform` sees `android`
    // and drops the aqua backend along with Windows, so this expectation would be wrong there.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn pre_commit_keeps_the_aqua_backend_off_windows() {
        use super::*;

        assert!(env::var("MISE_BACKENDS_PRE_COMMIT").is_err());
        let backends = BAKED_REGISTRY.get("pre-commit").unwrap().backends();
        assert_eq!(
            backends.first().copied(),
            Some("aqua:pre-commit/pre-commit"),
            "{backends:?}"
        );
    }

    #[test]
    fn test_backend_platform_matching_preserves_os_only_and_order() {
        use super::*;

        let settings = Settings {
            os: Some("darwin".to_string()),
            arch: Some("amd64".to_string()),
            ..Default::default()
        };
        let backends = [
            RegistryBackend {
                full: "aqua:first/tool",
                platforms: &["macos"],
                min_version: None,
                max_version: None,
                attestations_since: None,
                signing_environment: None,
                options: &[],
            },
            RegistryBackend {
                full: "github:second/tool",
                platforms: &["macos-x64"],
                min_version: None,
                max_version: None,
                attestations_since: None,
                signing_environment: None,
                options: &[],
            },
            RegistryBackend {
                full: "cargo:third-tool",
                platforms: &[],
                min_version: None,
                max_version: None,
                attestations_since: None,
                signing_environment: None,
                options: &[],
            },
            RegistryBackend {
                full: "npm:excluded-tool",
                platforms: &["linux"],
                min_version: None,
                max_version: None,
                attestations_since: None,
                signing_environment: None,
                options: &[],
            },
        ];

        let matching = backends
            .iter()
            .filter(|backend| backend_matches_platform(backend.platforms, &settings))
            .map(|backend| backend.full)
            .collect::<Vec<_>>();

        assert_eq!(
            matching,
            ["aqua:first/tool", "github:second/tool", "cargo:third-tool"]
        );

        let alias_selector = RegistryBackend {
            full: "github:owner/repo",
            platforms: &["darwin-amd64"],
            min_version: None,
            max_version: None,
            attestations_since: None,
            signing_environment: None,
            options: &[],
        };
        assert!(!backend_matches_platform(
            alias_selector.platforms,
            &settings
        ));
    }

    #[test]
    fn test_backend_options_parse_toml_values() {
        use super::*;

        static OPTIONS: &[(&str, &str)] = &[
            ("bin", r#""rg""#),
            ("prerelease", "true"),
            ("strip_components", "1"),
            (
                "targets",
                r#"["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"]"#,
            ),
            (
                "platforms",
                r#"{ linux-x64 = { asset_pattern = "tool-linux.tar.gz" } }"#,
            ),
        ];
        static BACKENDS: &[RegistryBackend] = &[RegistryBackend {
            full: "github:owner/repo",
            platforms: &[],
            min_version: None,
            max_version: None,
            attestations_since: None,
            signing_environment: None,
            options: OPTIONS,
        }];
        let tool = RegistryTool {
            short: "test",
            description: None,
            url: None,
            deprecated: None,
            version_order: VersionOrder::Source,
            version_aliases: &[],
            backends: BACKENDS,
            bins: &[],
            completions: &[],
            aliases: &[],
            overrides: &[],
            test: &None,
            os: &[],
            idiomatic_files: &[],
            detect: &[],
        };

        let opts = tool.backend_options("github:owner/repo", None);

        assert_eq!(opts.get("bin"), Some("rg"));
        assert_eq!(
            opts.opts.get("prerelease"),
            Some(&toml::Value::Boolean(true))
        );
        assert_eq!(
            opts.opts.get("strip_components"),
            Some(&toml::Value::Integer(1))
        );
        assert!(opts.opts.get("targets").is_some_and(toml::Value::is_array));
        assert_eq!(
            opts.get_nested_string("platforms.linux-x64.asset_pattern"),
            Some("tool-linux.tar.gz".to_string())
        );
    }

    #[test]
    fn test_version_alias_applies_to_listed_backends() {
        let value = toml::from_str::<toml::Value>(
            r#"
backends = ["pipx:copier"]
version_aliases = { stable = "latest" }
version_order = "source"
"#,
        )
        .unwrap();
        let (tool, _) = super::parse_registry_tool("test", &value).unwrap();

        // the registry stores `pipx:` as `pypi:`, and either spelling finds it
        for full in ["pipx:copier", "pypi:copier"] {
            assert_eq!(tool.version_alias(full, "stable"), Some("latest"));
        }
        assert_eq!(tool.version_alias("pipx:other", "stable"), None);
        assert_eq!(tool.version_alias("pipx:copier", "beta"), None);
    }

    #[test]
    fn test_semver_registry_order_only_applies_to_supported_backends() {
        use super::*;

        static BACKENDS: &[RegistryBackend] = &[
            RegistryBackend {
                full: "aqua:owner/repo",
                platforms: &[],
                min_version: None,
                max_version: None,
                attestations_since: None,
                signing_environment: None,
                options: &[],
            },
            RegistryBackend {
                full: "npm:package",
                platforms: &[],
                min_version: None,
                max_version: None,
                attestations_since: None,
                signing_environment: None,
                options: &[],
            },
        ];
        let tool = RegistryTool {
            short: "test",
            description: None,
            url: None,
            deprecated: None,
            version_order: VersionOrder::Semver,
            version_aliases: &[],
            backends: BACKENDS,
            bins: &[],
            completions: &[],
            aliases: &[],
            overrides: &[],
            test: &None,
            os: &[],
            idiomatic_files: &[],
            detect: &[],
        };

        assert_eq!(
            tool.version_order("aqua:owner/repo"),
            Some(VersionOrder::Semver)
        );
        assert_eq!(tool.version_order("npm:package"), None);
    }

    #[tokio::test]
    async fn test_backend_env_override() {
        let _config = Config::get().await.unwrap();
        use super::*;

        // Clear the cache first
        ENV_BACKENDS.lock().unwrap().clear();

        // Test with a known tool from the registry
        if let Some(tool) = REGISTRY.get("node") {
            // First test without env var - should return default backends
            let default_backends = tool.backends();
            assert!(!default_backends.is_empty());

            // Test with env var override
            crate::env::set_var("MISE_BACKENDS_NODE", "test:backend");
            let overridden_backends = tool.backends();
            assert_eq!(overridden_backends.len(), 1);
            assert_eq!(overridden_backends[0], "test:backend");

            // Clean up
            crate::env::remove_var("MISE_BACKENDS_NODE");
            ENV_BACKENDS.lock().unwrap().clear();
        }
    }

    #[test]
    fn test_normalize_remote() {
        use super::*;

        // Standard HTTPS URLs should work
        let result = normalize_remote("https://github.com/mise-plugins/vfox-node.git");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "github.com/mise-plugins/vfox-node");

        // file:// URLs should return an error (no host)
        let result = normalize_remote("file:///path/to/repo");
        assert!(result.is_err());

        // Invalid URLs should return an error
        let result = normalize_remote("not-a-url");
        assert!(result.is_err());
    }

    #[test]
    fn test_is_trusted_plugin_rejects_non_normalizable_remote() {
        use super::*;

        assert!(!is_trusted_plugin("cmake", "not-a-url"));
    }

    #[test]
    fn test_is_trusted_plugin_rejects_non_registry_plugin_url() {
        use super::*;

        assert!(!is_trusted_plugin(
            "vfox-attacker-evil",
            "https://github.com/attacker/evil.git"
        ));
    }

    #[test]
    fn test_is_trusted_plugin_accepts_official_registry_plugin_url() {
        use super::*;

        assert!(is_trusted_plugin(
            "cmake",
            "https://github.com/mise-plugins/vfox-cmake.git"
        ));
        assert!(is_trusted_plugin(
            "vfox-jdx-vfox-mongod",
            "https://github.com/jdx/vfox-mongod.git"
        ));
    }

    /// The registry trusts every asdf plugin it lists, even in paranoid mode, so it
    /// lists only plugins hosted by jdx or mise-plugins. A third-party owner can rename
    /// their account, and whoever registers the old name then serves the plugin.
    #[test]
    fn test_registry_asdf_plugins_are_first_party() {
        use super::*;

        // the registry this commit ships, not a floating registry cache
        let third_party: Vec<_> = BAKED_REGISTRY
            .values()
            .flat_map(|tool| tool.backends.iter().map(|backend| backend.full))
            .filter(|full| full.starts_with("asdf:"))
            .filter(|full| {
                !normalize_remote(&full_to_url(full)).is_ok_and(|r| is_first_party_remote(&r))
            })
            .collect();
        assert!(
            third_party.is_empty(),
            "registry lists third-party asdf plugins: {third_party:?}"
        );
    }

    /// A floating registry cache can still list a third-party asdf plugin; it
    /// is never trusted through the registry.
    #[test]
    fn test_registry_trusts_only_first_party_asdf_plugins() {
        use super::*;

        assert_eq!(
            trusted_registry_plugin_remote("asdf:someone/asdf-tool"),
            None
        );
        assert_eq!(
            trusted_registry_plugin_remote("asdf:https://gitlab.com/someone/asdf-tool"),
            None
        );
        assert_eq!(
            trusted_registry_plugin_remote("asdf:jdx/mise-julia").as_deref(),
            Some("github.com/jdx/mise-julia")
        );
        assert_eq!(
            trusted_registry_plugin_remote("asdf:mise-plugins/asdf-jq").as_deref(),
            Some("github.com/mise-plugins/asdf-jq")
        );
        assert!(trusted_registry_plugin_remote("vfox:someone/vfox-tool").is_some());
        assert_eq!(trusted_registry_plugin_remote("aqua:jqlang/jq"), None);
    }

    #[test]
    fn test_is_trusted_plugin_rejects_shorthand_mismatch() {
        use super::*;

        assert!(!is_trusted_plugin(
            "cmake",
            "https://github.com/attacker/vfox-cmake.git"
        ));
    }
}
