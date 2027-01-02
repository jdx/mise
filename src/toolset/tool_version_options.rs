use indexmap::IndexMap;
use std::collections::BTreeSet;
use std::fmt::Formatter;
use std::hash::{Hash, Hasher};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use crate::backend::platform_target::PlatformTarget;
use crate::config::env_directive::EnvValue;
use crate::toolset::platform_options::PlatformOptions;

/// Option keys that are only relevant during initial installation and should not
/// be persisted in the manifest or serialized into task/backend option specs.
// install_env is a core field on CoreToolOptions, but parse_tool_options()
// can still place it in opts, so we filter it here as well.
pub const EPHEMERAL_OPT_KEYS: &[&str] = &[
    "postinstall",
    "preuninstall",
    "postuninstall",
    "install_env",
    "depends",
    "install_before",
    "minimum_release_age",
    "version_order",
    "auto_update",
    "bump",
    "skills",
    "exclude_bins",
    "shim",
];

/// Option keys a task's cache key leaves out, because they cannot change what a task
/// that runs the tool produces: they pick which version resolves (the resolved version
/// is in the key already), say where the tool applies (`os`), order installs, or only
/// steer mise's own upkeep of the tool.
const NON_TASK_RESULT_OPT_KEYS: &[&str] = &[
    "os",
    "depends",
    "preuninstall",
    "postuninstall",
    "install_before",
    "minimum_release_age",
    "version_order",
    "prerelease",
    "auto_update",
    "bump",
    "skills",
    "exclude_bins",
    "shim",
];

/// Options that hold nothing but credentials: the http backend's `headers`
/// (`Authorization = "Bearer ..."`), and `headers_forward`, which is an error
/// without them.
const CREDENTIAL_OPT_KEYS: &[&str] = &["headers", "headers_forward"];

/// Whether `key` names one of [`CREDENTIAL_OPT_KEYS`], under its own name or as
/// a flat per-platform key (`platforms_linux_x64_headers`).
fn is_credential_opt(key: &str) -> bool {
    CREDENTIAL_OPT_KEYS
        .iter()
        .any(|name| key == *name || is_flat_platform_opt(key, name))
}

fn is_flat_platform_opt(key: &str, name: &str) -> bool {
    key.starts_with("platform")
        && key
            .strip_suffix(name)
            .is_some_and(|rest| rest.ends_with('_'))
}

