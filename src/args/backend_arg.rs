use crate::args::ProjectTools;
use crate::backend::backend_type::BackendType;
use crate::backend::options::VersionOrder;
use crate::backend::{ABackend, unalias_backend};
use crate::config::{AliasMetadata, Config, Settings, SettingsExt};
use crate::plugins::PluginType;
use crate::registry::REGISTRY;
use crate::toolset::install_state::InstallStateTool;
use crate::toolset::{
    ResolvedToolOptions, ToolOptionSource, ToolSource, ToolVersionOptions, install_state,
    parse_tool_options, try_parse_tool_options,
};
use crate::{backend, config, dirs, file, lockfile, registry};
use contracts::requires;
use heck::ToShoutySnakeCase;
use jdx_err::{Result, bail};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fmt::{Debug, Display};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, LazyLock as Lazy, Mutex};

/// Longest tool name searched for "did you mean" candidates. No registry name
/// comes near it, so a longer name cannot be a typo of one.
const SUGGEST_MAX_NAME_LEN: usize = 100;
/// Distinct unknown names searched per process; later ones get no suggestions.
const SUGGEST_MAX_SEARCHES: usize = 20;

/// "Did you mean?" candidates for a tool name that is in no registry.
///
/// Each search scores the name against every mise and aqua registry entry. The
/// name can come from a config file that loads without trust, and
/// `BackendArg::backend()` runs many times per tool for callers that drop the
/// error, so each name is searched once per process, and both its length and
/// the number of names searched are bounded.
fn similar_tool_names(short: &str) -> Vec<String> {
    static SEARCHED: Lazy<Mutex<HashMap<String, Vec<String>>>> = Lazy::new(Default::default);
    let mut searched = SEARCHED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    bounded_suggestions(&mut searched, short, search_similar_tool_names)
}

fn bounded_suggestions(
    searched: &mut HashMap<String, Vec<String>>,
    short: &str,
    search: impl FnOnce(&str) -> Vec<String>,
) -> Vec<String> {
    if short.len() > SUGGEST_MAX_NAME_LEN {
        return vec![];
    }
    if let Some(suggestions) = searched.get(short) {
        return suggestions.clone();
    }
    if searched.len() >= SUGGEST_MAX_SEARCHES {
        return vec![];
    }
    let suggestions = search(short);
    searched.insert(short.to_string(), suggestions.clone());
    suggestions
}

fn search_similar_tool_names(short: &str) -> Vec<String> {
    let registry_shorts: Vec<&str> = REGISTRY.keys().collect();
    let mut suggestions: Vec<String> =
        xx::suggest::similar_n_with_threshold(short, &registry_shorts, 3, 0.8)
            .into_iter()
            .filter(|s| *s != short)
            .map(|s| s.to_string())
            .collect();

    let mise_names: HashSet<String> = suggestions.iter().cloned().collect();
    for aqua in crate::aqua::aqua_registry_wrapper::aqua_suggest(short) {
        if !mise_names.contains(&aqua.name) {
            suggestions.push(aqua.backend);
        }
    }
    suggestions
}

/// Metadata about how a backend was resolved.
/// This struct is designed for extensibility - additional fields can be added
/// as needed without breaking existing code.
#[derive(Clone, Debug, Default)]
pub struct BackendResolution {
    /// Whether the user explicitly specified the full backend (e.g., "aqua:oven-sh/bun" vs "bun").
    /// Also true when restored from install state for backward compatibility with existing installations,
    /// and for plugin-based tools initialized from the plugin registry.
    pub explicit: bool,
    /// The backend was chosen by mise for this request, not by the user, so it
    /// is not recorded in the install manifest as the tool's backend.
    forced: bool,
    /// The backend is the one an existing installation came from. `MISE_BACKENDS_*`
    /// chooses what to install, so it does not change this.
    recorded: bool,
}

impl BackendResolution {
    pub(crate) fn new(explicit: bool) -> Self {
        Self {
            explicit,
            forced: false,
            recorded: false,
        }
    }

    /// A backend that mise requires for one request, such as the one that
    /// publishes the artifact a `packageManager` checksum was computed for.
    /// It is pinned like an explicit backend while the request lasts.
    pub(crate) fn forced() -> Self {
        Self {
            explicit: true,
            forced: true,
            recorded: false,
        }
    }
}

#[derive(Clone)]
pub struct BackendArg {
    /// short or full identifier (what the user specified), "node", "prettier", "npm:prettier", "cargo:eza"
    pub short: String,
    /// full identifier, "core:node", "npm:prettier", "cargo:eza", "vfox:version-fox/vfox-nodejs"
    full: Option<String>,
    /// the name of the tool within the backend, e.g.: "node", "prettier", "eza", "vfox-nodejs"
    pub tool_name: String,
    /// ~/.local/share/mise/cache/<THIS>
    cache_path: PathBuf,
    /// ~/.local/share/mise/installs/<THIS>
    installs_path: PathBuf,
    /// ~/.local/share/mise/downloads/<THIS>
    downloads_path: PathBuf,
    pub opts: Option<ToolVersionOptions>,
    opts_source: Option<ToolOptionSource>,
    resolution: BackendResolution,
    registry_version: Option<String>,
    install_short: Option<&'static str>,
    // Prune resolves other projects in one process. Their aliases need
    // the registry name from the declaring project, even after routing
    // has replaced the target with a concrete backend.
    tracked_registry_short: Option<String>,
    /// The project whose `[tool_alias]` and `[plugins]` say what `short` is, when that
    /// differs from the config of the directory mise runs in.
    project: Option<Arc<ProjectTools>>,
    /// The limit of [`Self::os_limit`], where it is not the one of this backend.
    kept_os_limit: Option<Option<Vec<String>>>,
    // TODO: make this not a hash key anymore to use this
    // backend: OnceCell<ABackend>,
}

impl<A: AsRef<str>> From<A> for BackendArg {
    fn from(s: A) -> Self {
        let short = unalias_backend(s.as_ref()).into_owned();
        // Check if this is a full backend identifier (e.g., "aqua:oven-sh/bun")
        // If so, treat it as explicit since the user specified the backend
        let explicit = if let Some((prefix, _)) = short.split_once(':') {
            BackendType::guess(prefix) != BackendType::Unknown
        } else {
            false
        };
        let (short_parsed, tool_name, opts) = parse_backend_components(&short, None);
        Self::new_raw(
            short_parsed,
            None,
            tool_name,
            opts,
            BackendResolution::new(explicit),
        )
    }
}

// An earlier mise recorded the backend a `packageManager` checksum forces as the
// tool's explicit backend, which pinned every later request for it to npm. Until
// such manifests have aged out, they are read as the registry's choice again.
crate::remove_by!("2027.10.0", "forced-checksum-backend-records");

pub fn recorded_by_checksum_backend(short: &str, full: Option<&String>) -> bool {
    matches!(
        (short, full.map(String::as_str)),
        ("bun", Some("npm:bun"))
            | ("npm", Some("npm:npm"))
            | ("pnpm", Some("npm:pnpm"))
            | ("yarn", Some("npm:yarn" | "http:yarn"))
    )
}

impl From<InstallStateTool> for BackendArg {
    fn from(ist: InstallStateTool) -> Self {
        let explicit =
            ist.explicit_backend && !recorded_by_checksum_backend(&ist.short, ist.full.as_ref());
        let (short, tool_name, mut opts) = parse_backend_components(&ist.short, ist.full.as_ref());

        // Merge manifest opts into the parsed opts (manifest opts provide defaults)
        if !ist.opts.is_empty() {
            let tvo = opts.get_or_insert_with(ToolVersionOptions::default);
            for (k, v) in ist.opts {
                tvo.opts.entry(k).or_insert(v);
            }
        }

        let opts_source = opts.as_ref().map(|_| ToolOptionSource::InstallManifest);
        let mut tool = Self::new_raw(
            short,
            ist.full,
            tool_name,
            None,
            BackendResolution::new(explicit),
        );
        tool.opts = opts;
        tool.opts_source = opts_source;
        if let Some(installs_path) = ist.installs_path {
            tool.installs_path = writable_installs_path(installs_path);
        }
        tool
    }
}

/// The install dir a backend built from install state writes new versions to.
///
/// Install state records the directory that supplied a tool, which is a shared
/// or system one when the user has none of its versions. Those are read-only
/// fallbacks, so new versions go to the same-named dir under the user's own
/// installs dir. Versions already in the shared dir are still found there,
/// because install-path lookups fall back to the shared dirs when the user's
/// path does not exist.
fn writable_installs_path(installs_path: PathBuf) -> PathBuf {
    if installs_path.starts_with(*dirs::INSTALLS) {
        return installs_path;
    }
    let in_shared_dir = crate::env::shared_install_dirs()
        .iter()
        .any(|dir| installs_path.starts_with(dir));
    match installs_path.file_name() {
        Some(name) if in_shared_dir => dirs::INSTALLS.join(name),
        _ => installs_path,
    }
}

/// Split a string like `"http:hello[url=...,bin=bin]"` into `("http:hello", "url=...,bin=bin")`.
/// Returns `None` if no bracketed opts are present.
pub fn split_bracketed_opts(s: &str) -> Option<(&str, &str)> {
    if !s.ends_with(']') {
        return None;
    }
    let (name, opts, suffix) = split_bracketed_opts_with_suffix(s)?;
    suffix.is_empty().then_some((name, opts))
}

/// Split inline options while preserving a following version, even when option
/// values contain '@', quoted brackets, or nested arrays.
pub(crate) fn split_bracketed_opts_with_suffix(s: &str) -> Option<(&str, &str, &str)> {
    if !s.contains('[') {
        return None;
    }
    let mut bracket_start = None;
    let mut depth = 0;
    let mut in_single_quotes = false;
    let mut in_double_quotes = false;
    let mut escaped = false;

    for (index, ch) in s.char_indices() {
        match ch {
            '\'' if !in_double_quotes => in_single_quotes = !in_single_quotes,
            '"' if !in_single_quotes && !escaped => in_double_quotes = !in_double_quotes,
            '[' if !in_single_quotes && !in_double_quotes => {
                bracket_start.get_or_insert(index);
                depth += 1;
            }
            ']' if !in_single_quotes && !in_double_quotes => {
                let start = bracket_start?;
                depth -= 1;
                if depth == 0 {
                    return Some((&s[..start], &s[start + 1..index], &s[index + 1..]));
                }
            }
            _ => {}
        }

        escaped = in_double_quotes && ch == '\\' && !escaped;
    }

    None
}