/// An option value as it may be stored in a file: the credentials of every URL
/// in it are removed at any depth (`platforms.<platform>` tables hold the same
/// options one level down), the value of an npm credential setting
/// (`npm_args = "--//host/:_authToken=..."`) is masked the way a lockfile masks
/// it, and [`CREDENTIAL_OPT_KEYS`] are dropped.
///
/// Options are rendered before they are stored, so a token templated in from
/// the environment is in the value by then. A consumer that needs the
/// credential reads it from config, which is where it was configured.
pub(crate) fn strip_option_credentials(value: &toml::Value) -> toml::Value {
    match value {
        toml::Value::String(raw) => {
            let raw = crate::lockfile::strip_lock_option_credentials(raw);
            toml::Value::String(
                mise_util::redactions::strip_credentials_in_value(&raw).into_owned(),
            )
        }
        toml::Value::Array(values) => {
            toml::Value::Array(values.iter().map(strip_option_credentials).collect())
        }
        toml::Value::Table(table) => toml::Value::Table(
            table
                .iter()
                .filter(|(k, _)| !is_credential_opt(k))
                .map(|(k, v)| (k.clone(), strip_option_credentials(v)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

/// Whether `key` names one of [`NON_TASK_RESULT_OPT_KEYS`], under its own name or as a
/// flat per-platform key (`platforms_linux_x64_bump`).
fn is_non_task_result_opt(key: &str) -> bool {
    NON_TASK_RESULT_OPT_KEYS
        .iter()
        .any(|name| key == *name || is_flat_platform_opt(key, name))
}

/// Removes the keys `left_out` names from a per-platform options table, and returns
/// whether that emptied it: a table that held only removed keys goes with them, so
/// `platforms.linux-x64` after its `headers` are removed keys like no table. A table
/// written empty stays. Only the table's own keys are options; the values inside them,
/// such as the file names `rename_exe` maps, are data and are kept whatever their names.
fn strip_platform(platform: &mut serde_json::Value, left_out: &dyn Fn(&str) -> bool) -> bool {
    match platform {
        serde_json::Value::Object(options) if !options.is_empty() => {
            options.retain(|key, _| !left_out(key));
            options.is_empty()
        }
        _ => false,
    }
}

/// Removes [`CREDENTIAL_OPT_KEYS`] from the tables in `value`, at any depth.
fn remove_credential_opts(value: &mut toml::Value) {
    match value {
        toml::Value::Array(values) => values.iter_mut().for_each(remove_credential_opts),
        toml::Value::Table(table) => table.retain(|key, value| {
            remove_credential_opts(value);
            !is_credential_opt(key)
        }),
        _ => {}
    }
}

/// `opts` without its [`CREDENTIAL_OPT_KEYS`], or `None` when it has none.
pub(crate) fn without_credential_opts(opts: &ToolVersionOptions) -> Option<ToolVersionOptions> {
    let mut left = opts.clone();
    left.opts.retain(|key, value| {
        remove_credential_opts(value);
        !is_credential_opt(key)
    });
    (left.opts != opts.opts).then_some(left)
}

/// Options as they may be stored in a file; see [`strip_option_credentials`].
pub(crate) fn strip_options_credentials<'a>(
    opts: impl IntoIterator<Item = (&'a String, &'a toml::Value)>,
) -> impl Iterator<Item = (String, toml::Value)> {
    opts.into_iter()
        .filter(|(k, _)| !is_credential_opt(k))
        .map(|(k, v)| (k.clone(), strip_option_credentials(v)))
}

/// Tool options as they may be printed.
///
/// Their templates are rendered by now, so a token the user kept out of the
/// config file can be in them: as the userinfo of a registry or download URL
/// (`source = "https://{{ env.GEM_TOKEN }}@gems.example.com"`), as a `headers`
/// value, or in `install_env`. Every string is passed through `redact`, and
/// values with no recognizable shape are replaced by `[redacted]` whole: those
/// of `headers` tables, and those under a secret-shaped name (`api_key`,
/// `NPM_TOKEN`; see [`mise_settings::is_secret_name`]).
pub fn redact_tool_options(
    mut options: ToolVersionOptions,
    redact: &dyn Fn(&str) -> String,
) -> ToolVersionOptions {
    for (key, value) in options.core.install_env.iter_mut() {
        if let EnvValue::String(s) = value {
            *s = if mise_settings::is_secret_name(key) {
                "[redacted]".to_string()
            } else {
                redact(s)
            };
        }
    }
    for (key, value) in options.opts.iter_mut() {
        *value = redact_option_value(key, value, redact);
    }
    options
}

fn redact_option_value(
    key: &str,
    value: &toml::Value,
    redact: &dyn Fn(&str) -> String,
) -> toml::Value {
    let secret = key == "headers"
        || is_flat_platform_opt(key, "headers")
        || mise_settings::is_secret_name(key);
    match value {
        toml::Value::String(_) if secret => toml::Value::String("[redacted]".to_string()),
        toml::Value::String(raw) => toml::Value::String(redact(raw)),
        toml::Value::Array(values) => toml::Value::Array(
            values
                .iter()
                .map(|v| redact_option_value(if secret { "headers" } else { "" }, v, redact))
                .collect(),
        ),
        toml::Value::Table(table) => toml::Value::Table(
            table
                .iter()
                .map(|(k, v)| {
                    let key = if secret { "headers" } else { k.as_str() };
                    (k.clone(), redact_option_value(key, v, redact))
                })
                .collect(),
        ),
        _ => value.clone(),
    }
}

const AUTO_UPDATE_ERROR: &str = "auto_update must be true, false, or a duration such as \"12h\"";

pub use mise_config::tools::CoreToolOptions;

#[derive(Debug, Default, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct RawBackendOptions {
    #[serde(flatten, default)]
    pub values: IndexMap<String, toml::Value>,
}

impl Eq for RawBackendOptions {}

impl RawBackendOptions {
    pub(crate) fn as_map(&self) -> &IndexMap<String, toml::Value> {
        &self.values
    }

    pub(crate) fn into_map(self) -> IndexMap<String, toml::Value> {
        self.values
    }
}

impl Deref for RawBackendOptions {
    type Target = IndexMap<String, toml::Value>;

    fn deref(&self) -> &Self::Target {
        &self.values
    }
}

impl DerefMut for RawBackendOptions {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.values
    }
}

impl From<IndexMap<String, toml::Value>> for RawBackendOptions {
    fn from(values: IndexMap<String, toml::Value>) -> Self {
        Self { values }
    }
}

impl FromIterator<(String, toml::Value)> for RawBackendOptions {
    fn from_iter<T: IntoIterator<Item = (String, toml::Value)>>(iter: T) -> Self {
        Self {
            values: iter.into_iter().collect(),
        }
    }
}

impl<'a> IntoIterator for &'a RawBackendOptions {
    type Item = (&'a String, &'a toml::Value);
    type IntoIter = indexmap::map::Iter<'a, String, toml::Value>;

    fn into_iter(self) -> Self::IntoIter {
        self.values.iter()
    }
}

impl<'a> IntoIterator for &'a mut RawBackendOptions {
    type Item = (&'a String, &'a mut toml::Value);
    type IntoIter = indexmap::map::IterMut<'a, String, toml::Value>;

    fn into_iter(self) -> Self::IntoIter {
        self.values.iter_mut()
    }
}

impl IntoIterator for RawBackendOptions {
    type Item = (String, toml::Value);
    type IntoIter = indexmap::map::IntoIter<String, toml::Value>;

    fn into_iter(self) -> Self::IntoIter {
        self.values.into_iter()
    }
}

/// User-specified tool options split into mise-owned core control-plane options
/// and raw backend options. `ToolVersionOptions` remains as a compatibility
/// alias while call sites move to the clearer names.
#[derive(Debug, Default, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct ToolOptions {
    #[serde(flatten, default)]
    pub core: CoreToolOptions,
    #[serde(flatten, default)]
    pub opts: RawBackendOptions,
}

// toml::Value doesn't implement Eq (due to floats), but we control the values
// and won't have NaN, so this is safe in practice.
impl Eq for ToolOptions {}

pub type ToolVersionOptions = ToolOptions;

impl Deref for ToolOptions {
    type Target = CoreToolOptions;

    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl DerefMut for ToolOptions {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.core
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolOptionSource {
    Registry,
    InstallManifest,
    BackendAlias,
    Config,
    Request,
    InlineBackendArg,
}

#[derive(Clone, Default)]
pub struct ResolvedToolOptions {
    options: ToolVersionOptions,
    sources: IndexMap<String, ToolOptionSource>,
    /// The backend whose registry entry supplied the `Registry` options. They
    /// are that backend's settings, and no other backend should read them.
    registry_backend: Option<String>,
    /// The options a config's templates render another way for another platform.
    platform_options: Option<Arc<PlatformOptions>>,
    /// In safe mode, the options beneath a project's entry, whose credentials it must not
    /// send to a host it chose, also not one it chooses only for another platform.
    withheld: Option<Arc<RawBackendOptions>>,
}

impl std::fmt::Debug for ResolvedToolOptions {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        self.options.fmt(formatter)
    }
}

// Provenance affects future resolution, but effective options remain the
// request's equality and deduplication identity.
impl PartialEq for ResolvedToolOptions {
    fn eq(&self, other: &Self) -> bool {
        self.options == other.options
    }
}

impl Eq for ResolvedToolOptions {}

impl Hash for ResolvedToolOptions {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.options.hash(state);
    }
}

impl ResolvedToolOptions {
    /// Apply the registry options of `backend`, remembering whose they are.
    pub(crate) fn apply_registry(&mut self, options: &ToolVersionOptions, backend: &str) {
        self.registry_backend = Some(backend.to_string());
        self.apply_overrides(options, ToolOptionSource::Registry);
    }

    /// The backend whose registry options these carry, as a name without
    /// inline options.
    pub(crate) fn registry_backend(&self) -> Option<&str> {
        self.registry_backend.as_deref()
    }

    /// Copy every option that did not come from the registry into `target`,
    /// keeping each one's source.
    pub(crate) fn extend_without_registry(&self, target: &mut Self) {
        for source in [
            ToolOptionSource::InstallManifest,
            ToolOptionSource::BackendAlias,
            ToolOptionSource::Config,
            ToolOptionSource::Request,
            ToolOptionSource::InlineBackendArg,
        ] {
            target.apply_overrides(&self.options_from_sources(&[source]), source);
        }
    }

    /// Removes the [`CREDENTIAL_OPT_KEYS`] that are still the ones in `beneath`,
    /// the options as they stood before later layers were applied: its
    /// `headers`, and those inside a table of it (`platforms.<platform>`) that
    /// no later layer replaced. Credentials a later layer set itself are kept.
    pub(crate) fn withhold_credentials_from(&mut self, beneath: &IndexMap<String, toml::Value>) {
        for (key, value) in beneath {
            if self.options.opts.get(key) != Some(value) {
                continue;
            }
            if is_credential_opt(key) {
                self.options.opts.shift_remove(key);
                self.sources.shift_remove(key);
            } else if let Some(value) = self.options.opts.get_mut(key) {
                remove_credential_opts(value);
            }
        }
    }

    /// [`Self::withhold_credentials_from`] `beneath` once any option differs from it, now or
    /// when the options are rendered for another platform.
    pub(crate) fn withhold_credentials_if_changed(&mut self, beneath: Arc<RawBackendOptions>) {
        if self.options.opts != *beneath {
            self.withhold_credentials_from(&beneath);
        }
        self.withheld = Some(beneath);
    }

    /// Go on withholding what `previous` does, whose options these are.
    pub(super) fn keep_withheld(&mut self, previous: &Self) {
        if self.withheld.is_none() {
            self.withheld = previous.withheld.clone();
        }
    }

    pub(super) fn set_platform_options(&mut self, options: Option<Arc<PlatformOptions>>) {
        self.platform_options = options;
    }

    pub(super) fn platform_options(&self) -> Option<&Arc<PlatformOptions>> {
        self.platform_options.as_ref()
    }

    /// Render the options that depend on the platform for `target`.
    pub(super) fn render_for_target(&mut self, target: &PlatformTarget) -> jdx_err::Result<()> {
        if let Some(options) = self.platform_options.clone() {
            options.apply(&mut self.options, target)?;
            if let Some(beneath) = self.withheld.clone() {
                self.withhold_credentials_if_changed(beneath);
            }
        }
        Ok(())
    }

    pub(crate) fn effective(&self) -> &ToolVersionOptions {
        &self.options
    }

    /// The options that go into the cache key of a task that sees the tool, or `None`
    /// when there are none, so a tool without options keys the same as before options
    /// were part of the key.
    ///
    /// Only options mise reads from config and the registry count. Those an install
    /// manifest supplies depend on what this machine installed earlier, and would give
    /// another machine sharing a remote cache a different key for the same config.
    /// [`NON_TASK_RESULT_OPT_KEYS`] and credentials are left out: a rotated token
    /// should not rerun every task.
    pub(crate) fn task_cache_options(&self) -> jdx_err::Result<Option<serde_json::Value>> {
        let options = self.options_from_sources(&[
            ToolOptionSource::Registry,
            ToolOptionSource::BackendAlias,
            ToolOptionSource::Config,
            ToolOptionSource::Request,
            ToolOptionSource::InlineBackendArg,
        ]);
        let mut map = serde_json::Map::new();
        // mise's typed options serialize their defaults (null, `install_env = {}`,
        // `lazy_bins = []`), which mean the option is not set.
        if let serde_json::Value::Object(core) = serde_json::to_value(&options.core)? {
            map.extend(core.into_iter().filter(|(key, value)| {
                !NON_TASK_RESULT_OPT_KEYS.contains(&key.as_str())
                    && !matches!(value, serde_json::Value::Null)
                    && *value != serde_json::json!({})
                    && *value != serde_json::json!([])
            }));
        }
        let left_out = |key: &str| is_credential_opt(key) || is_non_task_result_opt(key);
        for (key, value) in &options.opts {
            if left_out(key) {
                continue;
            }
            let mut value = serde_json::to_value(value)?;
            let emptied = match &mut value {
                serde_json::Value::Object(platforms)
                    if (key == "platforms" || key == "platform") && !platforms.is_empty() =>
                {
                    platforms.retain(|_, platform| !strip_platform(platform, &left_out));
                    platforms.is_empty()
                }
                _ => false,
            };
            if !emptied {
                map.insert(key.clone(), value);
            }
        }
        Ok((!map.is_empty()).then_some(serde_json::Value::Object(map)))
    }

    /// The backend options someone set for the tool, in a config, an alias or the tool's name:
    /// not the registry's defaults, nor what an earlier install on this machine was given.
    pub(crate) fn chosen_options(&self) -> ToolVersionOptions {
        let mut options = self.options.clone();
        options.opts.retain(|key, _| {
            !matches!(
                self.source_for_key(key),
                Some(ToolOptionSource::Registry | ToolOptionSource::InstallManifest)
            )
        });
        options
    }

    pub(crate) fn effective_mut(&mut self) -> &mut ToolVersionOptions {
        &mut self.options
    }

    /// Take the options of `other` that say where and when it wants the tool, or go
    /// without them as it does. The rest say what is installed.
    pub(super) fn copy_eligibility(&mut self, other: &Self) {
        self.options.os.clone_from(&other.options.os);
        self.options.lazy = other.options.lazy;
        self.options.lazy_bins.clone_from(&other.options.lazy_bins);
        for key in ["os", "lazy", "lazy_bins"] {
            match other.source_for_key(key) {
                Some(source) => {
                    self.sources.insert(key.to_string(), source);
                }
                None => {
                    self.sources.shift_remove(key);
                }
            }
        }
    }

    pub(crate) fn into_effective(self) -> ToolVersionOptions {
        self.options
    }

    pub(crate) fn source_for_key(&self, key: &str) -> Option<ToolOptionSource> {
        self.sources.get(key).copied().or_else(|| {
            key.split_once('.')
                .and_then(|(root, _)| self.sources.get(root).copied())
        })
    }

    pub(crate) fn has_key_from_sources(&self, key: &str, sources: &[ToolOptionSource]) -> bool {
        if key == "install_env" {
            return !self.options.install_env.is_empty()
                && self.sources.iter().any(|(source_key, source)| {
                    option_key_matches(source_key, key) && sources.contains(source)
                });
        }
        self.source_for_key(key)
            .is_some_and(|source| sources.contains(&source))
            && self.options.contains_key(key)
    }

    pub(crate) fn has_any_key_from_sources(
        &self,
        keys: &[&str],
        sources: &[ToolOptionSource],
    ) -> bool {
        keys.iter()
            .any(|key| self.has_key_from_sources(key, sources))
    }

    pub(crate) fn options_from_sources(&self, sources: &[ToolOptionSource]) -> ToolVersionOptions {
        let mut options = ToolVersionOptions::default();
        for (key, value) in &self.options.opts {
            if self
                .source_for_key(key)
                .is_some_and(|source| sources.contains(&source))
            {
                options.opts.insert(key.clone(), value.clone());
            }
        }
        if self
            .source_for_key("os")
            .is_some_and(|source| sources.contains(&source))
        {
            options.os.clone_from(&self.options.os);
        }
        if self
            .source_for_key("depends")
            .is_some_and(|source| sources.contains(&source))
        {
            options.depends.clone_from(&self.options.depends);
        }
        for (key, value) in &self.options.install_env {
            if self
                .source_for_key(&format!("install_env.{key}"))
                .is_some_and(|source| sources.contains(&source))
            {
                options.install_env.insert(key.clone(), value.clone());
            }
        }
        if self
            .source_for_key("lazy")
            .is_some_and(|source| sources.contains(&source))
        {
            options.lazy = self.options.lazy;
        }
        if self
            .source_for_key("lazy_bins")
            .is_some_and(|source| sources.contains(&source))
        {
            options.lazy_bins.clone_from(&self.options.lazy_bins);
        }
        if self
            .source_for_key("auto_update")
            .is_some_and(|source| sources.contains(&source))
        {
            options.auto_update.clone_from(&self.options.auto_update);
        }
        options
    }

    pub(crate) fn apply_overrides(
        &mut self,
        options: &ToolVersionOptions,
        source: ToolOptionSource,
    ) {
        self.options.apply_overrides(options);
        for key in options.opts.keys() {
            self.sources.insert(key.clone(), source);
        }
        self.drop_superseded_registry_defaults(options, source);
        if options.os.is_some() {
            self.sources.insert("os".to_string(), source);
        }
        if options.depends.is_some() {
            self.sources.insert("depends".to_string(), source);
        }
        if !options.install_env.is_empty() {
            self.sources.insert("install_env".to_string(), source);
            for key in options.install_env.keys() {
                self.sources.insert(format!("install_env.{key}"), source);
            }
        }
        if options.lazy.is_some() {
            self.sources.insert("lazy".to_string(), source);
        }
        if !options.lazy_bins.is_empty() {
            self.sources.insert("lazy_bins".to_string(), source);
        }
        if options.auto_update.is_some() {
            self.sources.insert("auto_update".to_string(), source);
        }
    }
}

/// Options that choose who may have signed a release. A registry entry's
/// signer options are one policy, so a user's own signer option replaces all
/// of them: packslip rejects `workflow` next to any other, and a registry
/// `identity` beside a user's `workflow` would be rejected the same way.
const SIGNER_OPTION_KEYS: [&str; 5] = [
    "workflow",
    "pubkey",
    "identity",
    "identity_prefix",
    "issuer",
];

/// The registry options that go with its signer: the release list's signer is
/// judged by the bundle signer's issuer, so it cannot outlive the issuer, and
/// the environment is one of the repository whose workflow the signer names.
const REGISTRY_SIGNER_POLICY_KEYS: [&str; 7] = [
    "workflow",
    "pubkey",
    "identity",
    "identity_prefix",
    "issuer",
    "list_identity_prefix",
    "environment",
];

/// Whether `user` sets a signer option, which retires the registry's.
fn sets_signer_option(user: &ToolVersionOptions) -> bool {
    SIGNER_OPTION_KEYS
        .iter()
        .any(|key| user.opts.contains_key(*key))
}

/// Add the registry's install-time defaults beneath the user's options,
/// leaving out the registry's signer options when the user chose their own.
pub(crate) fn fill_registry_defaults(user: &mut ToolVersionOptions, registry: ToolVersionOptions) {
    let user_signer = sets_signer_option(user);
    for (key, value) in registry.opts {
        if user_signer && REGISTRY_SIGNER_POLICY_KEYS.contains(&key.as_str()) {
            continue;
        }
        user.opts.entry(key).or_insert(value);
    }
}

impl ResolvedToolOptions {
    fn drop_superseded_registry_defaults(
        &mut self,
        options: &ToolVersionOptions,
        source: ToolOptionSource,
    ) {
        if source == ToolOptionSource::Registry || !sets_signer_option(options) {
            return;
        }
        for key in REGISTRY_SIGNER_POLICY_KEYS {
            if self.sources.get(key) == Some(&ToolOptionSource::Registry) {
                self.options.opts.shift_remove(key);
                self.sources.shift_remove(key);
            }
        }
    }
}

fn option_key_matches(key: &str, expected: &str) -> bool {
    key == expected
        || key
            .strip_prefix(expected)
            .is_some_and(|suffix| suffix.starts_with('.'))
}

// Implement Hash manually to ensure deterministic hashing across IndexMap
impl std::hash::Hash for ToolOptions {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.os.hash(state);
        self.depends.hash(state);
        self.lazy.hash(state);
        self.lazy_bins.hash(state);

        // Hash install_env in sorted order for deterministic hashing
        let mut install_env_sorted: Vec<_> = self.install_env.iter().collect();
        install_env_sorted.sort_by_key(|(k, _)| *k);
        install_env_sorted.hash(state);

        // Hash opts in sorted order for deterministic hashing
        let mut opts_sorted: Vec<_> = self.opts.iter().collect();
        opts_sorted.sort_by_key(|(k, _)| k.as_str());
        for (k, v) in opts_sorted {
            k.hash(state);
            hash_toml_value(v, state);
        }
    }
}

fn hash_toml_value<H: std::hash::Hasher>(v: &toml::Value, state: &mut H) {
    use std::hash::Hash;
    match v {
        toml::Value::Table(t) => {
            let mut sorted: Vec<_> = t.iter().collect();
            sorted.sort_by_key(|(k, _)| k.as_str());
            for (k, v) in sorted {
                k.hash(state);
                hash_toml_value(v, state);
            }
        }
        toml::Value::Array(arr) => {
            for v in arr {
                hash_toml_value(v, state);
            }
        }
        _ => v.to_string().hash(state),
    }
}

impl ToolOptions {
    pub(crate) fn backend_options(&self) -> &RawBackendOptions {
        &self.opts
    }

    pub(crate) fn into_backend_options(self) -> RawBackendOptions {
        self.opts
    }

    /// These options as plain text. Config load escapes the template syntax in what a template
    /// substituted into an option (`{{ "{{" }}` for `{{`), so that a backend that renders the
    /// option again reads it as text. Code that uses an option as written and never renders it,
    /// such as a file name, `rename_exe` or an argument, reads it from this copy, which has
    /// those escapes undone; code that renders an option keeps reading the escaped value.
    pub(crate) fn literal(&self) -> Self {
        fn unescape(value: &mut toml::Value) {
            match value {
                toml::Value::String(s) => {
                    if let std::borrow::Cow::Owned(literal) =
                        crate::tera::unescape_template_syntax(s)
                    {
                        *s = literal;
                    }
                }
                toml::Value::Array(values) => values.iter_mut().for_each(unescape),
                toml::Value::Table(table) => table.iter_mut().for_each(|(_, v)| unescape(v)),
                _ => {}
            }
        }
        let mut literal = self.clone();
        literal.opts.values_mut().for_each(unescape);
        literal
    }

    pub fn is_empty(&self) -> bool {
        self.os.as_ref().is_none_or(|os| os.is_empty())
            && self.depends.as_ref().is_none_or(|d| d.is_empty())
            && self.install_env.is_empty()
            && self.lazy.is_none()
            && self.lazy_bins.is_empty()
            && self.auto_update.is_none()
            && self.opts.is_empty()
    }

    /// Get a string value for a key. Returns the str for String values,
    /// or None for non-string values.
    pub(crate) fn get(&self, key: &str) -> Option<&str> {
        if key == "auto_update" {
            return self.auto_update.as_deref();
        }
        self.opts.get(key).and_then(|v| v.as_str())
    }

    /// False when the tool sets `bump = false`, which keeps it out of `--bump`.
    pub fn bump_enabled(&self) -> bool {
        self.opts
            .get("bump")
            .is_none_or(|v| crate::backend::options::bool_value_or_default("bump", v, true))
    }

    /// False when the tool sets `skills = false`, for this platform or for the
    /// whole tool, which keeps the skills it ships out of `mise skills sync`
    /// and `mise skills ls`.
    pub fn skills_enabled(&self) -> bool {
        use crate::backend::options::{BackendOptions, bool_value_or_default};
        use crate::backend::platform_target::PlatformTarget;
        BackendOptions::new(self)
            .platform_value_for_target("skills", &PlatformTarget::from_current())
            .is_none_or(|v| bool_value_or_default("skills", v, true))
    }