/// Strip trailing `[...]` opts from a string, e.g. `"foo[a=1]"` → `"foo"`.
pub fn strip_opts(s: &str) -> String {
    split_bracketed_opts(s)
        .map(|(name, _)| name.to_string())
        .unwrap_or_else(|| s.to_string())
}

/// Whether a plugin installed under `short` takes precedence over the registry entry.
///
/// A plugin whose backend is disabled by `disable_backends` does not. Existing installations
/// are left on disk, but a disabled backend must not participate in shorthand resolution
/// (discussions/6021, discussions/12921).
pub fn plugin_overrides_registry(short: &str) -> bool {
    install_state::get_plugin_type(short)
        .is_some_and(|plugin_type| plugin_type_overrides_registry(short, plugin_type))
}

fn plugin_type_overrides_registry(short: &str, plugin_type: PluginType) -> bool {
    let backend_type = match plugin_type {
        PluginType::Asdf => BackendType::Asdf,
        PluginType::Vfox => BackendType::Vfox,
        PluginType::VfoxBackend => BackendType::VfoxBackend(short.to_string()),
        PluginType::Package | PluginType::BootstrapSettings | PluginType::Service => return true,
    };
    !backend::is_disabled_backend_type(&backend_type)
}

/// The environment variables that can set the backend of the tool `short`, in
/// the order they are read: `MISE_BACKENDS_<NAME>`, then, for a `pypi:` tool,
/// the `MISE_BACKENDS_PIPX_<NAME>` it had as a pipx tool.
///
/// `BackendArg::full` and the checks around it read these on every lookup,
/// several thousand times in a `mise run`, and building the names was most of
/// that work. The names are built once per tool; the variables themselves are
/// read every time, since they can change while mise runs.
fn backend_override_env_keys(short: &str) -> Arc<[String]> {
    static KEYS: Lazy<Mutex<HashMap<String, Arc<[String]>>>> = Lazy::new(Default::default);
    let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(found) = keys.get(short) {
        return Arc::clone(found);
    }
    let name = unalias_backend(short);
    let mut found = vec![format!("MISE_BACKENDS_{}", name.to_shouty_snake_case())];
    if let Some(pypi) = name.strip_prefix("pypi:") {
        found.push(format!(
            "MISE_BACKENDS_PIPX_{}",
            pypi.to_shouty_snake_case()
        ));
    }
    let found: Arc<[String]> = found.into();
    keys.insert(short.to_string(), Arc::clone(&found));
    found
}

/// The backend a `MISE_BACKENDS_<TOOL>` variable gives the tool `short`.
pub(crate) fn env_backend_override(short: &str) -> Option<String> {
    if !crate::env::backend_override_vars_set() {
        return None;
    }
    backend_override_env_keys(short)
        .iter()
        .find_map(|key| env::var(key).ok())
}

fn parse_backend_components(
    short: &str,
    full: Option<&String>,
) -> (String, String, Option<ToolVersionOptions>) {
    let short = unalias_backend(short).into_owned();
    let source = full.unwrap_or(&short);
    let (source, opts) = match split_bracketed_opts(source) {
        Some((name, opts_str)) => (name, Some(parse_tool_options(opts_str))),
        None => (source.as_str(), None),
    };
    let (_backend, tool_name) = source.split_once(':').unwrap_or(("", source));
    let short = strip_opts(&short);

    (short, tool_name.to_string(), opts)
}

fn parse_backend_components_fallible(
    short: &str,
    full: Option<&String>,
) -> Result<(String, String, Option<ToolVersionOptions>)> {
    let short = unalias_backend(short).into_owned();
    let source = full.unwrap_or(&short);
    let (source, opts) = match split_bracketed_opts(source) {
        Some((name, opts_str)) => (
            name,
            Some(try_parse_tool_options(opts_str).map_err(|err| jdx_err::err!(err))?),
        ),
        None => (source.as_str(), None),
    };
    let (_backend, tool_name) = source.split_once(':').unwrap_or(("", source));
    let short = strip_opts(&short);

    Ok((short, tool_name.to_string(), opts))
}

fn plugin_backend_type(identifier: &str, project: Option<&ProjectTools>) -> Option<BackendType> {
    let (plugin_name, _tool_name) = identifier.split_once(':')?;
    // A backend plugin is the directory `plugins/<plugin_name>`, and the name comes from a config
    // key; anything but a plain file name would point somewhere else (`/app:tool` is `/app`).
    if !file::is_plain_file_name(plugin_name) {
        return None;
    }
    if let Some(project) = project {
        if let Some(plugin_type) = project.plugin_type(plugin_name) {
            return Some(plugin_type_to_backend_type(plugin_name, plugin_type));
        }
        if project.plugin_url(plugin_name).is_some() {
            return Some(BackendType::VfoxBackend(plugin_name.to_string()));
        }
    }
    if config::is_loaded() {
        let config = Config::get_();
        if project.is_none()
            && let Some(plugin_type) = config.get_configured_plugin_type(plugin_name)
        {
            return Some(plugin_type_to_backend_type(plugin_name, plugin_type));
        }
        let has_source = match project {
            Some(_) => config.shorthands().contains_key(plugin_name),
            None => config.get_repo_url(plugin_name).is_some(),
        };
        if has_source {
            return Some(BackendType::VfoxBackend(plugin_name.to_string()));
        }
    }
    install_state::get_plugin_type(plugin_name)
        .map(|plugin_type| plugin_type_to_backend_type(plugin_name, plugin_type))
}

fn plugin_type_to_backend_type(plugin_name: &str, plugin_type: PluginType) -> BackendType {
    match plugin_type {
        PluginType::Vfox => BackendType::Vfox,
        PluginType::VfoxBackend => BackendType::VfoxBackend(plugin_name.to_string()),
        PluginType::Asdf => BackendType::Asdf,
        PluginType::Package | PluginType::BootstrapSettings | PluginType::Service => {
            BackendType::Unknown
        }
    }
}

impl BackendArg {
    pub fn matches_bin_name(&self, bin_name: &str) -> bool {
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
        let matches = |name: &str| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case(bin_name)
            } else {
                name == bin_name
            }
        };
        self.short.rsplit([':', '/']).next().is_some_and(matches)
            || self.tool_name.rsplit('/').next().is_some_and(matches)
    }

    #[requires(!short.is_empty())]
    pub fn new(short: String, full: Option<String>) -> Self {
        let resolution = BackendResolution::new(full.is_some());
        let (short, tool_name, opts) = parse_backend_components(&short, full.as_ref());
        Self::new_raw(short, full, tool_name, opts, resolution)
    }

    /// The backend `full` that an existing installation of `short` came from, whatever
    /// the environment says `short` is now.
    #[requires(!short.is_empty())]
    pub(crate) fn recorded(short: String, full: String) -> Self {
        let mut ba = Self::new(short, Some(full));
        ba.resolution.recorded = true;
        ba
    }

    /// Whether this names where an existing installation came from (see [`Self::recorded`]).
    pub(crate) fn is_recorded(&self) -> bool {
        self.resolution.recorded
    }

    pub(crate) fn new_raw(
        short: String,
        full: Option<String>,
        tool_name: String,
        opts: Option<ToolVersionOptions>,
        resolution: BackendResolution,
    ) -> Self {
        let short = unalias_backend(&short).into_owned();
        // Keep each explicitly configured spelling in its own directory namespace.
        let pathname = backend::tool_directory_name(&short);
        let opts_source = opts.as_ref().map(|_| ToolOptionSource::InlineBackendArg);
        Self {
            tool_name,
            short,
            full,
            cache_path: dirs::CACHE.join(&pathname),
            installs_path: dirs::INSTALLS.join(&pathname),
            downloads_path: dirs::DOWNLOADS.join(&pathname),
            opts,
            opts_source,
            resolution,
            registry_version: None,
            install_short: None,
            tracked_registry_short: None,
            kept_os_limit: None,
            project: None,
            // backend: Default::default(),
        }
    }

    /// A preferred Nix tool must not replace the same version of the
    /// shorthand's regular backend, or be mistaken for it when the
    /// preference is disabled. Share the explicit Nix installation instead.
    /// Keep the spelling of the request for config and lockfile lookups.
    pub(crate) fn with_registry_install(&self) -> Option<Self> {
        if self.install_short.is_some() || self.short.contains(':') {
            return None;
        }
        let registry = self.registry_tool()?;
        let candidate = registry
            .backends
            .iter()
            .find(|entry| entry.full.strip_prefix("nix:") == Some(registry.short))?;
        if candidate.full != self.full_without_opts() {
            return None;
        }
        let mut ba = self.clone();
        let dir = backend::tool_directory_name(candidate.full);
        ba.install_short = Some(candidate.full);
        ba.installs_path = dirs::INSTALLS.join(&dir);
        ba.cache_path = dirs::CACHE.join(&dir);
        ba.downloads_path = dirs::DOWNLOADS.join(&dir);
        Some(ba)
    }

    pub(crate) fn install_short(&self) -> &str {
        self.install_short.unwrap_or(&self.short)
    }

    /// `installs/<tool dir>`: where this tool's versions are installed.
    pub fn installs_path(&self) -> &Path {
        &self.installs_path
    }

    /// `cache/<tool dir>`: per-version caches and incomplete-install markers.
    pub fn cache_path(&self) -> &Path {
        &self.cache_path
    }

    /// `downloads/<tool dir>`: downloaded artifacts, per version.
    pub fn downloads_path(&self) -> &Path {
        &self.downloads_path
    }

    /// Point this tool at an install dir found elsewhere (a shared install
    /// dir, or a manifest-mapped dir), instead of the one its name implies.
    pub fn set_installs_path(&mut self, path: PathBuf) {
        self.installs_path = path;
    }

    /// Stage downloads somewhere other than `downloads/<tool dir>`.
    pub fn set_downloads_path(&mut self, path: PathBuf) {
        self.downloads_path = path;
    }

    /// Returns the kebab-cased directory name used for this tool's install path.
    /// This is the canonical name used on the filesystem (e.g. "github-user-repo").
    pub fn tool_dir_name(&self) -> String {
        self.installs_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string()
    }

    /// The install directory name a mise reading `standalone_key` would use,
    /// so files can be packaged where that mise looks for them.
    pub(crate) fn standalone_dir_name(&self) -> String {
        let key = self.standalone_key();
        if key == self.short {
            self.tool_dir_name()
        } else {
            backend::tool_directory_name(&unalias_backend(&key))
        }
    }

    pub fn backend(&self) -> Result<ABackend> {
        // TODO: see above about hash key
        // let backend = self.backend.get_or_try_init(|| {
        //     if let Some(backend) = backend::get(self) {
        //         Ok(backend)
        //     } else {
        //         bail!("{self} not found in mise tool registry");
        //     }
        // })?;
        // Ok(backend.clone())
        // Before the lookup: the short-name cache would answer an alias whose name
        // is a core, registry or installed tool with that tool's backend.
        if let Some(msg) = self.removed_backend_error_before_lookup() {
            bail!("{msg}");
        } else if let Some(backend) = backend::get(self) {
            Ok(backend)
        } else if let Some(msg) = self.removed_backend_error() {
            bail!("{msg}");
        } else if self.tool_name.trim().is_empty() {
            // `core:` has an empty short name.
            let backend = self.short.split(':').next().map(str::trim);
            let backend = backend.filter(|name| !name.is_empty()).unwrap_or("asdf");
            bail!(
                "'{self}' does not name a tool: write the tool after the backend, as in '{backend}:<tool>'"
            );
        } else if let Some(full) = self.unresolved_explicit_full() {
            // A lockfile entry or install manifest named this backend for a
            // short that may well be in the registry, so the registry is not
            // what failed.
            bail!("{self} is set to backend '{full}', which mise could not resolve");
        } else if let Some((plugin_name, tool_name)) = self.short.split_once(':') {
            // Check if the plugin exists first
            if let Some(plugin_type) = install_state::get_plugin_type(plugin_name) {
                // Plugin exists, but the backend couldn't be created
                // This could be due to the tool not being available or plugin not properly installed
                match plugin_type {
                    PluginType::Asdf => {
                        bail!(
                            "asdf plugin '{plugin_name}' exists but '{tool_name}' is not available or the plugin is not properly installed"
                        );
                    }
                    PluginType::Vfox => {
                        bail!(
                            "vfox plugin '{plugin_name}' exists but '{tool_name}' is not available or the plugin is not properly installed"
                        );
                    }
                    PluginType::VfoxBackend => {
                        bail!(
                            "vfox-backend plugin '{plugin_name}' exists but '{tool_name}' is not available or the plugin is not properly installed"
                        );
                    }
                    PluginType::Package | PluginType::BootstrapSettings | PluginType::Service => {
                        bail!("package plugin '{plugin_name}' is not a tool backend");
                    }
                }
            } else {
                // Plugin doesn't exist
                bail!("{plugin_name} is not a valid plugin name");
            }
        } else {
            // Check if the tool is in the registry but has no available backends
            if let Some(rt) = REGISTRY.get(self.registry_short().as_str())
                && rt
                    .backends_for_version(self.registry_version.as_deref())
                    .is_empty()
                && !rt.backends.is_empty()
            {
                let all_backends: Vec<&str> = rt.backends.iter().map(|rb| rb.full).collect();
                bail!(
                    "{self} is in the mise tool registry but none of its backends ({}) are supported in the current configuration{}{}",
                    all_backends.join(", "),
                    self.registry_version
                        .as_ref()
                        .map(|v| format!(" for version {v}"))
                        .unwrap_or_default(),
                    backend::denied_backends_hint(&all_backends)
                        .map(|hint| format!(" ({hint})"))
                        .unwrap_or_default()
                );
            }

            let suggestions = similar_tool_names(&self.short);
            let mut msg = format!("{self} not found in mise tool registry");
            if !suggestions.is_empty() {
                msg.push_str("\n\nDid you mean?");
                for s in suggestions.iter().take(5) {
                    msg.push_str(&format!("\n  {s}"));
                }
            }
            bail!("{msg}");
        }
    }

    /// The error for a tool whose name or resolved identifier (through an alias)
    /// names a backend mise has removed.
    pub(crate) fn removed_backend_error(&self) -> Option<String> {
        self.removed_backend_error_before_lookup().or_else(|| {
            let msg = backend::removed_backend_error(&self.full())?;
            Some(format!("{}: {msg}", self.short))
        })
    }

    /// [`Self::removed_backend_error`] for what can answer before the backend
    /// cache does: the name, an explicit backend, an env override, a config
    /// alias and a lockfile pin. The cache would answer a core, registry or
    /// installed tool's name with that tool's backend.
    fn removed_backend_error_before_lookup(&self) -> Option<String> {
        self.removed_backend_error_before_lockfile()
            .or_else(|| self.removed_lockfile_pin_error())
    }

    /// The removal error when mise.lock pins this tool to a removed backend.
    /// The lookup is memoized, and `full()` runs only for such a pin, which
    /// confirms nothing above the lockfile (an alias or a plugin URL, say)
    /// overrides it.
    fn removed_lockfile_pin_error(&self) -> Option<String> {
        // As in `full()`, an env override or an explicit backend wins over the lock.
        if !config::is_loaded()
            || (self.resolution.explicit && self.full.is_some())
            || self.env_backend_override().is_some()
        {
            return None;
        }
        let short = unalias_backend(&self.short);
        let locked = self.locked_backend(&short)?;
        backend::removed_backend_error(&locked)?;
        let msg = backend::removed_backend_error(&self.full())?;
        Some(format!(
            "{}: {msg}. mise.lock pins {short} to this backend: delete its \
             entries there to install it from the registry's backend",
            self.short
        ))
    }

    /// The name, an explicit backend, an env override and a config alias.
    fn removed_backend_error_before_lockfile(&self) -> Option<String> {
        if let Some(msg) = backend::removed_backend_error(&self.short) {
            return Some(msg);
        }
        let full = self
            .env_backend_override()
            .or_else(|| self.full.clone().filter(|_| self.resolution.explicit))
            .or_else(|| self.tool_alias())?;
        backend::removed_backend_error(&full).map(|msg| format!("{}: {msg}", self.short))
    }

    /// The backend identifier, without options, that an explicit selection
    /// under a plain short (`node` → `bogus:owner/repo`) names. A short that
    /// spells the backend itself is reported by the plugin checks instead.
    fn unresolved_explicit_full(&self) -> Option<String> {
        if !self.has_explicit_backend() || self.short.contains(':') {
            return None;
        }
        let full = self.full();
        let name = split_bracketed_opts(&full).map_or(full.as_str(), |(name, _)| name);
        // The identifier goes into an error message, so drop URL credentials.
        name.contains(':')
            .then(|| install_state::state_short(name).into_owned())
    }

    pub fn backend_type(&self) -> BackendType {
        // A removed backend's `owner/repo` would otherwise resolve as a git
        // plugin URL below; leave it unknown so `backend()` names the replacement.
        if backend::removed_backend_error(&self.short).is_some() {
            return BackendType::Unknown;
        }
        // Check if this is a valid backend:tool format first
        if let Some((backend_prefix, _tool_name)) = self.short.split_once(':')
            && let Ok(backend_type) = backend_prefix.parse::<BackendType>()
        {
            return backend_type;
        }

        // Then check if this is a vfox plugin:tool format
        // We cannot reliably determine backend type within install state so we check config first.
        let project = self.effective_project();
        if let Some(backend_type) = plugin_backend_type(&self.short, project.as_deref()) {
            return backend_type;
        }

        // Derive the backend type from the same resolved identifier used by
        // `tool_name()`. For non-explicit tools, `full()` may intentionally
        // prefer the current registry backend over stale install metadata.
        let full = self.full();
        if backend::removed_backend_error(&full).is_some() {
            return BackendType::Unknown;
        }
        if let Some((backend, _)) = full.split_once(':')
            && let Ok(backend_type) = backend.parse()
        {
            return backend_type;
        }
        if let Some(backend_type) = plugin_backend_type(&full, project.as_deref()) {
            return backend_type;
        }

        // A version-scoped registry lookup with no eligible backend must not
        // revive the backend recorded by another installed version, nor
        // resolve a core plugin by name outside the registry's bounds.
        if self.has_registry_version() {
            return BackendType::Unknown;
        }

        // An explicit identifier whose backend prefix did not resolve must not
        // take the backend recorded or configured for its short name: that is
        // a different backend than the one selected.
        if self.has_explicit_backend() && full.contains(':') {
            return BackendType::Unknown;
        }

        // The plugin may not be installed yet, or another of its name may be, but the
        // project's entry says what it is.
        if let Some(plugin_type) =
            (project.as_ref()).and_then(|project| project.declared_plugin_type(&self.short))
        {
            return plugin_type_to_backend_type(&self.short, plugin_type);
        }

        // Legacy install state may have a backend type without a full
        // identifier. Keep it as a fallback when `full()` was inconclusive.
        if !self.short.contains(':')
            && let Ok(Some(backend_type)) = install_state::backend_type(&self.short)
        {
            return backend_type;
        }
        let has_source = config::is_loaded() && {
            let config = Config::get_();
            match &project {
                Some(_) => config.shorthands().contains_key(&self.short),
                None => config.get_repo_url(&self.short).is_some(),
            }
        };
        if has_source {
            let plugin_type =
                install_state::get_plugin_type(&self.short).unwrap_or(PluginType::Asdf);
            return plugin_type_to_backend_type(&self.short, plugin_type);
        }
        BackendType::Unknown
    }

    /// The registry short a bare `[tool_alias]` value points at, if there is one.
    ///
    /// A value with no backend prefix names a *tool*, not a backend:
    /// `llama = "llama.cpp"` means "whatever the registry installs for
    /// llama.cpp". Left unresolved it reaches the plugin path, which builds an
    /// asdf repo URL out of the name — so the alias either resolves to a
    /// different tool through a backend this repo no longer accepts new plugins
    /// for, or fails outright when no such plugin exists.
    ///
    /// Everything the registry knows about that tool has to be read from the
    /// same entry, not from the alias key: options, version order and OS
    /// support all key on a registry short, and `llama` is not one. Resolving
    /// the backend while losing `llama.cpp`'s `version_prefix` would install
    /// the right tool and then misread every version of it.
    ///
    /// Options are stripped for the lookup only — they are read from the alias
    /// entry separately by `get_backend_alias_opts`, so they survive either way.
    /// Legacy spellings are normalised, so `mytool = "nodejs"` finds `node`.
    pub fn aliased_registry_short(&self) -> Option<String> {
        if self.has_explicit_backend_identifier() {
            return None;
        }
        let full = self.tool_alias()?;
        // An override replaces the alias. It is checked after the alias is
        // found because most tools have none, and this runs many times per
        // tool: reading the environment costs more than the lookup above.
        if self.has_env_backend_override() {
            return None;
        }
        let name = split_bracketed_opts(&full).map_or(full.as_str(), |(name, _)| name);
        if name.contains(':') {
            return None;
        }
        let name = unalias_backend(name);
        let name = name.as_ref();
        REGISTRY.contains_key(name).then(|| name.to_string())
    }

    pub(crate) fn set_tracked_alias(&mut self, target: &str) {
        let short = if target.contains(':') || self.has_env_backend_override() {
            &self.short
        } else {
            target
        };
        self.tracked_registry_short = Some(short.to_owned());
    }

    /// The registry key this arg's metadata should be read from: the tool a
    /// bare alias points at, or the short itself.
    fn registry_short(&self) -> String {
        if let Some(short) = &self.tracked_registry_short {
            return short.clone();
        }
        self.aliased_registry_short()
            .unwrap_or_else(|| self.short.to_string())
    }

    /// Registry metadata associated with a shorthand selected by the user.
    /// Explicit backend identifiers must not accidentally inherit metadata from
    /// an unrelated registry entry with the same trailing tool name. A concrete
    /// backend restored from a lockfile under a bare shorthand remains eligible:
    /// it records resolution, not an explicit backend identifier from the user.
    pub fn registry_tool(&self) -> Option<&'static crate::registry::RegistryTool> {
        if self.has_explicit_backend_identifier() {
            return None;
        }
        REGISTRY.get(&self.registry_short())
    }

    /// The registry's `deprecated` notice for this tool: its shorthand and why not to use it.
    ///
    /// Only when the resolved backend is one of the entry's own, so a plugin that overrides
    /// the shorthand is not told about a CLI it doesn't install.
    pub fn registry_deprecation(&self) -> Option<(&'static str, &'static str)> {
        let tool = self.registry_tool()?;
        let reason = tool.deprecated?;
        self.resolves_to_registry_backend(tool)
            .then_some((tool.short, reason))
    }

    fn has_explicit_backend_identifier(&self) -> bool {
        self.resolution.explicit && self.short.contains(':')
    }

    /// The key to write for this tool in a config that must stand on its own.
    ///
    /// A `[tool_alias]` only exists in the config that defines it, so a short
    /// that an alias supplies the backend for is written as the resolved
    /// backend. Anything else keeps the short the user typed, which resolves
    /// the same way wherever it is read.
    pub fn standalone_key(&self) -> String {
        if self.tool_alias().is_some() {
            self.full()
        } else {
            self.short.clone()
        }
    }

    pub fn full(&self) -> String {
        let short = unalias_backend(&self.short);
        let short = short.as_ref();

        // Check for environment variable override first
        // e.g., MISE_BACKENDS_MYTOOLS='github:myorg/mytools'
        if let Some(env_value) = self.env_backend_override() {
            return env_value;
        }

        // An explicitly resolved full backend must not be replaced by a short-name
        // alias or lockfile entry. This is also used by package.json checksum
        // declarations, which require the backend that publishes the verified artifact.
        if self.resolution.explicit
            && let Some(full) = &self.full
        {
            return full.clone();
        }

        if let Some(full) = self.tool_alias() {
            if let Some(registry_full) = self
                .aliased_registry_short()
                .and_then(|name| REGISTRY.get(name.as_str()))
                .and_then(|rt| {
                    rt.backends_for_version(self.registry_version.as_deref())
                        .first()
                        .cloned()
                })
            {
                return registry_full.to_string();
            }
            return full;
        }
        if let Some(url) = self.plugin_url() {
            return match self.plugin_type(short).unwrap_or(PluginType::Asdf) {
                PluginType::Asdf => format!("asdf:{url}"),
                PluginType::Vfox => format!("vfox:{short}"),
                PluginType::VfoxBackend => short.to_string(),
                PluginType::Package | PluginType::BootstrapSettings | PluginType::Service => {
                    short.to_string()
                }
            };
        }

        // A locked backend stays in use when the registry moves the tool to
        // another one, so re-resolving a version (`mise lock --bump`,
        // `mise upgrade`) cannot silently change where it installs from.
        // `mise backends switch` adopts the registry's backend. With
        // version-dependent registry backends, the lock only holds for
        // versions its backend can serve.
        if let Some(backend) = self.locked_backend(short)
            && self.locked_backend_serves_registry_version(&backend)
        {
            return install_state::with_request_credentials(short, backend);
        }

        let overrides_registry = self
            .plugin_type(short)
            .is_some_and(|plugin_type| plugin_type_overrides_registry(short, plugin_type));

        // For non-explicit short-name tools that are not plugins, use registry's current
        // backend if available. This allows tools to automatically switch backends when
        // the registry changes (e.g., when a tool moves from one maintainer to another).
        if !self.resolution.explicit
            && !overrides_registry
            && let Some(registry_full) = REGISTRY.get(short).and_then(|rt| {
                rt.backends_for_version(self.registry_version.as_deref())
                    .first()
                    .cloned()
            })
        {
            if let Some(stored_full) = &self.full
                && stored_full != registry_full
            {
                debug!(
                    "backend for '{short}' changed from stored '{stored_full}' to registry '{registry_full}'"
                );
            }
            return registry_full.to_string();
        }

        if self.has_registry_version()
            && !overrides_registry
            && self.registry_tool().is_some_and(|tool| {
                tool.backends_for_version(self.registry_version.as_deref())
                    .is_empty()
            })
        {
            return short.to_string();
        }

        if let Some(full) = &self.full {
            full.clone()
        } else if let Some(full) = self.installed_full(short) {
            full
        } else if let Some((plugin_name, _tool_name)) = short.split_once(':') {
            // Check if this is a plugin:tool format
            if BackendType::guess(short) != BackendType::Unknown {
                // Handle built-in backends
                short.to_string()
            } else if let Some(pt) = self.plugin_type(plugin_name) {
                match pt {
                    PluginType::Asdf => {
                        // For asdf plugins, plugin:tool format is invalid
                        // Return just the plugin name since asdf doesn't support plugin:tool structure
                        plugin_name.to_string()
                    }
                    // For vfox plugins, when already in plugin:tool format, return as-is
                    // because the plugin itself is the backend specification
                    PluginType::Vfox => short.to_string(),
                    PluginType::VfoxBackend => short.to_string(),
                    PluginType::Package | PluginType::BootstrapSettings | PluginType::Service => {
                        short.to_string()
                    }
                }
            } else if plugin_name.starts_with("asdf-") {
                // Handle asdf plugin:tool format even if not installed
                plugin_name.to_string()
            } else {
                short.to_string()
            }
        } else if let Some(pt) = self.plugin_type(short) {
            match pt {
                PluginType::Asdf => format!("asdf:{short}"),
                PluginType::Vfox => format!("vfox:{short}"),
                PluginType::VfoxBackend => short.to_string(),
                PluginType::Package | PluginType::BootstrapSettings | PluginType::Service => {
                    short.to_string()
                }
            }
        } else if let Some(full) = REGISTRY.get(short).and_then(|rt| {
            rt.backends_for_version(self.registry_version.as_deref())
                .first()
                .cloned()
        }) {
            full.to_string()
        } else {
            short.to_string()
        }
    }

    /// Carry a version boundary without making a registry choice user-explicit.
    /// Keeping this separate from `full` lets installed shorthands migrate to a
    /// newer backend while explicit identifiers, overrides, and locks stay pinned.
    pub fn with_registry_version(&self, version: &str) -> Option<Self> {
        if self.has_explicit_backend()
            || self.has_env_backend_override()
            || !self.registry_tool().is_some_and(|tool| {
                tool.backends
                    .iter()
                    .any(|b| b.min_version.is_some() || b.max_version.is_some())
            })
        {
            return None;
        }
        let mut backend = self.clone();
        backend.registry_version = Some(version.to_string());
        Some(backend)
    }

    pub(crate) fn has_registry_version(&self) -> bool {
        self.registry_version.is_some()
    }

    /// This backend configured as the registry entry for `version` would
    /// configure it, without changing which backend it is.
    pub(crate) fn for_registry_version(mut self, version: Option<&str>) -> Self {
        self.registry_version = version.map(str::to_string);
        self
    }

    /// The version this registry shorthand is being routed for, if any.
    pub(crate) fn registry_version(&self) -> Option<&str> {
        self.registry_version.as_deref()
    }

    /// Whether a lock entry's `backend` can still serve the version this tool
    /// was requested at: the registry moves some tools between backends by
    /// version, and then the lock does not keep the old one.
    pub(crate) fn locked_backend_serves_registry_version(&self, backend: &str) -> bool {
        let Some(version) = self.registry_version.as_deref() else {
            return true;
        };
        self.registry_tool()
            .is_none_or(|tool| tool.backend_supports_version(backend, version))
    }

    /// The backend this tool resolved to and the registry's backend for it at
    /// `version`, when they differ. `None` for a backend the user named
    /// (`github:owner/repo`), an environment or alias override, or a tool the
    /// registry does not know. A tool restored from its lock entry counts as
    /// explicit, so this asks whether the user wrote a bare shorthand instead.
    pub fn superseded_backend(&self, version: &str) -> Option<(String, String)> {
        if self.short.contains(':') || self.has_env_backend_override() || !config::is_loaded() {
            return None;
        }
        if self.tool_alias().is_some() {
            return None;
        }
        let registry = self
            .registry_tool()?
            .backends_for_version(Some(version))
            .first()?
            .to_string();
        let current = self.full_without_opts();
        (!same_backend_kind(&current, &registry)).then_some((current, registry))
    }

    /// [`Self::superseded_backend`], when it is a lock entry that keeps the
    /// tool on the replaced backend.
    pub(crate) fn superseded_locked_backend(
        &self,
        version: &str,
        checksum_forced: bool,
    ) -> Option<(String, String)> {
        let (current, registry) = self.superseded_backend(version)?;
        // A `packageManager` checksum forces the backend that publishes the
        // checksummed artifact, so locking records it again after every switch.
        // Once the checksum is gone nothing forces the backend, and the lock
        // entry is one the user can move off.
        if checksum_forced && recorded_by_checksum_backend(&self.short, Some(&current)) {
            return None;
        }
        let locked =
            lockfile::get_locked_backend_for_version(&Config::get_(), &self.short, Some(version))?;
        (locked == current).then_some((current, registry))
    }

    /// Warn that the lockfile keeps this tool on a backend the registry has
    /// replaced, and how to adopt the new one. `source` is where the tool is
    /// configured: `mise backends switch` only reads the global config's
    /// lockfile with `--global`.
    pub async fn warn_if_locked_backend_superseded(
        &self,
        version: &str,
        source: &ToolSource,
        checksum_forced: bool,
    ) {
        if let Some((locked, registry)) = self.superseded_locked_backend(version, checksum_forced) {
            // `mise backends switch` refuses a backend that cannot install here.
            if crate::backend::platform_unsupported_reason(&self.short, &registry, version, None)
                .await
                .is_some()
            {
                return;
            }
            let global = source.path().is_some_and(config::is_global_config);
            warn_once!(
                "{short} is locked to {locked}, but the registry now installs it from {registry}. \
                 Run `mise backends switch{flag} {short}` to switch.",
                short = self.short,
                flag = if global { " --global" } else { "" },
            );
        }
    }

    pub fn full_without_opts(&self) -> String {
        let full = self.full();
        if let Some((name, _)) = split_bracketed_opts(&full) {
            return name.to_string();
        }
        full
    }

    pub fn opts(&self) -> ToolVersionOptions {
        self.resolve_opts_with_layers(self.backend_alias_opts(), None, None)
            .into_effective()
    }

    pub(crate) fn registry_opts(&self) -> ToolVersionOptions {
        let full = self.full_without_opts();
        REGISTRY
            .get(self.registry_short().as_str())
            .map(|rt| rt.backend_options(&full, self.registry_version.as_deref()))
            .unwrap_or_default()
    }

    pub(crate) fn registry_version_alias(&self, version: &str) -> Option<&'static str> {
        let full = self.full_without_opts();
        REGISTRY
            .get(self.registry_short().as_str())
            .and_then(|tool| tool.version_alias(&full, version))
    }

    pub(crate) fn registry_version_order(&self) -> Option<VersionOrder> {
        let full = self.full_without_opts();
        REGISTRY
            .get(self.registry_short().as_str())
            .and_then(|tool| tool.version_order(&full))
    }

    pub(crate) fn resolve_opts_with_config_and_request(
        &self,
        config_opts: Option<ToolVersionOptions>,
        request_opts: Option<ToolVersionOptions>,
    ) -> ResolvedToolOptions {
        self.resolve_opts_with_layers(self.backend_alias_opts(), config_opts, request_opts)
    }

    pub(crate) fn resolve_opts_with_layers(
        &self,
        alias_opts: Option<ToolVersionOptions>,
        config_opts: Option<ToolVersionOptions>,
        request_opts: Option<ToolVersionOptions>,
    ) -> ResolvedToolOptions {
        // `mise use --path` lays another project's entry over an alias that only the
        // current project has, whose credentials are for the URLs beside them. Those
        // that the entry or the command line sets are kept, also when they are the same.
        let alias_opts = alias_opts.map(|alias| self.alias_opts_for_entry(alias));
        let mut opts = ResolvedToolOptions::default();
        opts.apply_registry(&self.registry_opts(), &self.full_without_opts());
        if let Some(manifest_opts) = self.install_manifest_opts() {
            opts.apply_overrides(manifest_opts, ToolOptionSource::InstallManifest);
        }
        if alias_opts.is_none()
            && let Some(full_opts) = self.resolved_full_opts()
        {
            opts.apply_overrides(&full_opts, ToolOptionSource::BackendAlias);
        }
        if let Some(alias_opts) = alias_opts {
            opts.apply_overrides(&alias_opts, ToolOptionSource::BackendAlias);
        }
        // The layers that follow are a tool's entry in config, which in safe mode
        // can be a project's.
        let beneath = Settings::safe_mode().then(|| opts.effective().opts.clone());
        if let Some(config_opts) = config_opts {
            opts.apply_overrides(&config_opts, ToolOptionSource::Config);
        }
        if let Some(request_opts) = request_opts {
            opts.apply_overrides(&request_opts, ToolOptionSource::Request);
        }
        if let Some(user_opts) = self.explicit_opts() {
            opts.apply_overrides(user_opts, ToolOptionSource::InlineBackendArg);
        }
        // Options are layered per key, so a project's entry that sets a URL would
        // keep the `headers` a global `[tool_alias]` has for the URLs beside them,
        // and send the operator's credentials to a host the project chose. Once
        // the entry of a project's tool changes any option, the credentials from
        // beneath it are withheld. They are told apart by value, not by source:
        // the entry's layers are effective options, which repeat the alias's.
        if let Some(beneath) = beneath
            && config::safe_mode_withholds_credentials(self)
        {
            opts.withhold_credentials_if_changed(Arc::new(beneath));
        }
        opts
    }

    pub fn explicit_opts(&self) -> Option<&ToolVersionOptions> {
        self.opts
            .as_ref()
            .filter(|_| self.opts_source == Some(ToolOptionSource::InlineBackendArg))
    }

    pub(crate) fn install_manifest_opts(&self) -> Option<&ToolVersionOptions> {
        self.opts
            .as_ref()
            .filter(|_| self.opts_source == Some(ToolOptionSource::InstallManifest))
    }

    pub(crate) fn resolved_full_opts(&self) -> Option<ToolVersionOptions> {
        let full = self.full();
        split_bracketed_opts(&full).map(|(_, opts)| parse_tool_options(opts))
    }

    pub fn has_env_backend_override(&self) -> bool {
        self.env_backend_override().is_some()
    }

    fn env_backend_override(&self) -> Option<String> {
        if self.resolution.recorded {
            return None;
        }
        env_backend_override(&self.short)
    }

    /// `alias`, the options of this tool's `[tool_alias]` value, as they apply under an entry:
    /// without the credentials when the entry is another project's.
    pub(crate) fn alias_opts_for_entry(&self, alias: ToolVersionOptions) -> ToolVersionOptions {
        if config::takes_other_project_options(self) {
            crate::toolset::without_credential_opts(&alias).unwrap_or(alias)
        } else {
            alias
        }
    }

    /// Whether this tool's `[tool_alias]` value carries credentials, such as `headers`.
    pub fn alias_has_credentials(&self) -> bool {
        self.backend_alias_opts()
            .is_some_and(|opts| crate::toolset::without_credential_opts(&opts).is_some())
    }

    /// The options in this tool's `[tool_alias]` value.
    pub(crate) fn backend_alias_opts(&self) -> Option<ToolVersionOptions> {
        if self.has_env_backend_override() {
            return None;
        }
        let alias = self.tool_alias()?;
        split_bracketed_opts(&alias).map(|(_, opts)| parse_tool_options(opts))
    }

    /// The project this tool belongs to, when that is not the one mise runs in and it
    /// gives the tool another backend.
    pub fn project(&self) -> Option<&Arc<ProjectTools>> {
        self.project.as_ref()
    }

    /// ` (backend)` for a tool that another project gives its own backend, since the name
    /// alone can then stand for two tools. Empty for any other.
    pub(crate) fn project_label(&self) -> String {
        match self.project {
            Some(_) => format!(" ({})", self.stored_full()),
            None => String::new(),
        }
    }

    fn effective_project(&self) -> Option<Arc<ProjectTools>> {
        self.project.clone().or_else(ProjectTools::current)
    }

    /// The backend that the lockfiles keep this tool on, whose name is `short`.
    fn locked_backend(&self, short: &str) -> Option<String> {
        let version = self.registry_version.as_deref();
        if let Some(project) = self.effective_project() {
            return project.locked_backend(short, version);
        }
        if !config::is_loaded() {
            return None;
        }
        lockfile::get_locked_backend_for_version(&Config::get_(), short, version)
    }

    /// The backend a `[tool_alias]` gives this tool.
    fn tool_alias(&self) -> Option<String> {
        let short = unalias_backend(&self.short);
        if let Some(project) = self.effective_project() {
            return project.alias(&short).map(str::to_string);
        }
        if !config::is_loaded() {
            return None;
        }
        Config::get_().aliased_backend(&short).map(str::to_string)
    }

    /// What a `[tool_alias]` says about this tool, besides its backend and versions. Empty when
    /// `MISE_BACKENDS_<TOOL>` picks the backend, which the alias then says nothing about.
    pub fn alias_metadata(&self) -> AliasMetadata {
        let short = unalias_backend(&self.short);
        let metadata = if let Some(project) = self.effective_project() {
            project.alias_metadata(&short).cloned()
        } else if config::is_loaded() {
            Config::get_().alias_metadata(&short).cloned()
        } else {
            None
        };
        metadata
            .filter(|metadata| !metadata.is_empty() && !self.has_env_backend_override())
            .unwrap_or_default()
    }

    /// The project page of this tool: what its `[tool_alias]` says, else its registry entry,
    /// unless the alias points the name at a backend that entry does not have.
    pub fn url(&self) -> Option<String> {
        if let Some(url) = self.alias_metadata().url {
            return Some(url);
        }
        let tool = self.registry_tool()?;
        if self.tool_alias().is_some() && !self.resolves_to_registry_backend(tool) {
            return None;
        }
        tool.url.map(str::to_string)
    }

    /// Whether the backend this tool resolves to is one that `tool`, a registry entry, lists.
    fn resolves_to_registry_backend(&self, tool: &crate::registry::RegistryTool) -> bool {
        let full = self.full_without_opts();
        tool.backends
            .iter()
            .any(|rb| split_bracketed_opts(rb.full).map_or(rb.full, |(name, _)| name) == full)
    }

    /// The type of the plugin `name`: what this tool's project declares, before what is
    /// installed or what the config of the directory mise runs in declares.
    fn plugin_type(&self, name: &str) -> Option<PluginType> {
        self.effective_project()
            .and_then(|project| project.declared_plugin_type(name))
            .or_else(|| install_state::get_plugin_type(name))
    }

    /// The backend that the installed tool or plugin `short` has.
    fn installed_full(&self, short: &str) -> Option<String> {
        let declared = self
            .effective_project()
            .and_then(|project| project.declared_plugin_type(short));
        match declared {
            Some(plugin_type) => install_state::get_tool_full_with_plugin(short, plugin_type),
            None => install_state::get_tool_full(short),
        }
    }

    /// The source a `[plugins]` entry written as this tool's name has.
    fn plugin_url(&self) -> Option<String> {
        let short = unalias_backend(&self.short);
        if let Some(project) = self.effective_project() {
            return project.plugin_url(&short).map(str::to_string);
        }
        if !config::is_loaded() {
            return None;
        }
        Config::get_().repo_urls.get(short.as_ref()).cloned()
    }

    /// This tool as `project` resolves it at `version`. It carries the project only when
    /// the config of the directory mise runs in would resolve it to something else.
    pub(crate) fn in_project(&self, project: &Arc<ProjectTools>, version: &str) -> Self {
        let mut here = self.clone();
        here.project = None;
        here.registry_version = None;
        let mut there = here.clone();
        there.project = Some(Arc::clone(project));
        let [here, there] = [here, there].map(|ba| ba.with_registry_version(version).unwrap_or(ba));
        // A bare `[tool_alias]` stands for a registry tool, whose name leaves out the options.
        if here.full() == there.full()
            && here.backend_type() == there.backend_type()
            && here.backend_alias_opts() == there.backend_alias_opts()
            && here.os_limit() == there.os_limit()
        {
            here
        } else {
            there
        }
    }

    pub(crate) fn set_opts(&mut self, opts: Option<ToolVersionOptions>) {
        self.opts = opts;
        self.opts_source = self
            .opts
            .as_ref()
            .map(|_| ToolOptionSource::InlineBackendArg);
    }

    /// Returns true if the user explicitly specified the full backend identifier.
    /// When false and the tool is not plugin-based, it may resolve to the current
    /// registry backend on next operation, allowing automatic backend migration
    /// when registry/ is updated.
    pub fn has_explicit_backend(&self) -> bool {
        self.resolution.explicit
    }

    /// Whether the install manifest should record this backend as the tool's
    /// explicit choice. A backend forced for one request is not: later requests
    /// for the same tool name follow the registry again.
    pub(crate) fn records_explicit_backend(&self) -> bool {
        self.resolution.explicit && !self.resolution.forced
    }

    /// Returns the stored backend identifier, preferring the explicitly stored value
    /// over dynamic registry resolution. For non-explicit tools, uses `full()` which
    /// respects registry updates, allowing automatic backend migration when registry/
    /// is updated. Used for lockfiles to preserve the actual installed backend when possible.
    /// Options are stripped since lockfiles have a separate options field, and so
    /// are the credentials of a URL in it: a lockfile is committed. A request's
    /// own spelling, credentials included, is what installs use.
    pub fn stored_full(&self) -> String {
        install_state::state_short(&self.stored_full_with_credentials()).into_owned()
    }

    fn stored_full_with_credentials(&self) -> String {
        // For non-explicit tools, use full() which respects registry updates.
        // This allows tools to automatically switch backends when the registry changes.
        if !self.resolution.explicit {
            let full = self.full();
            // Strip options since lockfiles have a separate options field
            if let Some((name, _)) = split_bracketed_opts(&full) {
                return name.to_string();
            }
            return full;
        }

        // For explicit tools, preserve the stored value
        let full = if let Some(full) = &self.full {
            full.clone()
        } else {
            let short = unalias_backend(&self.short);
            let short = short.as_ref();
            if let Some(full) = install_state::get_tool_full(short) {
                full
            } else if let Some(pt) = install_state::get_plugin_type(short) {
                match pt {
                    PluginType::Asdf => format!("asdf:{short}"),
                    PluginType::Vfox => format!("vfox:{short}"),
                    PluginType::VfoxBackend => short.to_string(),
                    PluginType::Package | PluginType::BootstrapSettings | PluginType::Service => {
                        short.to_string()
                    }
                }
            } else {
                self.full()
            }
        };
        // Strip options since lockfiles have a separate options field
        if let Some((name, _)) = split_bracketed_opts(&full) {
            return name.to_string();
        }
        full
    }

    pub(crate) fn tool_name(&self) -> String {
        let full = self.full();
        let (_backend, tool_name) = full.split_once(':').unwrap_or(("", &full));
        strip_opts(tool_name)
    }

    /// maps something like cargo:cargo-binstall to cargo-binstall and aqua:cargo-bins/cargo-binstall, etc
    pub fn all_fulls(&self) -> HashSet<String> {
        let full = self.full();
        let mut all = HashSet::new();
        for short in registry::shorts_for_full(&full) {
            let rt = REGISTRY.get(short).unwrap();
            let backends = rt.backends();
            if backends.contains(&full.as_str()) {
                all.insert(rt.short.to_string());
                all.extend(backends.into_iter().map(|s| s.to_string()));
            }
        }
        all.insert(full);
        all.insert(self.short.to_string());
        all
    }

    pub fn is_os_supported(&self) -> bool {
        self.is_os_supported_on(std::env::consts::OS, &crate::platform::ARCH)
    }

    /// Whether this tool is available on `os` and `arch`, which need not be the current
    /// platform's.
    pub(crate) fn is_os_supported_on(&self, os: &str, arch: &str) -> bool {
        self.os_limit().is_none_or(|selectors| {
            selectors
                .iter()
                .any(|entry| crate::platform::os_selector_matches_target(entry, os, arch))
        })
    }

    /// The only platforms this tool is available on: what the `os` of its `[tool_alias]` says,
    /// else that of its registry entry. `None` when there is no limit.
    pub(crate) fn os_limit(&self) -> Option<Vec<String>> {
        if let Some(limit) = &self.kept_os_limit {
            return limit.clone();
        }
        if let Some(selectors) = self.alias_metadata().os {
            return Some(selectors);
        }
        if self.uses_plugin() {
            return None;
        }
        self.registry_os_entry()
            .filter(|rt| !rt.os.is_empty())
            // Checked last: most tools have no limit, and this reads the environment.
            .filter(|_| !self.has_env_backend_override())
            .map(|rt| rt.os.iter().map(|os| os.to_string()).collect())
    }

    /// This tool with the limit of [`Self::os_limit`] that `other` has. A request that gets the
    /// backend of another project still decides on which platforms it wants the tool.
    pub(crate) fn with_os_limit_of(&self, other: &Self) -> Self {
        Self {
            kept_os_limit: Some(other.os_limit()),
            ..self.clone()
        }
    }

    /// The registry entry whose `os` list limits this tool. It says where the entry's own
    /// backends work, so it does not limit a name that a `[tool_alias]` points at a backend.
    /// An alias for another registry tool has the limit of that tool.
    fn registry_os_entry(&self) -> Option<&'static crate::registry::RegistryTool> {
        let short = match &self.tracked_registry_short {
            // The name itself stands for an alias to a backend: see `set_tracked_alias`.
            Some(short) if *short == self.short => return None,
            Some(short) => short.clone(),
            None if self.tool_alias().is_some() => self.aliased_registry_short()?,
            None => self.short.clone(),
        };
        REGISTRY.get(short.as_str())
    }

    /// Whether an installed plugin of this name provides the tool. Its backend is then
    /// written as the plugin (`vfox:tiny`), not as the registry entry's.
    pub fn is_provided_by_plugin(&self) -> bool {
        self.tool_alias().is_none() && self.uses_plugin()
    }

    pub(crate) fn uses_plugin(&self) -> bool {
        install_state::get_plugin_type(&self.short).is_some()
    }
}