    /// The commands the tool's `exclude_bins` option names, which get no shim: a list, or a
    /// comma-separated string. It has no per-platform form, since a name the tool does not
    /// have on a platform excludes nothing there.
    pub(crate) fn exclude_bins(&self) -> BTreeSet<String> {
        if !self.opts.contains_key("exclude_bins") {
            return BTreeSet::new();
        }
        let options = self.literal();
        let names: Vec<&str> = match options.opts.get("exclude_bins") {
            Some(toml::Value::String(names)) => names.split(',').collect(),
            Some(toml::Value::Array(names)) => names.iter().filter_map(|v| v.as_str()).collect(),
            _ => vec![],
        };
        names
            .into_iter()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Whether the tool asks for shims that start its global version without running mise.
    pub(crate) fn static_shim(&self) -> bool {
        self.opts.get("shim").and_then(|value| value.as_str()) == Some("static")
    }

    pub fn minimum_release_age(&self) -> Option<&str> {
        if let Some(value) = self.get("minimum_release_age") {
            return Some(value);
        }
        if let Some(value) = self.get("install_before") {
            deprecated_at!(
                "2026.10.0",
                "2027.10.0",
                "tool_option.install_before",
                "`install_before` tool option is deprecated. Use `minimum_release_age` instead."
            );
            return Some(value);
        }
        None
    }

    pub fn postinstall(&self) -> Option<(&str, bool)> {
        match self.opts.get("postinstall")? {
            toml::Value::String(script) => Some((script, false)),
            toml::Value::Table(table) => Some((
                table.get("run")?.as_str()?,
                table.get("when").and_then(toml::Value::as_str) == Some("always"),
            )),
            _ => None,
        }
    }

    pub(crate) fn preuninstall(&self) -> Option<&str> {
        self.opts.get("preuninstall")?.as_str()
    }

    pub(crate) fn postuninstall(&self) -> Option<&str> {
        self.opts.get("postuninstall")?.as_str()
    }

    /// Get a scalar value for a key as an owned string.
    pub(crate) fn get_string(&self, key: &str) -> Option<String> {
        self.opts.get(key).and_then(scalar_value_to_string)
    }

    /// Convert opts to string values, extracting inner strings from
    /// `toml::Value::String` and calling `to_string()` on other types.
    pub(crate) fn opts_as_strings(&self) -> IndexMap<String, String> {
        self.opts
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    match v {
                        toml::Value::String(s) => s.clone(),
                        _ => v.to_string(),
                    },
                )
            })
            .collect()
    }

    pub(crate) fn apply_overrides(&mut self, overrides: &ToolVersionOptions) {
        for (key, value) in &overrides.opts {
            self.opts.insert(key.clone(), value.clone());
        }
        for (key, value) in &overrides.install_env {
            self.install_env.insert(key.clone(), value.clone());
        }
        if overrides.os.is_some() {
            self.os = overrides.os.clone();
        }
        if overrides.depends.is_some() {
            self.depends = overrides.depends.clone();
        }
        if overrides.lazy.is_some() {
            self.lazy = overrides.lazy;
        }
        if !overrides.lazy_bins.is_empty() {
            self.lazy_bins.clone_from(&overrides.lazy_bins);
        }
        if overrides.auto_update.is_some() {
            self.auto_update.clone_from(&overrides.auto_update);
        }
    }

    /// Whether [`Self::insert_option`] parses `key` into one of the typed core options (`os`,
    /// `depends`, `install_env`, `lazy`, `lazy_bins`, `auto_update`). mise reads those as plain
    /// text, and no backend renders them again.
    pub(crate) fn is_typed_core_option(key: &str) -> bool {
        matches!(
            key,
            "os" | "depends" | "install_env" | "lazy" | "lazy_bins" | "auto_update"
        ) || key.starts_with("install_env.")
    }

    pub fn insert_option(&mut self, key: String, value: toml::Value) -> Result<(), String> {
        if self.insert_core_option(&key, &value)? {
            return Ok(());
        }
        let value = normalize_backend_option_value(&key, value);
        self.opts.insert(key, value);
        Ok(())
    }

    /// Returns true for keys owned by mise's option parser. A few install-time
    /// scalar keys are still stored in raw opts after validation because
    /// downstream install code reads them from that map.
    fn insert_core_option(&mut self, key: &str, value: &toml::Value) -> Result<bool, String> {
        match key {
            "os" => {
                self.os = Some(parse_string_or_array(value, "os")?);
                Ok(true)
            }
            "depends" => {
                self.depends = Some(parse_string_or_array(value, "depends")?);
                Ok(true)
            }
            "install_env" => {
                let env = value
                    .as_table()
                    .ok_or_else(|| "install_env must be a table".to_string())?;
                for (key, value) in env {
                    self.install_env
                        .insert(key.clone(), EnvValue::try_from(value)?);
                }
                Ok(true)
            }
            "lazy" => {
                self.lazy = Some(
                    value
                        .as_bool()
                        .ok_or_else(|| "lazy must be a boolean".to_string())?,
                );
                Ok(true)
            }
            "lazy_bins" => {
                self.lazy_bins = parse_string_or_array(value, "lazy_bins")?;
                if self
                    .lazy_bins
                    .iter()
                    .any(|bin| bin.is_empty() || bin.contains(['/', '\\']))
                {
                    return Err("lazy_bins must contain command names, not paths".to_string());
                }
                Ok(true)
            }
            "exclude_bins" => {
                if parse_string_or_array(value, "exclude_bins")?
                    .iter()
                    .any(|bin| bin.contains(['/', '\\']))
                {
                    return Err("exclude_bins must contain command names, not paths".to_string());
                }
                self.opts.insert(key.to_string(), value.clone());
                Ok(true)
            }
            "shim" => {
                if value.as_str() != Some("static") {
                    return Err("shim must be \"static\"".to_string());
                }
                self.opts.insert(key.to_string(), value.clone());
                Ok(true)
            }
            "auto_update" => {
                let value = match value {
                    toml::Value::Boolean(enabled) => enabled.to_string(),
                    toml::Value::String(value) => value.clone(),
                    _ => return Err(AUTO_UPDATE_ERROR.to_string()),
                };
                crate::tool_update::parse_auto_update(&value)
                    .map_err(|_| AUTO_UPDATE_ERROR.to_string())?;
                self.auto_update = Some(value);
                Ok(true)
            }
            "postinstall" => {
                match value {
                    toml::Value::String(_) => {}
                    toml::Value::Table(table) => {
                        if !table.get("run").is_some_and(|v| v.is_str()) {
                            return Err("postinstall.run must be a string".to_string());
                        }
                        if table.keys().any(|key| key != "run" && key != "when") {
                            return Err("postinstall supports only run and when".to_string());
                        }
                        if let Some(when) = table.get("when")
                            && !matches!(when.as_str(), Some("install" | "always"))
                        {
                            return Err("postinstall.when must be install or always".to_string());
                        }
                    }
                    _ => return Err("postinstall must be a string or table".to_string()),
                }
                self.opts.insert(key.to_string(), value.clone());
                Ok(true)
            }
            "preuninstall" | "postuninstall" => {
                if !value.is_str() {
                    return Err(format!("{key} must be a string"));
                }
                self.opts.insert(key.to_string(), value.clone());
                Ok(true)
            }
            "minimum_release_age" | "install_before" => {
                self.opts.insert(
                    key.to_string(),
                    toml::Value::String(scalar_value_to_string(value).ok_or_else(|| {
                        format!("{key} must be a string, integer, boolean, float, or datetime")
                    })?),
                );
                Ok(true)
            }
            _ => {
                if let Some(env_key) = key.strip_prefix("install_env.") {
                    self.install_env.insert(
                        env_key.to_string(),
                        EnvValue::try_from(value)
                            .map_err(|_| format!("{key} must be a string, integer, or boolean"))?,
                    );
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        }
    }

    pub fn contains_key(&self, key: &str) -> bool {
        if self.opts.contains_key(key) {
            return true;
        }
        if key == "os" {
            return self.os.is_some();
        }
        if key == "depends" {
            return self.depends.is_some();
        }
        if key == "install_env" {
            return !self.install_env.is_empty();
        }
        if key == "lazy" {
            return self.lazy.is_some();
        }
        if key == "lazy_bins" {
            return !self.lazy_bins.is_empty();
        }
        if key == "auto_update" {
            return self.auto_update.is_some();
        }
        if let Some(env_key) = key.strip_prefix("install_env.") {
            return self.install_env.contains_key(env_key);
        }

        // Check if it's a nested key that exists
        self.get_nested_value_exists(key)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&String, &toml::Value)> {
        self.opts.iter()
    }

    // Check if a nested value exists without returning a reference
    fn get_nested_value_exists(&self, key: &str) -> bool {
        // Split the key by dots to navigate nested structure
        let parts: Vec<&str> = key.split('.').collect();
        if parts.len() < 2 {
            return false;
        }

        let root_key = parts[0];
        let nested_path = &parts[1..];

        if let Some(value) = self.opts.get(root_key) {
            return Self::value_exists_at_path(value, nested_path);
        }

        false
    }

    fn value_exists_at_path(value: &toml::Value, path: &[&str]) -> bool {
        if path.is_empty() {
            return matches!(value, toml::Value::String(_));
        }

        match value {
            toml::Value::Table(table) => {
                if let Some(next_value) = table.get(path[0]) {
                    Self::value_exists_at_path(next_value, &path[1..])
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// Get nested values as owned Strings by navigating the toml::Value tree.
    pub(crate) fn get_nested_string(&self, key: &str) -> Option<String> {
        let parts: Vec<&str> = key.split('.').collect();
        if parts.len() < 2 {
            return None;
        }

        let root_key = parts[0];
        let nested_path = &parts[1..];

        if let Some(value) = self.opts.get(root_key) {
            return Self::get_string_at_path(value, nested_path);
        }

        None
    }

    fn get_string_at_path(value: &toml::Value, path: &[&str]) -> Option<String> {
        if path.is_empty() {
            return scalar_value_to_string(value);
        }

        match value {
            toml::Value::Table(table) => {
                if let Some(next_value) = table.get(path[0]) {
                    Self::get_string_at_path(next_value, &path[1..])
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

fn parse_string_or_array(value: &toml::Value, key: &str) -> Result<Vec<String>, String> {
    match value {
        toml::Value::String(s) => Ok(vec![s.clone()]),
        toml::Value::Array(values) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{key} array must contain only strings"))
            })
            .collect(),
        _ => Err(format!("{key} must be a string or array")),
    }
}

fn normalize_backend_option_value(key: &str, value: toml::Value) -> toml::Value {
    if preserves_backend_option_type(key) {
        return value;
    }
    match value {
        toml::Value::Table(_) | toml::Value::Array(_) | toml::Value::String(_) => value,
        _ => toml::Value::String(value.to_string().trim_matches('"').to_string()),
    }
}

fn preserves_backend_option_type(key: &str) -> bool {
    matches!(key, "allow_builds" | "mr_boxington")
}

/// `pub(crate)` so callers that only want to know whether a value would resolve can ask the same
/// question the lookup answers, instead of keeping a second copy of the rule that can drift from
/// this one.
pub fn scalar_value_to_string(value: &toml::Value) -> Option<String> {
    match value {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Integer(i) => Some(i.to_string()),
        toml::Value::Boolean(b) => Some(b.to_string()),
        toml::Value::Float(f) => Some(f.to_string()),
        toml::Value::Datetime(d) => Some(d.to_string()),
        _ => None,
    }
}

pub fn parse_tool_options(s: &str) -> ToolVersionOptions {
    // Keep this legacy entry point forgiving: callers use it for registry/cache
    // paths where dropping every backend option because one core key is malformed
    // is worse than skipping only the invalid key.
    if let Some(options) = parse_as_toml_lenient(s) {
        return options;
    }
    parse_tool_options_manual_lenient(s)
}

pub fn try_parse_tool_options(s: &str) -> Result<ToolVersionOptions, String> {
    // Try TOML parsing first (handles nested structures like platforms={...} correctly)
    if let Some(result) = try_parse_as_toml(s) {
        return result;
    }
    // Fall back to manual parsing for legacy formats with unquoted values
    parse_tool_options_manual(s)
}

/// Parse `key = value` pairs written on the command line or inside `tool[...]` as TOML,
/// keeping what a float literal was spelled as.
///
/// Unquoted option text is a string, but `3.10` is also a valid TOML float, which would come
/// back as `3.1` and turn a `python=3.10` request into Python 3.1. Floats are therefore
/// replaced by their literal text before conversion; integers, booleans, dates, arrays and
/// tables keep their TOML types.
pub fn parse_toml_keeping_float_spelling(toml_str: &str) -> Option<toml::Table> {
    let mut doc: toml_edit::DocumentMut = toml_str.parse().ok()?;
    stringify_floats_in_table(doc.as_table_mut());
    toml::from_str(&doc.to_string()).ok()
}

fn stringify_floats_in_table(table: &mut toml_edit::Table) {
    for (_, item) in table.iter_mut() {
        match item {
            toml_edit::Item::Value(value) => stringify_floats(value),
            toml_edit::Item::Table(table) => stringify_floats_in_table(table),
            toml_edit::Item::ArrayOfTables(tables) => {
                tables.iter_mut().for_each(stringify_floats_in_table)
            }
            toml_edit::Item::None => {}
        }
    }
}

fn stringify_floats(value: &mut toml_edit::Value) {
    match value {
        toml_edit::Value::Float(float) => {
            let spelled = float.display_repr().trim().to_string();
            *value = toml_edit::Value::from(spelled);
        }
        toml_edit::Value::Array(array) => array.iter_mut().for_each(stringify_floats),
        toml_edit::Value::InlineTable(table) => table
            .iter_mut()
            .for_each(|(_, value)| stringify_floats(value)),
        _ => {}
    }
}

fn parse_inline_options_table(s: &str) -> Option<toml::Table> {
    let mut outer = parse_toml_keeping_float_spelling(&format!("_x_ = {{ {s} }}"))?;
    match outer.remove("_x_")? {
        toml::Value::Table(table) => Some(table),
        _ => None,
    }
}

/// Try parsing an options string as a TOML inline table.
/// Returns `Some(opts)` if the string is valid TOML, `None` otherwise.
fn try_parse_as_toml(s: &str) -> Option<Result<ToolVersionOptions, String>> {
    let table = parse_inline_options_table(s)?;
    let mut tvo = ToolVersionOptions::default();
    for (k, v) in table {
        if let Err(err) = tvo.insert_option(k.clone(), v.clone()) {
            return Some(Err(err));
        }
    }
    Some(Ok(tvo))
}

fn parse_as_toml_lenient(s: &str) -> Option<ToolVersionOptions> {
    let table = parse_inline_options_table(s)?;
    let mut tvo = ToolVersionOptions::default();
    for (key, value) in table {
        insert_option_lenient(&mut tvo, key.clone(), value.clone());
    }
    Some(tvo)
}

/// Legacy manual parser for option strings with unquoted values (e.g. `exe=rg,match=musl`).
/// Splits by commas, but segments without `=` are appended to the previous key's value.
fn parse_tool_options_manual(s: &str) -> Result<ToolVersionOptions, String> {
    let raw = parse_manual_tool_options_raw(s);
    let mut tvo = ToolVersionOptions::default();
    for (key, value) in raw {
        tvo.insert_option(key, value)?;
    }
    Ok(tvo)
}

fn parse_tool_options_manual_lenient(s: &str) -> ToolVersionOptions {
    let raw = parse_manual_tool_options_raw(s);
    let mut tvo = ToolVersionOptions::default();
    for (key, value) in raw {
        insert_option_lenient(&mut tvo, key, value);
    }
    tvo
}

fn parse_manual_tool_options_raw(s: &str) -> IndexMap<String, toml::Value> {
    let mut raw = IndexMap::new();
    let mut current_key: Option<String> = None;
    for opt in split_tool_option_segments(s) {
        if let Some((k, v)) = opt.split_once('=') {
            if !k.trim().is_empty() {
                let key = k.trim().to_string();
                raw.insert(key.clone(), parse_tool_option_value(&key, v));
                current_key = Some(key);
            }
        } else if !opt.is_empty() {
            // No '=' found, append to the previous value or create a new key
            if let Some(key) = &current_key
                && let Some(existing_value) = raw.get_mut(key)
                && let toml::Value::String(s) = existing_value
            {
                s.push(',');
                s.push_str(&opt);
            }
        }
    }

    raw
}

fn insert_option_lenient(options: &mut ToolVersionOptions, key: String, value: toml::Value) {
    if let Err(err) = options.insert_option(key, value) {
        warn!("{err}");
    }
}

fn split_tool_option_segments(s: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_double_quotes = false;
    let mut in_single_quotes = false;
    let mut escaped = false;

    for ch in s.chars() {
        match ch {
            '"' if !escaped && !in_single_quotes => in_double_quotes = !in_double_quotes,
            '\'' if !in_double_quotes => in_single_quotes = !in_single_quotes,
            ',' if !in_double_quotes && !in_single_quotes => {
                segments.push(std::mem::take(&mut current));
                escaped = false;
                continue;
            }
            _ => {}
        }

        current.push(ch);
        escaped = in_double_quotes && ch == '\\' && !escaped;
    }

    segments.push(current);
    segments
}

fn parse_tool_option_value(key: &str, raw: &str) -> toml::Value {
    let trimmed = raw.trim();

    let quoted = ((trimmed.starts_with('"') && trimmed.ends_with('"'))
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
        && trimmed.len() >= 2;
    if (quoted || key == "install_env" || key.starts_with("install_env."))
        && let Some(parsed) = parse_toml_keeping_float_spelling(&format!("_x_ = {trimmed}"))
            .and_then(|mut table| table.remove("_x_"))
    {
        return parsed;
    }

    toml::Value::String(raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use test_log::test;

    #[test]
    fn exclude_bins_reads_lists_and_strings_as_literal_text() {
        let names = |text: &str| {
            let options: ToolVersionOptions = toml::from_str(text).unwrap();
            options.exclude_bins().into_iter().collect::<Vec<_>>()
        };
        assert!(names("").is_empty());
        assert_eq!(names("exclude_bins = [\"b\", \"a\"]"), ["a", "b"]);
        assert_eq!(names("exclude_bins = \"a, b,\""), ["a", "b"]);
        let escaped = crate::tera::escape_template_syntax("tool{");
        assert_eq!(names(&format!("exclude_bins = ['{escaped}']")), ["tool{"]);
    }

    #[test]
    fn exclude_bins_rejects_paths_and_non_strings() {
        let insert = |value: toml::Value| {
            ToolVersionOptions::default().insert_option("exclude_bins".to_string(), value)
        };
        assert!(insert("node,npm".into()).is_ok());
        assert!(insert("bin/node".into()).is_err());
        assert!(insert(true.into()).is_err());
        assert!(insert(toml::Value::Array(vec![1.into()])).is_err());
    }

    #[test]
    fn skills_option_reads_this_platform_first() {
        let platform = crate::backend::platform_target::PlatformTarget::from_current();
        let key = format!("{}-{}", platform.os_name(), platform.arch_name());
        let parse = |text: &str| -> ToolVersionOptions { toml::from_str(text).unwrap() };
        assert!(parse("").skills_enabled());
        assert!(!parse("skills = false").skills_enabled());
        assert!(!parse("skills = \"false\"").skills_enabled());
        assert!(!parse(&format!("[platforms.{key}]\nskills = false")).skills_enabled());
        assert!(
            parse(&format!("skills = false\n[platforms.{key}]\nskills = true")).skills_enabled()
        );
        assert!(parse("[platforms.other-arch]\nskills = false").skills_enabled());
    }

    #[test]
    fn printed_tool_options_hide_credentials() {
        let options: ToolVersionOptions = toml::from_str(
            r#"
            source = "https://tok3n@gems.example.com/acme"
            bin_path = "bin"
            strip_components = 1
            install_env = { PIP_INDEX_URL = "https://user:tok3n@pypi.example.com/simple", JOBS = 4, NPM_TOKEN = "tok3n" }
            api_token = "tok3n"
            headers = { Authorization = "Bearer tok3n" }
            headers_forward = { Authorization = ["cdn.example.com"] }
            platforms_macos_arm64_headers = { X-Api-Key = "tok3n" }

            [platforms.linux-x64]
            url = "https://user:tok3n@dl.example.com/tool.tar.gz"
            headers = { X-Api-Key = "tok3n" }
            "#,
        )
        .unwrap();
        let expected: ToolVersionOptions = toml::from_str(
            r#"
            source = "https://[redacted]@gems.example.com/acme"
            bin_path = "bin"
            strip_components = 1
            install_env = { PIP_INDEX_URL = "https://[redacted]@pypi.example.com/simple", JOBS = 4, NPM_TOKEN = "[redacted]" }
            api_token = "[redacted]"
            headers = { Authorization = "[redacted]" }
            headers_forward = { Authorization = ["cdn.example.com"] }
            platforms_macos_arm64_headers = { X-Api-Key = "[redacted]" }

            [platforms.linux-x64]
            url = "https://[redacted]@dl.example.com/tool.tar.gz"
            headers = { X-Api-Key = "[redacted]" }
            "#,
        )
        .unwrap();
        let redact = |s: &str| mise_util::redactions::redact_url_userinfo_in_arg(s).into_owned();
        assert_eq!(redact_tool_options(options, &redact), expected);
    }

    #[test]
    fn literal_options_undo_the_escapes_of_substituted_text() {
        // what config load stores when a template substituted `tool{` and `a{{b`
        let escaped = |text: &str| crate::tera::escape_template_syntax(text);
        let options: ToolVersionOptions = toml::from_str(&format!(
            r#"
            rename_exe = '{rename}'
            filter_bins = ['{bin}', 'plain']
            url = 'https://example.com/{bin}/tool-{{{{ version }}}}'

            [platforms.linux-x64]
            rename_exe = '{rename}'
            "#,
            rename = escaped("tool{"),
            bin = escaped("a{{b"),
        ))
        .unwrap();
        let literal = options.literal();
        assert_eq!(literal.get("rename_exe"), Some("tool{"));
        assert_eq!(
            literal.get_nested_string("platforms.linux-x64.rename_exe"),
            Some("tool{".to_string())
        );
        assert_eq!(
            literal.opts.get("filter_bins"),
            Some(&toml::Value::Array(vec![s("a{{b"), s("plain")]))
        );
        // template code the user wrote is not an escape, and stays as it is
        assert_eq!(
            literal.get("url"),
            Some("https://example.com/a{{b/tool-{{ version }}")
        );
        // the stored options keep the escaped text, for a backend that renders them
        assert_eq!(options.get("rename_exe"), Some(r#"tool{{ "{" }}"#));
    }

    /// The keys `is_typed_core_option` names are those `insert_option` keeps out of the backend
    /// options, so a template render that escapes backend options leaves them alone.
    #[test]
    fn typed_core_options_are_the_ones_kept_out_of_backend_options() {
        let typed = [
            ("os", s("linux")),
            ("depends", s("node")),
            ("install_env", toml::Value::Table(toml::map::Map::new())),
            ("install_env.FOO", s("x")),
            ("lazy", toml::Value::Boolean(true)),
            ("lazy_bins", s("helper")),
            ("auto_update", toml::Value::Boolean(true)),
        ];
        for (key, value) in typed {
            assert!(ToolVersionOptions::is_typed_core_option(key), "{key}");
            let mut options = ToolVersionOptions::default();
            options.insert_option(key.to_string(), value).unwrap();
            assert!(options.opts.is_empty(), "{key}");
        }
        // core options stored with the backend options, and backend options, are not typed
        for key in [
            "postinstall",
            "minimum_release_age",
            "install_before",
            "url",
        ] {
            assert!(!ToolVersionOptions::is_typed_core_option(key), "{key}");
        }
    }

    #[test]
    fn task_cache_options_keep_what_can_change_a_task_result() {
        let config: ToolVersionOptions = toml::from_str(
            r#"
            postinstall = "echo installed"
            uvx_args = "--with ruff"
            minimum_release_age = "7d"
            bump = false
            headers = { Authorization = "Bearer tok3n" }
            [platforms.linux-x64]
            url = "https://dl.example.com/tool-linux.tar.gz"
            headers = { Authorization = "Bearer tok3n" }
            "#,
        )
        .unwrap();
        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(&config, ToolOptionSource::Config);
        let manifest: ToolVersionOptions = toml::from_str(r#"pipx_args = "--old""#).unwrap();
        resolved.apply_overrides(&manifest, ToolOptionSource::InstallManifest);

        let options = resolved.task_cache_options().unwrap().unwrap();
        assert_eq!(
            options,
            serde_json::json!({
                "postinstall": "echo installed",
                "uvx_args": "--with ruff",
                "platforms": {
                    "linux-x64": { "url": "https://dl.example.com/tool-linux.tar.gz" }
                },
            })
        );
    }

    #[test]
    fn task_cache_options_are_none_without_options_that_count() {
        assert_eq!(
            ResolvedToolOptions::default().task_cache_options().unwrap(),
            None
        );
        let config: ToolVersionOptions = toml::from_str(
            r#"
            os = ["linux"]
            prerelease = true
            version_order = "semver"
            "#,
        )
        .unwrap();
        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(&config, ToolOptionSource::Config);
        assert_eq!(resolved.task_cache_options().unwrap(), None);
    }

    #[test]
    fn task_cache_options_ignore_platform_only_credentials() {
        let options = |toml: &str| {
            let config: ToolVersionOptions = toml::from_str(toml).unwrap();
            let mut resolved = ResolvedToolOptions::default();
            resolved.apply_overrides(&config, ToolOptionSource::Config);
            resolved.task_cache_options().unwrap()
        };
        let url = r#"url = "https://dl.example.com/tool.tar.gz""#;
        assert_eq!(
            options(&format!(
                "{url}\n[platforms.linux-x64]\nheaders = {{ Authorization = \"Bearer tok3n\" }}"
            )),
            options(url)
        );
        assert_eq!(
            options("[platforms.linux-x64]\nheaders = { Authorization = \"Bearer tok3n\" }"),
            None
        );
    }

    #[test]
    fn task_cache_options_keep_options_written_empty() {
        let options = |toml: &str| {
            let config: ToolVersionOptions = toml::from_str(toml).unwrap();
            let mut resolved = ResolvedToolOptions::default();
            resolved.apply_overrides(&config, ToolOptionSource::Config);
            resolved.task_cache_options().unwrap()
        };
        let base = r#"rename_exe = { old = "new" }"#;
        assert_ne!(
            options(&format!("{base}\n[platforms.linux-x64]\nrename_exe = {{}}")),
            options(base)
        );
        assert_eq!(
            options("[platforms.linux-x64]\nrename_exe = {}"),
            Some(serde_json::json!({ "platforms": { "linux-x64": { "rename_exe": {} } } }))
        );
    }

    #[test]
    fn task_cache_options_keep_data_keys_named_like_credentials() {
        let options = |toml: &str| {
            let config: ToolVersionOptions = toml::from_str(toml).unwrap();
            let mut resolved = ResolvedToolOptions::default();
            resolved.apply_overrides(&config, ToolOptionSource::Config);
            resolved.task_cache_options().unwrap()
        };
        assert_ne!(
            options("[platforms.linux-x64]\nrename_exe = { headers = \"foo\" }"),
            options("[platforms.linux-x64]\nrename_exe = { headers = \"bar\" }")
        );
        assert_ne!(
            options("rename_exe = { headers = \"foo\" }"),
            options("rename_exe = { headers = \"bar\" }")
        );
    }

    #[test]
    fn task_cache_options_ignore_platform_forms_of_left_out_keys() {
        let options = |toml: &str| {
            let config: ToolVersionOptions = toml::from_str(toml).unwrap();
            let mut resolved = ResolvedToolOptions::default();
            resolved.apply_overrides(&config, ToolOptionSource::Config);
            resolved.task_cache_options().unwrap()
        };
        assert_eq!(
            options(
                r#"
                platforms_linux_x64_minimum_release_age = "7d"
                [platforms.linux-x64]
                bump = false
                prerelease = true
                "#
            ),
            None
        );
        assert_eq!(
            options(
                r#"
                [platforms.linux-x64]
                url = "https://dl.example.com/tool-linux.tar.gz"
                skills = false
                "#
            ),
            options(
                r#"
                [platforms.linux-x64]
                url = "https://dl.example.com/tool-linux.tar.gz"
                "#
            )
        );
    }

    #[test]
    fn withheld_credentials_are_those_of_the_layer_beneath() {
        let alias: ToolVersionOptions = toml::from_str(
            r#"
            url = "https://dl.example.com/tool-{{ version }}.tar.gz"
            headers = { X-Api-Key = "tok3n" }
            headers_forward = { X-Api-Key = ["cdn.example.com"] }
            platforms_macos_arm64_headers = { X-Api-Key = "tok3n" }
            platforms_macos_x64_headers = { X-Api-Key = "tok3n" }

            [platforms.linux-x64]
            url = "https://dl.example.com/tool-linux.tar.gz"
            headers = { X-Api-Key = "tok3n" }
            "#,
        )
        .unwrap();
        let entry: ToolVersionOptions = toml::from_str(
            r#"
            version_list_url = "https://project.example.com/versions"
            platforms_macos_x64_headers = { Accept = "text/plain" }
            "#,
        )
        .unwrap();
        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(&alias, ToolOptionSource::BackendAlias);
        let beneath = resolved.effective().opts.clone();
        resolved.apply_overrides(&entry, ToolOptionSource::Request);
        resolved.withhold_credentials_from(&beneath);

        let expected: ToolVersionOptions = toml::from_str(
            r#"
            url = "https://dl.example.com/tool-{{ version }}.tar.gz"
            platforms_macos_x64_headers = { Accept = "text/plain" }
            version_list_url = "https://project.example.com/versions"

            [platforms.linux-x64]
            url = "https://dl.example.com/tool-linux.tar.gz"
            "#,
        )
        .unwrap();
        assert_eq!(resolved.effective(), &expected);
        assert_eq!(resolved.source_for_key("headers"), None);
        assert_eq!(
            resolved.source_for_key("platforms_macos_x64_headers"),
            Some(ToolOptionSource::Request)
        );
    }

    fn s(v: &str) -> toml::Value {
        toml::Value::String(v.to_string())
    }

    fn opts(pairs: &[(&str, &str)]) -> ToolVersionOptions {
        ToolVersionOptions {
            opts: pairs.iter().map(|(k, v)| (k.to_string(), s(v))).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn user_signer_option_drops_registry_workflow() {
        for key in ["pubkey", "identity", "identity_prefix", "issuer"] {
            let mut resolved = ResolvedToolOptions::default();
            resolved.apply_overrides(
                &opts(&[("workflow", "release.yaml")]),
                ToolOptionSource::Registry,
            );
            resolved.apply_overrides(&opts(&[(key, "x")]), ToolOptionSource::Config);
            assert!(!resolved.effective().contains_key("workflow"), "{key}");
            assert!(resolved.effective().contains_key(key), "{key}");
        }
    }

    #[test]
    fn user_workflow_drops_registry_identity_and_issuer() {
        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(
            &opts(&[("identity", "i"), ("issuer", "x")]),
            ToolOptionSource::Registry,
        );
        resolved.apply_overrides(
            &opts(&[("workflow", "release.yml")]),
            ToolOptionSource::Config,
        );
        assert_eq!(
            resolved.effective().opts.keys().collect::<Vec<_>>(),
            vec!["workflow"]
        );
    }

    #[test]
    fn fill_registry_defaults_yields_to_a_user_signer() {
        let registry = || opts(&[("workflow", "release.yml"), ("variant", "musl")]);
        let mut user = opts(&[("pubkey", "k")]);
        fill_registry_defaults(&mut user, registry());
        assert_eq!(
            user.opts.keys().collect::<Vec<_>>(),
            vec!["pubkey", "variant"]
        );
        let mut user = opts(&[("variant", "gnu")]);
        fill_registry_defaults(&mut user, registry());
        assert_eq!(
            user.opts.keys().collect::<Vec<_>>(),
            vec!["variant", "workflow"]
        );
    }

    #[test]
    fn user_signer_drops_the_registry_release_list_signer_too() {
        let registry = || {
            opts(&[
                ("issuer", "x"),
                ("identity_prefix", "p"),
                ("list_identity_prefix", "l"),
            ])
        };
        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(&registry(), ToolOptionSource::Registry);
        resolved.apply_overrides(&opts(&[("identity", "mine")]), ToolOptionSource::Config);
        assert_eq!(
            resolved.effective().opts.keys().collect::<Vec<_>>(),
            vec!["identity"]
        );
        let mut user = opts(&[("identity", "mine")]);
        fill_registry_defaults(&mut user, registry());
        assert_eq!(user.opts.keys().collect::<Vec<_>>(), vec!["identity"]);
        // A user's own release-list signer does not retire the bundle signer.
        let mut user = opts(&[("list_identity_prefix", "mine")]);
        fill_registry_defaults(&mut user, registry());
        assert_eq!(
            user.opts.keys().collect::<Vec<_>>(),
            vec!["list_identity_prefix", "issuer", "identity_prefix"]
        );
    }

    #[test]
    fn user_signer_drops_the_registry_environment_too() {
        let registry = || opts(&[("workflow", "release.yml"), ("environment", "release")]);
        for (key, value) in [("identity", "mine"), ("workflow", "mine.yml")] {
            let mut resolved = ResolvedToolOptions::default();
            resolved.apply_overrides(&registry(), ToolOptionSource::Registry);
            resolved.apply_overrides(&opts(&[(key, value)]), ToolOptionSource::Config);
            assert_eq!(
                resolved.effective().opts.keys().collect::<Vec<_>>(),
                vec![key]
            );
            let mut user = opts(&[(key, value)]);
            fill_registry_defaults(&mut user, registry());
            assert_eq!(user.opts.keys().collect::<Vec<_>>(), vec![key]);
        }
        // A user's own environment leaves the registry's workflow in place.
        let mut user = opts(&[("environment", "production")]);
        fill_registry_defaults(&mut user, registry());
        assert_eq!(user.get("environment"), Some("production"));
        assert_eq!(user.get("workflow"), Some("release.yml"));
    }

    #[test]
    fn registry_options_remember_the_backend_that_supplied_them() {
        let mut resolved = ResolvedToolOptions::default();
        assert_eq!(resolved.registry_backend(), None);
        resolved.apply_registry(&opts(&[("workflow", "x")]), "packslip:github.com/o/r");
        assert_eq!(resolved.registry_backend(), Some("packslip:github.com/o/r"));
    }

    #[test]
    fn extend_without_registry_keeps_only_user_sourced_options() {
        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(
            &opts(&[("workflow", "release.yml")]),
            ToolOptionSource::Registry,
        );
        resolved.apply_overrides(&opts(&[("variant", "musl")]), ToolOptionSource::Config);
        let mut kept = ResolvedToolOptions::default();
        resolved.extend_without_registry(&mut kept);
        assert_eq!(
            kept.effective().opts.keys().collect::<Vec<_>>(),
            vec!["variant"]
        );
        assert_eq!(
            kept.source_for_key("variant"),
            Some(ToolOptionSource::Config)
        );
    }

    #[test]
    fn registry_workflow_survives_unrelated_user_options() {
        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(
            &opts(&[("workflow", "release.yaml")]),
            ToolOptionSource::Registry,
        );
        resolved.apply_overrides(&opts(&[("variant", "musl")]), ToolOptionSource::Config);
        assert!(resolved.effective().contains_key("workflow"));
    }

    #[test]
    fn user_workflow_next_to_user_signer_is_kept_for_packslip_to_reject() {
        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(
            &opts(&[("workflow", "release.yaml"), ("issuer", "x")]),
            ToolOptionSource::Config,
        );
        assert!(resolved.effective().contains_key("workflow"));
    }

    #[test]
    fn float_looking_option_values_keep_their_spelling() {
        for parse in [parse_tool_options, |s: &str| {
            try_parse_tool_options(s).unwrap()
        }] {
            let opts = parse("python=3.10,node=20.10,count=2,flag=true");
            assert_eq!(opts.get("python"), Some("3.10"));
            assert_eq!(opts.get("node"), Some("20.10"));
            assert_eq!(opts.get("count"), Some("2"));
            assert_eq!(opts.get("flag"), Some("true"));

            let opts = parse(r#"platforms = { linux-x64 = { python = 3.20 } }, list = [1.50]"#);
            assert_eq!(
                opts.get_nested_string("platforms.linux-x64.python"),
                Some("3.20".to_string())
            );
            assert_eq!(
                opts.opts.get("list"),
                Some(&toml::Value::Array(vec![toml::Value::String(
                    "1.50".into()
                )]))
            );
        }
        // Unquoted `os=linux` is not TOML, so this takes the manual parser, which reads
        // `install_env` values as TOML one at a time.
        let opts = try_parse_tool_options("install_env.PYTHON=3.10,os=linux").unwrap();
        assert_eq!(
            opts.install_env.get("PYTHON"),
            Some(&EnvValue::String("3.10".to_string()))
        );
        let table = parse_toml_keeping_float_spelling("value = 3.10").unwrap();
        assert_eq!(table["value"], toml::Value::String("3.10".into()));
        let table = parse_toml_keeping_float_spelling("value = 7").unwrap();
        assert_eq!(table["value"], toml::Value::Integer(7));
    }

    #[test]
    fn test_parse_tool_options() {
        let t = |input, expected| {
            let opts = parse_tool_options(input);
            assert_eq!(opts, expected);
        };

        t("", ToolVersionOptions::default());
        t(
            "exe=rg",
            ToolVersionOptions {
                opts: [("exe".to_string(), s("rg"))].iter().cloned().collect(),
                ..Default::default()
            },
        );
        t(
            "exe=rg,match=musl",
            ToolVersionOptions {
                opts: [
                    ("exe".to_string(), s("rg")),
                    ("match".to_string(), s("musl")),
                ]
                .iter()
                .cloned()
                .collect(),
                ..Default::default()
            },
        );
        t(
            "profile=minimal,components=rust-src,llvm-tools,targets=wasm32-unknown-unknown,thumbv2-none-eabi",
            ToolVersionOptions {
                opts: [
                    ("profile".to_string(), s("minimal")),
                    ("components".to_string(), s("rust-src,llvm-tools")),
                    (
                        "targets".to_string(),
                        s("wasm32-unknown-unknown,thumbv2-none-eabi"),
                    ),
                ]
                .iter()
                .cloned()
                .collect(),
                ..Default::default()
            },
        );
        // test trimming of key whitespace
        t(
            "  exe =  rg  ,  match = musl  ",
            ToolVersionOptions {
                opts: [
                    ("exe".to_string(), s("  rg  ")),
                    ("match".to_string(), s(" musl  ")),
                ]
                .iter()
                .cloned()
                .collect(),
                ..Default::default()
            },
        );
        // test value-less keys
        t(
            "foo=,bar=baz,baz=",
            ToolVersionOptions {
                opts: [
                    ("foo".to_string(), s("")),
                    ("bar".to_string(), s("baz")),
                    ("baz".to_string(), s("")),
                ]
                .iter()
                .cloned()
                .collect(),
                ..Default::default()
            },
        );
        t(
            r#"query="first,second=value",bin_path=bin"#,
            ToolVersionOptions {
                opts: [
                    ("query".to_string(), s("first,second=value")),
                    ("bin_path".to_string(), s("bin")),
                ]
                .iter()
                .cloned()
                .collect(),
                ..Default::default()
            },
        );
    }

    #[test]
    fn test_parse_tool_options_with_nested_braces() {
        let input = r#"platforms={ linux-x64 = { url = "https://example.com/linux.tar.gz" }, macos-arm64 = { url = "https://example.com/macos.tar.gz" } }"#;
        let opts = parse_tool_options(input);
        assert_eq!(opts.opts.len(), 1, "should have exactly one key");
        assert!(opts.opts.get("platforms").unwrap().is_table());

        assert_eq!(
            opts.get_nested_string("platforms.linux-x64.url"),
            Some("https://example.com/linux.tar.gz".to_string())
        );
        assert_eq!(
            opts.get_nested_string("platforms.macos-arm64.url"),
            Some("https://example.com/macos.tar.gz".to_string())
        );
    }

    #[test]
    fn test_parse_tool_options_mixed_braces_and_simple() {
        let input = r#"bin_path="bin",platforms={ linux-x64 = { url = "https://example.com/linux.tar.gz" } },strip_components="1""#;
        let opts = parse_tool_options(input);
        assert_eq!(opts.get("bin_path"), Some("bin"));
        assert_eq!(opts.get("strip_components"), Some("1"));
        assert!(opts.opts.get("platforms").is_some());
    }

    #[test]
    fn test_parse_tool_options_integer_strip_components() {
        // strip_components=1 (integer, not string) should be converted to string
        let input = r#"bin_path="bin",strip_components=1"#;
        let opts = parse_tool_options(input);
        assert_eq!(opts.get("bin_path"), Some("bin"));
        assert_eq!(opts.get("strip_components"), Some("1"));
    }

    #[test]
    fn test_parse_tool_options_preserves_allow_builds_type() {
        let opts = parse_tool_options(r#"allow_builds=true"#);
        assert_eq!(
            opts.opts.get("allow_builds"),
            Some(&toml::Value::Boolean(true))
        );

        let opts = parse_tool_options(r#"allow_builds=["esbuild"]"#);
        assert_eq!(
            opts.opts.get("allow_builds"),
            Some(&toml::Value::Array(vec![toml::Value::String(
                "esbuild".into()
            )]))
        );

        let opts = parse_tool_options(r#"allow_builds=false"#);
        assert_eq!(
            opts.opts.get("allow_builds"),
            Some(&toml::Value::Boolean(false))
        );
    }

    #[test]
    fn test_parse_tool_options_core_keys_from_toml() {
        let input = r#"depends=["python","node"],os="linux",install_env={ FOO = "bar", RETRIES = 2, REMOVE = false },postinstall="echo hi",minimum_release_age="7d",install_before="2024-01-01",auto_update="12h""#;
        let opts = parse_tool_options(input);

        assert_eq!(
            opts.depends,
            Some(vec!["python".to_string(), "node".to_string()])
        );
        assert_eq!(opts.os, Some(vec!["linux".to_string()]));
        assert_eq!(
            opts.install_env.get("FOO"),
            Some(&EnvValue::String("bar".to_string()))
        );
        assert_eq!(opts.install_env.get("RETRIES"), Some(&EnvValue::Integer(2)));
        assert_eq!(
            opts.install_env.get("REMOVE"),
            Some(&EnvValue::Boolean(false))
        );
        assert_eq!(opts.get("postinstall"), Some("echo hi"));
        assert_eq!(opts.get("minimum_release_age"), Some("7d"));
        assert_eq!(opts.get("install_before"), Some("2024-01-01"));
        assert_eq!(opts.auto_update.as_deref(), Some("12h"));
        assert!(!opts.opts_as_strings().contains_key("auto_update"));
        assert!(!opts.opts.contains_key("depends"));
        assert!(!opts.opts.contains_key("os"));
        assert!(!opts.opts.contains_key("install_env"));
        assert!(!opts.opts.contains_key("auto_update"));
    }

    #[test]
    fn test_parse_tool_options_auto_update() {
        let enabled = try_parse_tool_options("auto_update=true").unwrap();
        assert_eq!(enabled.get("auto_update"), Some("true"));
        let interval = try_parse_tool_options(r#"auto_update="6h""#).unwrap();
        assert_eq!(interval.get("auto_update"), Some("6h"));
        assert!(try_parse_tool_options(r#"auto_update="minor""#).is_err());
        assert!(try_parse_tool_options("auto_update=3").is_err());
    }

    #[test]
    fn test_parse_tool_options_postinstall_table() {
        let opts =
            try_parse_tool_options(r#"postinstall={ run = "corepack enable", when = "always" }"#)
                .unwrap();
        assert_eq!(opts.postinstall(), Some(("corepack enable", true)));
        assert_eq!(
            try_parse_tool_options(r#"postinstall={ run = "echo hi" }"#)
                .unwrap()
                .postinstall(),
            Some(("echo hi", false))
        );
    }

    #[test]
    fn test_parse_tool_options_rejects_invalid_postinstall() {
        for input in [
            "postinstall=123",
            "postinstall=true",
            "postinstall=2026-07-17T12:34:56Z",
        ] {
            assert_eq!(
                try_parse_tool_options(input),
                Err("postinstall must be a string or table".to_string()),
                "input: {input}"
            );
        }
        for (input, error) in [
            (
                r#"postinstall={ when = "always" }"#,
                "postinstall.run must be a string",
            ),
            (
                r#"postinstall={ run = 123 }"#,
                "postinstall.run must be a string",
            ),
            (
                r#"postinstall={ run = "echo", when = "sometimes" }"#,
                "postinstall.when must be install or always",
            ),
            (
                r#"postinstall={ run = "echo", extra = true }"#,
                "postinstall supports only run and when",
            ),
        ] {
            assert_eq!(try_parse_tool_options(input), Err(error.to_string()));
        }
    }

    #[test]
    fn test_parse_tool_options_skips_invalid_core_option_without_dropping_backend_opts() {
        let input = r#"exe="rg",depends={ name = "dummy" },match="musl""#;
        let opts = parse_tool_options(input);

        assert_eq!(opts.get("exe"), Some("rg"));
        assert_eq!(opts.get("match"), Some("musl"));
        assert_eq!(opts.depends, None);
        assert!(!opts.opts.contains_key("depends"));
        assert!(try_parse_tool_options(input).is_err());
    }

    #[test]
    fn test_parse_tool_options_install_before_unquoted_date() {
        let opts = parse_tool_options("install_before=2024-06-01");

        assert_eq!(opts.get("install_before"), Some("2024-06-01"));
    }

    #[test]
    fn test_parse_tool_options_core_keys_from_manual_syntax() {
        let opts = parse_tool_options(
            "depends=python,os=linux,install_env.FOO=bar,install_env.REMOVE=false,install_env.RETRIES=2,postinstall=echo hi,minimum_release_age=7d",
        );

        assert_eq!(opts.depends, Some(vec!["python".to_string()]));
        assert_eq!(opts.os, Some(vec!["linux".to_string()]));
        assert_eq!(
            opts.install_env.get("FOO"),
            Some(&EnvValue::String("bar".to_string()))
        );
        assert_eq!(
            opts.install_env.get("REMOVE"),
            Some(&EnvValue::Boolean(false))
        );
        assert_eq!(opts.install_env.get("RETRIES"), Some(&EnvValue::Integer(2)));
        assert_eq!(opts.get("postinstall"), Some("echo hi"));
        assert_eq!(opts.get("minimum_release_age"), Some("7d"));
        assert!(!opts.opts.contains_key("depends"));
        assert!(!opts.opts.contains_key("os"));
        assert!(!opts.opts.contains_key("install_env.FOO"));
    }

    #[test]
    fn test_get_string_handles_scalar_values() {
        let mut opts = ToolVersionOptions::default();
        opts.opts
            .insert("integer".to_string(), toml::Value::Integer(124));
        opts.opts
            .insert("boolean".to_string(), toml::Value::Boolean(true));

        assert_eq!(opts.get_string("integer"), Some("124".to_string()));
        assert_eq!(opts.get_string("boolean"), Some("true".to_string()));
    }

    #[test]
    fn test_serde_splits_core_and_backend_options() {
        let opts: ToolVersionOptions = toml::from_str(
            r#"
            os = ["linux"]
            depends = ["node"]
            install_env = { FOO = "bar" }
            exe = "rg"
            strip_components = 1
            "#,
        )
        .unwrap();

        assert_eq!(opts.os, Some(vec!["linux".to_string()]));
        assert_eq!(opts.depends, Some(vec!["node".to_string()]));
        assert_eq!(
            opts.install_env.get("FOO"),
            Some(&EnvValue::String("bar".to_string()))
        );
        assert_eq!(opts.get("exe"), Some("rg"));
        assert_eq!(opts.get_string("strip_components"), Some("1".to_string()));
        assert!(!opts.opts.contains_key("os"));
        assert!(!opts.opts.contains_key("depends"));
        assert!(!opts.opts.contains_key("install_env"));
    }

    #[test]
    fn test_parse_tool_options_manual_supports_single_quoted_literals() {
        let reparsed = parse_tool_options(r#"pattern='a"b',bin_path=bin"#);

        assert_eq!(reparsed.get("pattern"), Some(r#"a"b"#));
        assert_eq!(reparsed.get("bin_path"), Some("bin"));
    }

    #[test]
    fn test_nested_option_with_os_arch_dash() {
        let mut opts = IndexMap::new();
        let mut platforms = toml::map::Map::new();
        let mut macos = toml::map::Map::new();
        macos.insert(
            "url".to_string(),
            toml::Value::String("https://example.com/macos-x64.tar.gz".to_string()),
        );
        macos.insert(
            "checksum".to_string(),
            toml::Value::String("sha256:abc123".to_string()),
        );
        platforms.insert("macos-x64".to_string(), toml::Value::Table(macos));

        let mut linux = toml::map::Map::new();
        linux.insert(
            "url".to_string(),
            toml::Value::String("https://example.com/linux-x64.tar.gz".to_string()),
        );
        linux.insert(
            "checksum".to_string(),
            toml::Value::String("sha256:def456".to_string()),
        );
        platforms.insert("linux-x64".to_string(), toml::Value::Table(linux));
        opts.insert("platforms".to_string(), toml::Value::Table(platforms));

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        assert_eq!(
            tool_opts.get_nested_string("platforms.macos-x64.url"),
            Some("https://example.com/macos-x64.tar.gz".to_string())
        );
        assert_eq!(
            tool_opts.get_nested_string("platforms.macos-x64.checksum"),
            Some("sha256:abc123".to_string())
        );
        assert_eq!(
            tool_opts.get_nested_string("platforms.linux-x64.url"),
            Some("https://example.com/linux-x64.tar.gz".to_string())
        );
        assert_eq!(
            tool_opts.get_nested_string("platforms.linux-x64.checksum"),
            Some("sha256:def456".to_string())
        );
    }

    #[test]
    fn test_generic_nested_options() {
        let mut opts = IndexMap::new();
        let mut config = toml::map::Map::new();
        let mut database = toml::map::Map::new();
        database.insert(
            "host".to_string(),
            toml::Value::String("localhost".to_string()),
        );
        database.insert("port".to_string(), toml::Value::Integer(5432));
        config.insert("database".to_string(), toml::Value::Table(database));

        let mut cache = toml::map::Map::new();
        let mut redis = toml::map::Map::new();
        redis.insert(
            "host".to_string(),
            toml::Value::String("redis.example.com".to_string()),
        );
        redis.insert("port".to_string(), toml::Value::Integer(6379));
        cache.insert("redis".to_string(), toml::Value::Table(redis));
        config.insert("cache".to_string(), toml::Value::Table(cache));

        opts.insert("config".to_string(), toml::Value::Table(config));

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        assert_eq!(
            tool_opts.get_nested_string("config.database.host"),
            Some("localhost".to_string())
        );
        assert_eq!(
            tool_opts.get_nested_string("config.database.port"),
            Some("5432".to_string())
        );
        assert_eq!(
            tool_opts.get_nested_string("config.cache.redis.host"),
            Some("redis.example.com".to_string())
        );
        assert_eq!(
            tool_opts.get_nested_string("config.cache.redis.port"),
            Some("6379".to_string())
        );
    }

    #[test]
    fn test_direct_and_nested_options() {
        let mut opts = IndexMap::new();
        let mut platforms = toml::map::Map::new();
        let mut macos = toml::map::Map::new();
        macos.insert(
            "url".to_string(),
            toml::Value::String("https://example.com/macos-x64.tar.gz".to_string()),
        );
        platforms.insert("macos-x64".to_string(), toml::Value::Table(macos));
        opts.insert("platforms".to_string(), toml::Value::Table(platforms));
        opts.insert(
            "simple_option".to_string(),
            toml::Value::String("value".to_string()),
        );

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        assert_eq!(
            tool_opts.get_nested_string("platforms.macos-x64.url"),
            Some("https://example.com/macos-x64.tar.gz".to_string())
        );
        assert_eq!(tool_opts.get("simple_option"), Some("value"));
    }

    #[test]
    fn test_contains_key_with_nested_options() {
        let mut opts = IndexMap::new();
        let mut platforms = toml::map::Map::new();
        let mut macos = toml::map::Map::new();
        macos.insert(
            "url".to_string(),
            toml::Value::String("https://example.com/macos-x64.tar.gz".to_string()),
        );
        platforms.insert("macos-x64".to_string(), toml::Value::Table(macos));
        opts.insert("platforms".to_string(), toml::Value::Table(platforms));

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        assert!(tool_opts.contains_key("platforms.macos-x64.url"));
        assert!(!tool_opts.contains_key("platforms.linux-x64.url"));
        assert!(!tool_opts.contains_key("nonexistent"));
    }

    #[test]
    fn test_contains_key_with_named_fields() {
        let tool_opts = ToolVersionOptions {
            core: CoreToolOptions {
                os: Some(vec!["linux".to_string()]),
                depends: Some(vec!["node".to_string()]),
                install_env: [(
                    "NPM_CONFIG_REGISTRY".to_string(),
                    EnvValue::from("https://example.com"),
                )]
                .iter()
                .cloned()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(tool_opts.contains_key("os"));
        assert!(tool_opts.contains_key("depends"));
        assert!(tool_opts.contains_key("install_env"));
        assert!(tool_opts.contains_key("install_env.NPM_CONFIG_REGISTRY"));
        assert!(!tool_opts.contains_key("install_env.MISSING"));
    }

    #[test]
    fn test_resolved_tool_options_tracks_named_field_sources() {
        let config_opts = ToolVersionOptions {
            core: CoreToolOptions {
                os: Some(vec!["linux".to_string()]),
                install_env: [("CONFIG_ONLY".to_string(), EnvValue::from("1"))]
                    .iter()
                    .cloned()
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let inline_opts = ToolVersionOptions {
            core: CoreToolOptions {
                depends: Some(vec!["node".to_string()]),
                install_env: [("INLINE_ONLY".to_string(), EnvValue::from("2"))]
                    .iter()
                    .cloned()
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let request_opts = ToolVersionOptions {
            core: CoreToolOptions {
                os: Some(vec!["macos".to_string()]),
                install_env: [("REQUEST_ONLY".to_string(), EnvValue::from("3"))]
                    .iter()
                    .cloned()
                    .collect(),
                ..Default::default()
            },
            opts: [("bin".to_string(), toml::Value::String("solc".to_string()))]
                .into_iter()
                .collect::<IndexMap<_, _>>()
                .into(),
        };

        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(&config_opts, ToolOptionSource::Config);
        resolved.apply_overrides(&request_opts, ToolOptionSource::Request);
        resolved.apply_overrides(&inline_opts, ToolOptionSource::InlineBackendArg);

        assert_eq!(
            resolved.source_for_key("os"),
            Some(ToolOptionSource::Request)
        );
        assert_eq!(
            resolved.source_for_key("install_env.CONFIG_ONLY"),
            Some(ToolOptionSource::Config)
        );
        assert_eq!(
            resolved.source_for_key("install_env.INLINE_ONLY"),
            Some(ToolOptionSource::InlineBackendArg)
        );
        assert!(resolved.has_key_from_sources("install_env", &[ToolOptionSource::Config]));
        assert!(resolved.has_key_from_sources("depends", &[ToolOptionSource::InlineBackendArg]));

        let request = resolved.options_from_sources(&[ToolOptionSource::Request]);
        assert_eq!(request.os, Some(vec!["macos".to_string()]));
        assert_eq!(request.get("bin"), Some("solc"));
        assert_eq!(
            request.install_env.get("REQUEST_ONLY"),
            Some(&EnvValue::from("3"))
        );
        assert!(!request.install_env.contains_key("CONFIG_ONLY"));
        assert_eq!(request.depends, None);
    }

    #[test]
    fn test_non_existent_nested_paths() {
        let mut opts = IndexMap::new();
        let mut platforms = toml::map::Map::new();
        let mut macos = toml::map::Map::new();
        macos.insert(
            "url".to_string(),
            toml::Value::String("https://example.com/macos-x64.tar.gz".to_string()),
        );
        platforms.insert("macos-x64".to_string(), toml::Value::Table(macos));
        opts.insert("platforms".to_string(), toml::Value::Table(platforms));

        let tool_opts = ToolVersionOptions {
            opts: opts.into(),
            ..Default::default()
        };

        assert_eq!(
            tool_opts.get_nested_string("platforms.windows-x64.url"),
            None
        );
        assert_eq!(
            tool_opts.get_nested_string("platforms.macos-x64.checksum"),
            None
        );
        assert_eq!(tool_opts.get_nested_string("config.database.host"), None);
    }

    #[test]
    fn test_indexmap_preserves_order() {
        let mut tvo = ToolVersionOptions::default();

        tvo.opts.insert("zebra".to_string(), s("last"));
        tvo.opts.insert("alpha".to_string(), s("first"));
        tvo.opts.insert("beta".to_string(), s("second"));

        let keys: Vec<_> = tvo.opts.keys().collect();
        assert_eq!(keys, vec!["zebra", "alpha", "beta"]);
    }

    #[test]
    fn test_depends_field() {
        let tvo = ToolVersionOptions {
            core: CoreToolOptions {
                depends: Some(vec!["python".to_string(), "node".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            tvo.depends,
            Some(vec!["python".to_string(), "node".to_string()])
        );
        assert!(!tvo.is_empty());
    }

    #[test]
    fn test_depends_none_is_empty() {
        let tvo = ToolVersionOptions {
            core: CoreToolOptions {
                depends: None,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(tvo.is_empty());
    }

    #[test]
    fn test_depends_empty_vec_is_empty() {
        let tvo = ToolVersionOptions {
            core: CoreToolOptions {
                depends: Some(vec![]),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(tvo.is_empty());
    }

    #[test]
    fn test_os_field_is_not_empty() {
        let tvo = ToolVersionOptions {
            core: CoreToolOptions {
                os: Some(vec!["linux".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(!tvo.is_empty());
    }

    #[test]
    fn test_apply_overrides_replaces_existing_values() {
        let mut base = ToolVersionOptions {
            core: CoreToolOptions {
                os: Some(vec!["linux".to_string()]),
                depends: Some(vec!["node".to_string()]),
                install_env: [("BASE".to_string(), EnvValue::from("1"))]
                    .iter()
                    .cloned()
                    .collect(),
                ..Default::default()
            },
            opts: [
                ("api_url".to_string(), s("https://config.example")),
                ("version_prefix".to_string(), s("v")),
            ]
            .iter()
            .cloned()
            .collect(),
        };
        let overrides = ToolVersionOptions {
            core: CoreToolOptions {
                os: Some(vec!["macos".to_string()]),
                depends: Some(vec!["python".to_string()]),
                install_env: [("BASE".to_string(), EnvValue::from("2"))]
                    .iter()
                    .cloned()
                    .collect(),
                ..Default::default()
            },
            opts: [("api_url".to_string(), s("https://inline.example"))]
                .iter()
                .cloned()
                .collect(),
        };

        base.apply_overrides(&overrides);

        assert_eq!(base.os, Some(vec!["macos".to_string()]));
        assert_eq!(base.depends, Some(vec!["python".to_string()]));
        assert_eq!(
            base.install_env.get("BASE"),
            Some(&EnvValue::String("2".to_string()))
        );
        assert_eq!(base.get("api_url"), Some("https://inline.example"));
        assert_eq!(base.get("version_prefix"), Some("v"));
    }

    #[test]
    fn test_lazy_options_parse_and_override_false() {
        let mut base = ToolVersionOptions::default();
        base.insert_option("lazy".into(), toml::Value::Boolean(true))
            .unwrap();
        base.insert_option(
            "lazy_bins".into(),
            toml::Value::Array(vec![toml::Value::String("acme".into())]),
        )
        .unwrap();
        assert_eq!(base.lazy, Some(true));
        assert_eq!(base.lazy_bins, ["acme"]);

        let mut overrides = ToolVersionOptions::default();
        overrides
            .insert_option("lazy".into(), toml::Value::Boolean(false))
            .unwrap();
        base.apply_overrides(&overrides);
        assert_eq!(base.lazy, Some(false));
    }

    #[test]
    fn test_lazy_bins_reject_paths() {
        let mut options = ToolVersionOptions::default();
        assert_eq!(
            options
                .insert_option(
                    "lazy_bins".into(),
                    toml::Value::Array(vec![toml::Value::String("bin/acme".into())]),
                )
                .unwrap_err(),
            "lazy_bins must contain command names, not paths"
        );
    }
}