impl FromStr for BackendArg {
    type Err = jdx_err::Error;

    fn from_str(s: &str) -> Result<Self> {
        let short = unalias_backend(s).into_owned();
        let explicit = if let Some((prefix, _)) = short.split_once(':') {
            BackendType::guess(prefix) != BackendType::Unknown
        } else {
            false
        };
        let (short_parsed, tool_name, opts) = parse_backend_components_fallible(&short, None)?;
        Ok(Self::new_raw(
            short_parsed,
            None,
            tool_name,
            opts,
            BackendResolution::new(explicit),
        ))
    }
}

impl Display for BackendArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.short)
    }
}

impl Debug for BackendArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(full) = &self.full {
            write!(f, r#"BackendArg({} -> {})"#, self.short, full)
        } else {
            write!(f, r#"BackendArg({})"#, self.short)
        }
    }
}

impl PartialEq for BackendArg {
    fn eq(&self, other: &Self) -> bool {
        self.short == other.short
    }
}

impl Eq for BackendArg {}

impl PartialOrd for BackendArg {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BackendArg {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.short.cmp(&other.short)
    }
}

impl Hash for BackendArg {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.short.hash(state);
    }
}

/// Whether two backends use the same backend kind (`aqua`, `vfox`, `asdf`,
/// `github`, ...), ignoring the repository or package they name. A registry
/// entry that moves to another repo or org within a kind installs the same way,
/// so only a change of kind counts as a backend switch.
pub fn same_backend_kind(a: &str, b: &str) -> bool {
    // `pipx:` is another name for `pypi:`, which is what the registry stores
    let (a, b) = (
        crate::backend::canonical_backend_full(a),
        crate::backend::canonical_backend_full(b),
    );
    a == b
        || matches!((a.split_once(':'), b.split_once(':')), (Some((a, _)), Some((b, _))) if a == b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use pretty_assertions::{assert_eq, assert_str_eq};

    /// Tool names from a config that loads without trust reach the registry
    /// search, so a long name is not searched, each name is searched once,
    /// and only a bounded number of names are searched at all.
    #[test]
    fn suggestion_search_is_bounded() {
        let mut searched = HashMap::new();
        let searches = std::cell::Cell::new(0);
        let mut suggest = |short: &str| {
            bounded_suggestions(&mut searched, short, |s| {
                searches.set(searches.get() + 1);
                vec![format!("{s}-hint")]
            })
        };

        assert!(suggest(&"x".repeat(SUGGEST_MAX_NAME_LEN + 1)).is_empty());
        assert_eq!(searches.get(), 0);
        for i in 0..SUGGEST_MAX_SEARCHES {
            assert_eq!(suggest(&format!("nod{i}")), vec![format!("nod{i}-hint")]);
        }
        assert_eq!(suggest("nod0"), vec!["nod0-hint".to_string()]);
        assert!(suggest("pythn").is_empty());
        assert_eq!(searches.get(), SUGGEST_MAX_SEARCHES);
    }

    #[tokio::test]
    async fn registry_min_version_keeps_backend_instances_separate() {
        use crate::args::ToolArg;
        let _config = Config::get().await.unwrap();
        // Exercise both orders: a cache hit for the shorthand must not replace
        // the backend selected for a different version in the same process.
        for (query, expected) in [
            ("hk@1.57.0", "aqua:jdx/hk"),
            ("hk@V1.57.0", "aqua:jdx/hk"),
            ("hk@1.58.1", "packslip:github.com/jdx/hk"),
            ("hk@prefix:1.57", "aqua:jdx/hk"),
            ("hk@latest", "packslip:github.com/jdx/hk"),
        ] {
            let tool: ToolArg = query.parse().unwrap();
            assert_eq!(tool.ba.full(), expected);
            assert_eq!(tool.ba.backend().unwrap().ba().full(), expected);
            assert_eq!(tool.tvr.unwrap().backend().unwrap().ba().full(), expected);
            assert!(!tool.ba.has_explicit_backend());
        }
        for full in ["packslip:github.com/jdx/hk", "aqua:jdx/hk"] {
            let explicit: ToolArg = format!("{full}@1.57.0").parse().unwrap();
            assert_eq!(explicit.ba.full(), full);
            let locked = BackendArg::new("hk".to_string(), Some(full.to_string()));
            assert!(locked.with_registry_version("1.57.0").is_none());
            assert_eq!(locked.full(), full);
        }
    }

    #[test]
    fn test_locked_backend_serves_registry_version() {
        let ba: BackendArg = "protoc-gen-connect-go".into();
        let old = "go:connectrpc.com/connect/cmd/protoc-gen-connect-go";
        let serves = |version| {
            ba.with_registry_version(version)
                .unwrap()
                .locked_backend_serves_registry_version(old)
        };
        assert!(serves("1.19.0"));
        assert!(!serves("2.0.0"));
    }

    #[test]
    fn test_matches_bin_name_uses_tool_identity() {
        let codex: BackendArg = "codex".into();
        let explicit_codex: BackendArg = "aqua:openai/codex".into();
        let node: BackendArg = "node".into();

        assert!(codex.matches_bin_name("codex"));
        assert!(explicit_codex.matches_bin_name("codex"));
        assert!(!node.matches_bin_name("codex"));
        assert!(!codex.matches_bin_name("node"));
        if cfg!(windows) {
            assert!(codex.matches_bin_name("CODEX.EXE"));
            assert!(explicit_codex.matches_bin_name("Codex.Exe"));
        } else {
            assert!(!codex.matches_bin_name("CODEX"));
        }
    }

    #[tokio::test]
    async fn test_backend_arg() {
        let _config = Config::get().await.unwrap();
        let t = |s: &str, full, tool_name, t| {
            let fa: BackendArg = s.into();
            assert_str_eq!(full, fa.full());
            assert_str_eq!(tool_name, fa.tool_name);
            assert_eq!(t, fa.backend_type());
        };
        #[cfg(unix)]
        let asdf = |s, full, name| t(s, full, name, BackendType::Asdf);
        let cargo = |s, full, name| t(s, full, name, BackendType::Cargo);
        // let core = |s, full, name| t(s, full, name, BackendType::Core);
        let npm = |s, full, name| t(s, full, name, BackendType::Npm);
        let vfox = |s, full, name| t(s, full, name, BackendType::Vfox);

        #[cfg(unix)]
        {
            asdf("asdf:clojure", "asdf:clojure", "clojure");
            vfox("clojure", "vfox:jdx/vfox-clojure", "clojure");
        }
        cargo("cargo:eza", "cargo:eza", "eza");
        t("dotnet-core", "core:dotnet", "dotnet", BackendType::Core);
        // core("node", "node", "node");
        npm("npm:@antfu/ni", "npm:@antfu/ni", "@antfu/ni");
        npm("npm:prettier", "npm:prettier", "prettier");
        vfox(
            "vfox:version-fox/vfox-nodejs",
            "vfox:version-fox/vfox-nodejs",
            "version-fox/vfox-nodejs",
        );
    }

    #[tokio::test]
    async fn test_bare_package_backend_names_are_not_implicit_tools() {
        let _config = Config::get().await.unwrap();

        for name in ["cargo", "gem"] {
            let fa: BackendArg = name.into();
            assert_str_eq!(name, fa.full());
            assert_eq!(BackendType::Unknown, fa.backend_type());
        }

        let fa: BackendArg = "cargo:ripgrep".into();
        assert_eq!(BackendType::Cargo, fa.backend_type());

        let fa: BackendArg = "gem:bashly".into();
        assert_eq!(BackendType::Gem, fa.backend_type());

        let fa: BackendArg = "npm:npm".into();
        assert_str_eq!("npm:npm", fa.full());
        assert_eq!(BackendType::Npm, fa.backend_type());
    }

    #[tokio::test]
    async fn test_bare_npm_uses_registry_tool() {
        let _config = Config::get().await.unwrap();

        let fa: BackendArg = "npm".into();
        #[cfg(windows)]
        {
            assert_str_eq!("npm:npm", fa.full());
            assert_eq!(BackendType::Npm, fa.backend_type());
        }
        #[cfg(not(windows))]
        {
            assert_str_eq!("aqua:npm/cli", fa.full());
            assert_eq!(BackendType::Aqua, fa.backend_type());
        }
    }

    #[tokio::test]
    async fn test_lockfile_resolved_shorthand_keeps_registry_metadata() {
        let _config = Config::get().await.unwrap();

        let resolved = BackendArg::new("tiny".to_string(), Some("vfox:jdx/vfox-tiny".to_string()));
        assert_eq!(resolved.registry_tool().unwrap().bins, ["rtx-tiny"]);

        let explicit: BackendArg = "vfox:jdx/vfox-tiny".into();
        assert!(explicit.registry_tool().is_none());
    }

    #[tokio::test]
    async fn test_registry_deprecation_follows_the_resolved_backend() {
        let _config = Config::get().await.unwrap();

        let (short, reason) = BackendArg::from("actionlint")
            .registry_deprecation()
            .unwrap();
        assert_eq!(short, "actionlint");
        assert!(reason.contains("arbitre"), "{reason}");

        assert!(BackendArg::from("arbitre").registry_deprecation().is_none());
        // a plugin that takes over the shorthand installs something else
        let overridden = BackendArg::new(
            "actionlint".to_string(),
            Some("asdf:actionlint".to_string()),
        );
        assert!(overridden.registry_deprecation().is_none());
    }

    #[tokio::test]
    async fn test_backend_arg_pathname() {
        let _config = Config::get().await.unwrap();
        let t = |s: &str, expected| {
            let fa: BackendArg = s.into();
            let actual = fa.installs_path.to_string_lossy();
            let expected = dirs::INSTALLS.join(expected);
            assert_str_eq!(actual, expected.to_string_lossy());
        };
        t("asdf:node", "asdf-node");
        t("node", "node");
        t("dotnet-core", "dotnet");
        t("cargo:eza", "cargo-eza");
        t("npm:@antfu/ni", "npm-antfu-ni");
        t("npm:prettier", "npm-prettier");
        t(
            "vfox:version-fox/vfox-nodejs",
            "vfox-version-fox-vfox-nodejs",
        );
        t("vfox:version-fox/nodejs", "vfox-version-fox-nodejs");
    }

    #[tokio::test]
    async fn test_backend_arg_bug_fixes() {
        let _config = Config::get().await.unwrap();

        // Test that asdf plugins in plugin:tool format return just the plugin name
        // (asdf doesn't support plugin:tool structure)
        let fa: BackendArg = "asdf-plugin:tool".into();
        assert_str_eq!("asdf-plugin", fa.full());

        // Test that vfox plugins in plugin:tool format return as-is
        let fa: BackendArg = "vfox-plugin:tool".into();
        assert_str_eq!("vfox-plugin:tool", fa.full());
    }

    #[tokio::test]
    async fn test_backend_arg_improved_error_messages() {
        let _config = Config::get().await.unwrap();

        // Test that when a plugin exists but the tool is not available,
        // we get a more specific error message instead of "not a valid backend name"
        let fa: BackendArg = "nonexistent-plugin:some-tool".into();
        let result = fa.backend();
        assert!(result.is_err());
        let error_msg = result.unwrap_err().to_string();
        assert!(
            error_msg.contains("is not a valid plugin name"),
            "Expected error to mention invalid plugin name, got: {error_msg}"
        );

        // Note: We can't easily test the case where a plugin exists but the tool doesn't
        // because that would require setting up actual plugins in the test environment.
        // The logic has been improved to check plugin existence first and provide
        // more specific error messages based on the plugin type.
    }

    #[tokio::test]
    async fn test_backend_arg_without_tool_name_has_no_backend() {
        let _config = Config::get().await.unwrap();

        // A backend prefix alone used to reach the assertion that a plugin has a name.
        for s in [
            "asdf:",
            "core:asdf:",
            "asdf: ",
            "asdf:[a=b]",
            "vfox:",
            "aqua:",
        ] {
            let fa: BackendArg = s.into();
            assert!(backend::arg_to_backend(fa.clone()).is_none(), "{s:?}");
            let error_msg = fa.backend().unwrap_err().to_string();
            assert!(
                error_msg.contains("does not name a tool"),
                "Expected error for {s:?} to mention the missing tool name, got: {error_msg}"
            );
        }
        let fa: BackendArg = "asdf:tiny".into();
        assert!(backend::arg_to_backend(fa).is_some());
    }

    #[tokio::test]
    async fn test_split_bracketed_opts_ignores_quoted_brackets() {
        let _config = Config::get().await.unwrap();

        assert_eq!(
            split_bracketed_opts(r#"http:hello-lock[pattern='a"b',bin_path="bin[debug]"]"#),
            Some(("http:hello-lock", r#"pattern='a"b',bin_path="bin[debug]""#))
        );
        assert_str_eq!(
            "http:hello-lock",
            strip_opts(r#"http:hello-lock[pattern='a"b',bin_path="bin[debug]"]"#)
        );
    }

    #[tokio::test]
    async fn test_parse_backend_opts_with_url_value_on_shorthand() {
        let _config = Config::get().await.unwrap();
        let ba: BackendArg = "tiny[api_url=https://inline.example/api/v3]".into();

        assert_eq!(ba.short, "tiny");
        assert_eq!(ba.tool_name, "tiny");
        assert_eq!(
            ba.opts().get("api_url"),
            Some("https://inline.example/api/v3")
        );
    }

    #[tokio::test]
    async fn test_parse_backend_opts_core_fields() {
        let _config = Config::get().await.unwrap();
        let ba: BackendArg =
            "pipx:ruff[depends=python,os=linux,install_env.PIPX_HOME=/tmp/pipx,install_env.REMOVE=false]".into();
        let opts = ba.opts();

        assert_eq!(opts.depends, Some(vec!["python".to_string()]));
        assert_eq!(opts.os, Some(vec!["linux".to_string()]));
        assert_eq!(
            opts.install_env.get("PIPX_HOME"),
            Some(&crate::config::env_directive::EnvValue::String(
                "/tmp/pipx".to_string()
            ))
        );
        assert_eq!(
            opts.install_env.get("REMOVE"),
            Some(&crate::config::env_directive::EnvValue::Boolean(false))
        );
        assert!(!opts.opts.contains_key("depends"));
        assert!(!opts.opts.contains_key("os"));
        assert!(!opts.opts.contains_key("install_env.PIPX_HOME"));
    }

    #[test]
    fn test_parse_backend_opts_rejects_invalid_core_fields() {
        let err = "pipx:ruff[depends={ name = \"python\" }]"
            .parse::<BackendArg>()
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("depends must be a string or array")
        );
    }

    #[tokio::test]
    async fn test_resolve_opts_overlays_registry_config_and_inline() {
        let _config = Config::get().await.unwrap();
        let ba: BackendArg = "solidity[bin=inline,foo=inline]".into();
        let config_opts = parse_tool_options("bin=config,bar=config");

        let resolved = ba.resolve_opts_with_config_and_request(Some(config_opts), None);
        let opts = resolved.effective();

        assert_eq!(ba.registry_opts().get("bin"), Some("solc"));
        assert_eq!(opts.get("bin"), Some("inline"));
        assert_eq!(opts.get("bar"), Some("config"));
        assert_eq!(opts.get("foo"), Some("inline"));
    }

    #[tokio::test]
    async fn test_resolve_opts_with_layers_preserves_alias_options() {
        let _config = Config::get().await.unwrap();
        let ba: BackendArg = "solidity[bin=inline,foo=inline]".into();
        let alias_opts = parse_tool_options("bin=alias,alias_only=alias");
        let config_opts = parse_tool_options("bin=config,config_only=config");

        let resolved = ba.resolve_opts_with_layers(Some(alias_opts), Some(config_opts), None);
        let opts = resolved.effective();

        assert_eq!(ba.registry_opts().get("bin"), Some("solc"));
        assert_eq!(opts.get("bin"), Some("inline"));
        assert_eq!(opts.get("alias_only"), Some("alias"));
        assert_eq!(opts.get("config_only"), Some("config"));
        assert_eq!(opts.get("foo"), Some("inline"));
    }

    #[test]
    fn test_manifest_record_of_a_checksum_backend_follows_the_registry() {
        let record = |short: &str, full: &str| InstallStateTool {
            short: short.to_string(),
            full: Some(full.to_string()),
            versions: vec![],
            explicit_backend: true,
            opts: Default::default(),
            installs_path: None,
        };
        // Written by a mise that recorded the forced backend as explicit.
        let stale = BackendArg::from(record("pnpm", "npm:pnpm"));
        assert!(!stale.has_explicit_backend());
        assert_eq!(stale.full(), "aqua:pnpm/pnpm");
        // An explicit backend the user picked stays.
        assert!(BackendArg::from(record("pnpm", "aqua:pnpm/pnpm")).has_explicit_backend());
        assert!(BackendArg::from(record("npm:pnpm", "npm:pnpm")).has_explicit_backend());
    }

    #[test]
    fn test_opts_include_resolved_full_bracket_options() {
        let ba = BackendArg::new_raw(
            "solidity".to_string(),
            Some("github:ethereum/solidity[foo=resolved]".to_string()),
            "ethereum/solidity".to_string(),
            None,
            BackendResolution::new(true),
        );

        let opts = ba.opts();

        assert_eq!(ba.registry_opts().get("bin"), Some("solc"));
        assert_eq!(opts.get("bin"), Some("solc"));
        assert_eq!(opts.get("foo"), Some("resolved"));
    }

    #[test]
    fn backend_override_env_keys_are_built_once_per_tool() {
        assert_eq!(
            &*backend_override_env_keys("nodejs"),
            ["MISE_BACKENDS_NODE"]
        );
        assert_eq!(
            &*backend_override_env_keys("core:node"),
            ["MISE_BACKENDS_NODE"]
        );
        assert_eq!(
            &*backend_override_env_keys("pypi:black"),
            ["MISE_BACKENDS_PYPI_BLACK", "MISE_BACKENDS_PIPX_BLACK"]
        );
        assert!(Arc::ptr_eq(
            &backend_override_env_keys("pypi:black"),
            &backend_override_env_keys("pypi:black")
        ));
    }

    /// The names are cached, not the values: a variable mise sets or removes
    /// after the first lookup still takes effect.
    #[test]
    fn env_backend_override_reads_the_variable_each_time() {
        let ba = BackendArg::from("pypi:env-override-reread");
        assert_eq!(ba.env_backend_override(), None);
        crate::env::set_var("MISE_BACKENDS_PIPX_ENV_OVERRIDE_REREAD", "pipx:legacy");
        assert_eq!(ba.env_backend_override().as_deref(), Some("pipx:legacy"));
        crate::env::set_var("MISE_BACKENDS_PYPI_ENV_OVERRIDE_REREAD", "pypi:current");
        assert_eq!(ba.env_backend_override().as_deref(), Some("pypi:current"));
        let recorded = BackendArg::recorded(ba.short.clone(), "npm:recorded".into());
        assert_eq!(recorded.env_backend_override(), None);
        assert_eq!(recorded.full(), "npm:recorded");
        crate::env::remove_var("MISE_BACKENDS_PYPI_ENV_OVERRIDE_REREAD");
        crate::env::remove_var("MISE_BACKENDS_PIPX_ENV_OVERRIDE_REREAD");
        assert_eq!(ba.env_backend_override(), None);
    }
}

#[test]
fn pypi_and_pipx_use_distinct_tool_identities() {
    let preferred = BackendArg::from("pypi:black");
    let legacy = BackendArg::from("pipx:black");
    assert_ne!(preferred, legacy);
    assert_eq!(preferred.short, "pypi:black");
    assert_eq!(legacy.short, "pipx:black");
    assert_eq!(preferred.full(), "pypi:black");
    assert_eq!(legacy.full(), "pipx:black");
    assert_ne!(preferred.installs_path, legacy.installs_path);
    assert_eq!(preferred.tool_dir_name(), "pypi-black");
    assert_eq!(BackendType::guess("pipx:black"), BackendType::Pipx);
    assert_eq!(BackendType::guess("pypi:black"), BackendType::Pipx);
}

#[test]
fn same_backend_kind_ignores_the_repository() {
    assert!(same_backend_kind(
        "vfox:mise-plugins/vfox-lua",
        "vfox:jdx/vfox-lua"
    ));
    assert!(same_backend_kind("aqua:old/name", "aqua:new/other-name"));
    assert!(!same_backend_kind("aqua:foo/bar", "github:foo/bar"));
    assert!(!same_backend_kind("vfox:jdx/vfox-lua", "asdf:jdx/vfox-lua"));
    assert!(same_backend_kind("pipx:azure-cli", "pypi:azure-cli"));
}
