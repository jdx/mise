use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use demand::Input;
use indexmap::IndexMap;
use jdx_err::{Result, bail};
use serde::Serialize;
use serde_json::Value as JsonValue;
use tera::{Kwargs, State, TeraResult, Value};

use crate::host::{Config, ConfigMap};
use crate::resources::ResourceOrigin;
pub use mise_config::secrets::{SecretOptionsTomlConfig, SecretTomlConfig};
use mise_util::env_diff::EnvMap;
use mise_util::tera::{
    BASE_CONTEXT, TeraEngine, get_tera_for_oci, get_tera_v2, load_includes,
    refuse_includes_for_oci, render_str_v2,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SecretDeclaration {
    pub name: String,
    pub env: String,
    pub description: Option<String>,
    pub allow_empty: bool,
    pub fnox: Option<FnoxSecret>,
}

/// A secret fetched with `fnox get` when its environment variable has no value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FnoxSecret {
    pub key: String,
    pub profile: Option<String>,
    /// Where fnox looks for `fnox.toml`: `fnox_dir`, or the declaring config's root.
    pub dir: std::path::PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretState {
    Available,
    Missing,
    Empty,
    InvalidUnicode,
    /// The variable has no value, but the declaration names a fnox secret that
    /// is fetched when a template needs it.
    Fnox,
}

impl SecretState {
    /// Whether a run can get this input's value.
    pub fn is_usable(self) -> bool {
        matches!(self, Self::Available | Self::Fnox)
    }
}

impl std::fmt::Display for SecretState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Available => write!(f, "available"),
            Self::Missing => write!(f, "missing"),
            Self::Empty => write!(f, "empty"),
            Self::InvalidUnicode => write!(f, "invalid_unicode"),
            Self::Fnox => write!(f, "fnox"),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SecretStatus {
    pub name: String,
    pub env: String,
    pub state: SecretState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Default)]
struct SecretResolution {
    declarations: IndexMap<String, SecretDeclaration>,
    values: IndexMap<String, String>,
    redaction_env: EnvMap,
    unavailable: IndexMap<String, String>,
}

#[derive(Clone, Debug, Default)]
pub struct SecretValues {
    resolution: Arc<Mutex<SecretResolution>>,
    prompt: bool,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "required bootstrap secrets are unavailable: {details}. Supply them in the environment (for example, `fnox exec -- mise bootstrap ...`) or pass --prompt-secrets"
)]
struct SecretUnavailable {
    details: String,
}

pub(crate) fn declarations_from_config(config: &Config) -> Result<Vec<SecretDeclaration>> {
    let mut merged: IndexMap<String, (SecretDeclaration, ResourceOrigin)> = IndexMap::new();
    for config_files in config.bootstrap_config_maps() {
        for (name, declaration) in secrets_from_config_files(&config_files)? {
            if let Some(existing) = merged.get(&name) {
                if existing.0 == declaration.0 {
                    continue;
                }
                bail!(
                    "conflicting bootstrap secret declarations for {name}\n\n  first:\n    {}\n\n  second:\n    {}",
                    existing.1.conflict_description(),
                    declaration.1.conflict_description(),
                );
            }
            merged.insert(name, declaration);
        }
    }
    Ok(merged
        .into_values()
        .map(|(declaration, _)| declaration)
        .collect())
}

fn secrets_from_config_files(
    config_files: &ConfigMap,
) -> Result<IndexMap<String, (SecretDeclaration, ResourceOrigin)>> {
    let mut merged = IndexMap::new();
    for (path, cf) in config_files {
        if let Some(bootstrap) = cf.bootstrap_config() {
            let origin = ResourceOrigin {
                config: path.clone(),
                config_root: cf.config_root(),
                environment: crate::host::environments_for_config_path(path),
                source: None,
            };
            for (name, declaration) in bootstrap.secrets {
                let declaration =
                    declaration_from_toml(name.clone(), declaration, &cf.config_root())?;
                merged
                    .entry(name)
                    .or_insert_with(|| (declaration, origin.clone()));
            }
        }
    }
    Ok(merged)
}

/// Redacts the values of the environment variables `mise bootstrap remote`
/// forwarded to this run (`--forwarded-env`), so no hook, task or log line
/// prints them, whether or not this config still declares them.
pub fn redact_forwarded(config: &Config, names: &[String]) {
    let present: EnvMap = names
        .iter()
        .filter_map(|name| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.is_empty())
                .map(|value| (name.clone(), value))
        })
        .collect();
    if !present.is_empty() {
        config.add_redactions_excluding(
            present.keys().cloned().collect(),
            &present,
            &BTreeSet::new(),
        );
    }
}

pub fn statuses(config: &Config) -> Result<Vec<SecretStatus>> {
    Ok(declarations_from_config(config)?
        .into_iter()
        .map(|declaration| SecretStatus {
            state: env_state(&declaration),
            name: declaration.name,
            env: declaration.env,
            description: declaration.description,
        })
        .collect())
}

pub fn resolve(config: &Config, prompt: bool) -> Result<SecretValues> {
    let declarations: IndexMap<String, SecretDeclaration> = declarations_from_config(config)?
        .into_iter()
        .map(|declaration| (declaration.name.clone(), declaration))
        .collect();
    // A declared input already in the environment (one `mise bootstrap
    // remote` forwarded, say) is redacted from the start, so a hook or task
    // that reads it without `secret()` cannot print it in a log line.
    let present: EnvMap = declarations
        .values()
        .filter_map(|declaration| {
            env_value(declaration)
                .ok()
                .flatten()
                .filter(|value| !value.is_empty())
                .map(|value| (declaration.env.clone(), value))
        })
        .collect();
    if !present.is_empty() {
        config.add_redactions_excluding(
            present.keys().cloned().collect(),
            &present,
            &BTreeSet::new(),
        );
    }
    Ok(SecretValues {
        resolution: Arc::new(Mutex::new(SecretResolution {
            declarations,
            ..Default::default()
        })),
        prompt,
    })
}

impl SecretValues {
    /// These secrets, with the values `earlier` already read or prompted for,
    /// so a later step of one run does not ask for them again.
    pub fn reusing(self, earlier: &SecretValues) -> Result<Self> {
        if !Arc::ptr_eq(&self.resolution, &earlier.resolution) {
            let earlier = earlier
                .resolution
                .lock()
                .map_err(|_| jdx_err::err!("bootstrap secret resolver is unavailable"))?;
            let mut resolution = self
                .resolution
                .lock()
                .map_err(|_| jdx_err::err!("bootstrap secret resolver is unavailable"))?;
            for (name, value) in &earlier.values {
                let declaration = earlier.declarations.get(name);
                if declaration.is_some() && resolution.declarations.get(name) == declaration {
                    // redacted under the configuration this belongs to as well
                    resolution.redaction_env.insert(name.clone(), value.clone());
                    resolution.values.insert(name.clone(), value.clone());
                }
            }
        }
        Ok(self)
    }

    pub fn used_statuses(&self) -> Result<Vec<SecretStatus>> {
        let resolution = self
            .resolution
            .lock()
            .map_err(|_| jdx_err::err!("bootstrap secret resolver is unavailable"))?;
        Ok(resolution
            .declarations
            .values()
            .filter(|declaration| {
                resolution.values.contains_key(&declaration.name)
                    || resolution.unavailable.contains_key(&declaration.name)
            })
            .map(|declaration| SecretStatus {
                state: if resolution.values.contains_key(&declaration.name) {
                    SecretState::Available
                } else {
                    env_state_without_fnox(declaration)
                },
                name: declaration.name.clone(),
                env: declaration.env.clone(),
                description: declaration.description.clone(),
            })
            .collect())
    }

    pub(crate) fn render(
        &self,
        config: &Config,
        input: &str,
        base: &Path,
        target: &Path,
        config_path: &Path,
        repeat: Option<&serde_json::Value>,
    ) -> Result<String> {
        self.render_inner(Some((config, config_path)), input, base, target, repeat)
    }

    pub(crate) fn render_dotfile(
        &self,
        config: &Config,
        input: &str,
        base: &Path,
        config_path: &Path,
    ) -> Result<String> {
        self.render_dotfile_with(config, input, base, config_path, None)
    }

    /// Like [`Self::render_dotfile`], but `secret()` renders a placeholder
    /// instead of reading the secret, so a template can be rendered to learn
    /// which secrets it needs before any of them is read or prompted for.
    /// [`Self::resolve_names`] gives the values to put in their place.
    ///
    /// A placeholder has to reach the output as it is: a filter that encodes
    /// or drops it would leave nothing to put the value in place of, and is
    /// an error.
    pub(crate) fn render_dotfile_deferred(
        &self,
        config: &Config,
        input: &str,
        base: &Path,
        config_path: &Path,
    ) -> Result<String> {
        let calls = Arc::new(Mutex::new(BTreeMap::new()));
        let rendered =
            self.render_dotfile_with(config, input, base, config_path, Some(calls.clone()))?;
        let calls = calls
            .lock()
            .map_err(|_| jdx_err::err!("bootstrap secret resolver is unavailable"))?;
        let found = deferred_counts(&rendered);
        for (name, called) in calls.iter() {
            if found.get(name).copied().unwrap_or(0) < *called {
                bail!(
                    "secret(name=\"{name}\") has to be inserted as it is here: a filter or other expression changed or dropped it"
                );
            }
        }
        Ok(rendered)
    }

    /// Add inputs that another section declares, so that [`Self::resolve_names`] can read them.
    /// Their names must not be valid in `[bootstrap.secrets]`.
    pub(crate) fn declare(&self, declarations: &[SecretDeclaration]) -> Result<()> {
        let mut resolution = self
            .resolution
            .lock()
            .map_err(|_| jdx_err::err!("bootstrap secret resolver is unavailable"))?;
        for declaration in declarations {
            resolution
                .declarations
                .entry(declaration.name.clone())
                .or_insert_with(|| declaration.clone());
        }
        Ok(())
    }

    /// Read or prompt for `names`, the way `secret()` does.
    pub(crate) fn resolve_names(
        &self,
        config: &Config,
        names: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>> {
        let used = Arc::new(Mutex::new(BTreeSet::new()));
        let mut values = BTreeMap::new();
        for name in names {
            let value = resolve_secret(&self.resolution, &used, self.prompt, name)
                .map_err(|err| jdx_err::err!(err))?;
            values.insert(name.clone(), value);
        }
        self.finish_render(Some(config), used, Ok(String::new()))?;
        Ok(values)
    }

    fn render_dotfile_with(
        &self,
        config: &Config,
        input: &str,
        base: &Path,
        config_path: &Path,
        deferred: Option<DeferredCalls>,
    ) -> Result<String> {
        let mut tera = crate::tool_path::dotfile_tera(base);
        let used = match &mut tera {
            TeraEngine::V2(tera) => self.register_v2(tera, deferred),
            TeraEngine::V1(tera) => self.register_v1(tera, deferred),
        };
        let context = crate::host_context::dotfile_context(config, config_path);
        let rendered = load_includes(&mut tera, input, base)
            .and_then(|()| crate::host::render_config_str(&mut tera, input, &context, config_path));
        self.finish_render(Some(config), used, rendered)
    }

    pub(crate) fn render_dotfile_for_oci(
        config: &Config,
        input: &str,
        base: &Path,
        config_path: &Path,
    ) -> Result<String> {
        const MESSAGE: &str = "bootstrap secrets cannot be embedded in persistent OCI image layers";
        let mut tera = get_tera_for_oci(Some(base));
        match &mut tera {
            TeraEngine::V2(tera) => tera
                .register_function("secret", |_: Kwargs, _: &State| -> TeraResult<Value> {
                    Err(tera::Error::message(MESSAGE))
                }),
            TeraEngine::V1(tera) => tera.register_function(
                "secret",
                |_: &HashMap<String, JsonValue>| -> tera1::Result<JsonValue> {
                    Err(tera1::Error::msg(MESSAGE))
                },
            ),
        }
        let mut context = config.bootstrap_tera_ctx(config_path).clone();
        context.remove("env");
        refuse_includes_for_oci(&tera, input)?;
        // the operator's dotfiles keep their vars in safe mode, as they do at apply time
        crate::host::render_config_str(&mut tera, input, &context, config_path).map_err(Into::into)
    }

    fn render_inner(
        &self,
        config: Option<(&Config, &Path)>,
        input: &str,
        base: &Path,
        target: &Path,
        repeat: Option<&serde_json::Value>,
    ) -> Result<String> {
        let mut tera = get_tera_v2(Some(base));
        let used = self.register_v2(&mut tera, None);
        let mut context = BASE_CONTEXT.clone();
        // Independently selected bootstrap roots keep their legacy template
        // context until scoped composition and execution semantics are defined.
        if let Some((config, config_path)) = config
            && !config.is_in_selected_bootstrap_root(config_path)
        {
            context.insert("vars", &config.vars());
        }
        context.insert("config_root", &base.to_string_lossy());
        context.insert("target", &target.to_string_lossy());
        crate::host_context::insert(&mut context);
        if let Some(repeat) = repeat {
            context.insert("repeat", repeat);
        }
        let rendered = match config {
            Some((_, config_path)) => crate::host::render_config_str(
                &mut TeraEngine::V2(Box::new(tera)),
                input,
                &context,
                config_path,
            ),
            None => render_str_v2(&mut tera, input, &context),
        };
        self.finish_render(config.map(|(config, _)| config), used, rendered)
    }

    /// With `deferred`, `secret()` renders a placeholder and counts the call
    /// there instead of reading the secret.
    fn register_v2(
        &self,
        tera: &mut tera::Tera,
        deferred: Option<DeferredCalls>,
    ) -> Arc<Mutex<BTreeSet<String>>> {
        let resolution = self.resolution.clone();
        let used = Arc::new(Mutex::new(BTreeSet::new()));
        let used_by_function = used.clone();
        let prompt = self.prompt;
        tera.register_function(
            "secret",
            move |args: Kwargs, _: &State| -> TeraResult<Value> {
                let name = args.must_get::<&str>("name")?;
                let value = match &deferred {
                    Some(calls) => deferred_placeholder(&resolution, calls, name),
                    None => resolve_secret(&resolution, &used_by_function, prompt, name),
                };
                value.map(Value::from).map_err(tera::Error::message)
            },
        );
        used
    }

    fn register_v1(
        &self,
        tera: &mut tera1::Tera,
        deferred: Option<DeferredCalls>,
    ) -> Arc<Mutex<BTreeSet<String>>> {
        let resolution = self.resolution.clone();
        let used = Arc::new(Mutex::new(BTreeSet::new()));
        let used_by_function = used.clone();
        let prompt = self.prompt;
        tera.register_function(
            "secret",
            move |args: &HashMap<String, JsonValue>| -> tera1::Result<JsonValue> {
                let name = args
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| tera1::Error::msg("missing required argument: name"))?;
                let value = match &deferred {
                    Some(calls) => deferred_placeholder(&resolution, calls, name),
                    None => resolve_secret(&resolution, &used_by_function, prompt, name),
                };
                value.map(JsonValue::from).map_err(tera1::Error::msg)
            },
        );
        used
    }

    fn finish_render(
        &self,
        config: Option<&Config>,
        used: Arc<Mutex<BTreeSet<String>>>,
        rendered: TeraResult<String>,
    ) -> Result<String> {
        let resolution = self
            .resolution
            .lock()
            .map_err(|_| jdx_err::err!("bootstrap secret resolver is unavailable"))?;
        if let Some(config) = config {
            config.add_redactions_excluding(
                resolution.redaction_env.keys().cloned().collect(),
                &resolution.redaction_env,
                &BTreeSet::new(),
            );
        }
        let used = used
            .lock()
            .map_err(|_| jdx_err::err!("bootstrap secret resolver is unavailable"))?;
        let unavailable = used
            .iter()
            .filter_map(|name| resolution.unavailable.get(name))
            .cloned()
            .collect::<Vec<_>>();
        if !unavailable.is_empty() {
            return Err(SecretUnavailable {
                details: unavailable.join(", "),
            }
            .into());
        }
        rendered.map_err(Into::into)
    }

    #[cfg(test)]
    fn from_values(values: impl IntoIterator<Item = (String, String)>) -> Self {
        Self {
            resolution: Arc::new(Mutex::new(SecretResolution {
                values: values.into_iter().collect(),
                ..Default::default()
            })),
            prompt: false,
        }
    }
}

const DEFERRED_OPEN: &str = "‹secret:";
const DEFERRED_CLOSE: char = '›';

/// How many times each name was called in one deferred render.
type DeferredCalls = Arc<Mutex<BTreeMap<String, usize>>>;

/// The text `secret()` renders for `name` in a deferred render: readable in a
/// diff, valid inside a JSON, TOML, YAML or INI string, and never a legal
/// secret name character, so [`deferred_counts`] cannot mistake other text for
/// one. The secret itself is neither read nor prompted for.
pub(crate) fn deferred_text(name: &str) -> String {
    format!("{DEFERRED_OPEN}{name}{DEFERRED_CLOSE}")
}

fn deferred_placeholder(
    resolution: &Arc<Mutex<SecretResolution>>,
    calls: &DeferredCalls,
    name: &str,
) -> std::result::Result<String, String> {
    let resolution = resolution
        .lock()
        .map_err(|_| "bootstrap secret resolver is unavailable".to_string())?;
    if !resolution.declarations.contains_key(name) {
        return Err(format!(
            "bootstrap secret '{name}' is not declared in [bootstrap.secrets]"
        ));
    }
    *calls
        .lock()
        .map_err(|_| "bootstrap secret resolver is unavailable".to_string())?
        .entry(name.to_string())
        .or_default() += 1;
    Ok(deferred_text(name))
}

/// Whether `text` holds a placeholder.
pub(crate) fn has_deferred(text: &str) -> bool {
    text.contains(DEFERRED_OPEN)
}

/// The secret names whose placeholders appear in `text`.
pub(crate) fn deferred_names(text: &str) -> BTreeSet<String> {
    deferred_counts(text).into_keys().collect()
}

/// How many placeholders for each name appear in `text`.
fn deferred_counts(text: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let mut rest = text;
    while let Some(start) = rest.find(DEFERRED_OPEN) {
        let after = &rest[start + DEFERRED_OPEN.len()..];
        let Some(end) = after.find(DEFERRED_CLOSE) else {
            break;
        };
        *counts.entry(after[..end].to_string()).or_default() += 1;
        rest = &after[end + DEFERRED_CLOSE.len_utf8()..];
    }
    counts
}

fn resolve_secret(
    resolution: &Arc<Mutex<SecretResolution>>,
    used: &Arc<Mutex<BTreeSet<String>>>,
    prompt: bool,
    name: &str,
) -> std::result::Result<String, String> {
    used.lock()
        .map_err(|_| "bootstrap secret resolver is unavailable".to_string())?
        .insert(name.to_string());
    let mut resolution = resolution
        .lock()
        .map_err(|_| "bootstrap secret resolver is unavailable".to_string())?;
    if let Some(value) = resolution.values.get(name) {
        return Ok(value.clone());
    }
    if resolution.unavailable.contains_key(name) {
        return Ok(String::new());
    }
    let declaration = resolution.declarations.get(name).cloned().ok_or_else(|| {
        format!("bootstrap secret '{name}' is not declared in [bootstrap.secrets]")
    })?;
    match resolve_declaration(&declaration, prompt) {
        Ok(value) => {
            // keyed by name, which is unique: two declarations may share an
            // environment variable and still get different values from fnox
            resolution
                .redaction_env
                .insert(name.to_string(), value.clone());
            resolution.values.insert(name.to_string(), value.clone());
            Ok(value)
        }
        Err(detail) => {
            resolution.unavailable.insert(name.to_string(), detail);
            Ok(String::new())
        }
    }
}

pub(crate) fn is_unavailable(error: &jdx_err::Report) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<SecretUnavailable>().is_some())
}

fn resolve_declaration(declaration: &SecretDeclaration, prompt: bool) -> Result<String, String> {
    let value = match std::env::var_os(&declaration.env) {
        Some(value) => match value.into_string() {
            Ok(value) if declaration.allow_empty || !value.is_empty() => Some(value),
            Ok(_) => None,
            Err(_) => {
                return Err(format!(
                    "{} ({}) contains non-Unicode data",
                    declaration.name, declaration.env
                ));
            }
        },
        None => None,
    };
    let value = match value {
        Some(value) => value,
        None if declaration.fnox.is_some() => fnox_value(declaration)
            .map_err(|error| format!("{} ({}): {error}", declaration.name, declaration.env))?,
        None if prompt => prompt_value(declaration).map_err(|error| error.to_string())?,
        None => return Err(format!("{} ({})", declaration.name, declaration.env)),
    };
    if value.is_empty() && !declaration.allow_empty {
        return Err(format!(
            "{} ({}) must not be empty",
            declaration.name, declaration.env
        ));
    }
    Ok(value)
}

fn declaration_from_toml(
    name: String,
    declaration: SecretTomlConfig,
    config_root: &Path,
) -> Result<SecretDeclaration> {
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_.-".contains(character))
    {
        bail!("invalid bootstrap secret name '{name}': use ASCII letters, digits, '.', '_' or '-'");
    }
    let (env, description, allow_empty, fnox) = match declaration {
        SecretTomlConfig::Env(env) => (env, None, false, None),
        SecretTomlConfig::Options(options) => {
            if options.fnox_profile.is_some() && options.fnox.is_none() {
                bail!("bootstrap secret '{name}' sets fnox_profile without fnox");
            }
            if options.fnox_dir.is_some() && options.fnox.is_none() {
                bail!("bootstrap secret '{name}' sets fnox_dir without fnox");
            }
            let dir = match options.fnox_dir.as_deref() {
                Some(dir) if dir.trim().is_empty() => {
                    bail!("bootstrap secret '{name}' has an empty fnox_dir")
                }
                Some(dir) => config_root.join(mise_util::file::replace_path(dir)),
                None => config_root.to_path_buf(),
            };
            if options
                .fnox
                .as_deref()
                .is_some_and(|key| key.trim().is_empty())
            {
                bail!("bootstrap secret '{name}' has an empty fnox secret name");
            }
            let fnox = options.fnox.map(|key| FnoxSecret {
                key,
                profile: options.fnox_profile,
                dir,
            });
            (options.env, options.description, options.allow_empty, fnox)
        }
    };
    if !valid_env_name(&env) {
        bail!("bootstrap secret '{name}' has invalid environment variable name '{env}'");
    }
    Ok(SecretDeclaration {
        name,
        env,
        description,
        allow_empty,
        fnox,
    })
}

pub(crate) fn valid_env_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
        && characters.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

/// Asks fnox for the declaration's secret. fnox runs only here, for a secret
/// a template or Compose project needs and the environment does not supply.
fn fnox_value(declaration: &SecretDeclaration) -> Result<String> {
    let fnox = declaration
        .fnox
        .as_ref()
        .ok_or_else(|| jdx_err::err!("no fnox secret is declared"))?;
    // spawning in a directory that does not exist reports the same error as a missing fnox
    if !fnox.dir.is_dir() {
        bail!("fnox directory does not exist: {}", fnox.dir.display());
    }
    let missing = || jdx_err::err!("fnox is not installed or not on PATH");
    let mut cmd = crate::tool_path::command_in("fnox", &fnox.dir).ok_or_else(missing)?;
    cmd.arg("get");
    if let Some(profile) = &fnox.profile {
        cmd.arg("--profile").arg(profile);
    }
    cmd.arg("--").arg(&fnox.key);
    cmd.stdin(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::piped());
    debug!(
        "bootstrap secret '{}': running fnox get {}",
        declaration.name, fnox.key
    );
    let output = cmd.output().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            missing()
        } else {
            jdx_err::err!("failed to run fnox: {err}")
        }
    })?;
    if !output.status.success() {
        bail!("`fnox get {}` failed with {}", fnox.key, output.status);
    }
    fnox_output(&fnox.key, output.stdout)
}

/// The value `fnox get` printed: fnox adds one line feed to it, so any carriage
/// return is the secret's own. No output at all means fnox had no value to
/// print (`if_missing = "warn"` or `"ignore"`), which is not an empty secret.
fn fnox_output(key: &str, stdout: Vec<u8>) -> Result<String> {
    if stdout.is_empty() {
        bail!("`fnox get {key}` found no value");
    }
    let mut value = String::from_utf8(stdout)
        .map_err(|_| jdx_err::err!("`fnox get {key}` printed non-Unicode data"))?;
    if value.ends_with('\n') {
        value.pop();
    }
    Ok(value)
}

fn env_state(declaration: &SecretDeclaration) -> SecretState {
    let state = env_state_without_fnox(declaration);
    if declaration.fnox.is_some() && matches!(state, SecretState::Missing | SecretState::Empty) {
        return SecretState::Fnox;
    }
    state
}

fn env_state_without_fnox(declaration: &SecretDeclaration) -> SecretState {
    match std::env::var_os(&declaration.env) {
        None => SecretState::Missing,
        Some(value) => match value.into_string() {
            Err(_) => SecretState::InvalidUnicode,
            Ok(value) if value.is_empty() && !declaration.allow_empty => SecretState::Empty,
            Ok(_) => SecretState::Available,
        },
    }
}

fn prompt_value(declaration: &SecretDeclaration) -> Result<String> {
    if mise_util::env::prompts_disabled() || !console::user_attended_stderr() {
        bail!(
            "cannot prompt for bootstrap secret '{}' without an interactive terminal",
            declaration.name
        );
    }
    let prompt = declaration
        .description
        .clone()
        .unwrap_or_else(|| format!("Enter bootstrap secret {}", declaration.name));
    Ok(Input::new(&prompt)
        .password(true)
        .theme(&mise_ui::theme::get_theme())
        .run()?)
}

/// The `[bootstrap.secrets]` inputs that `[bootstrap.remote.forward]` forwards:
/// `mise bootstrap remote` resolves them on this machine and hands each host's
/// bootstrap their values in the declared environment variables.
#[derive(Clone, Default)]
pub struct ForwardedSecrets {
    secrets: Vec<ForwardedSecret>,
    prompt: bool,
    config: Option<Arc<dyn crate::host::BootstrapConfig>>,
    /// Values read from the environment or a prompt, so each host does not ask
    /// again. A command's value is never kept: it runs again for every host.
    cache: Arc<Mutex<BTreeMap<String, String>>>,
    /// Held while a secret's command runs or its prompt waits: they share
    /// this terminal, so hosts bootstrapped in parallel take turns.
    terminal: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Clone, Debug)]
struct ForwardedSecret {
    declaration: SecretDeclaration,
    command: Option<String>,
}

impl std::fmt::Debug for ForwardedSecrets {
    // never the values
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForwardedSecrets")
            .field("names", &self.names())
            .field("prompt", &self.prompt)
            .finish()
    }
}

/// The longest forwarded value. The host passes each one to mise in its
/// environment, and Linux refuses a single environment string over 128 KiB.
const FORWARDED_VALUE_LIMIT: usize = 64 * 1024;

/// Variables a forwarded value may not replace: they change how the host's
/// shell finds and runs mise, not what the bootstrap does.
const RESERVED_FORWARDED_ENV: &[&str] = &[
    "PATH",
    "IFS",
    "ENV",
    "BASH_ENV",
    "CDPATH",
    "SHELLOPTS",
    "BASHOPTS",
    "PS4",
    "HOME",
    "SHELL",
    // the host command clears or sets these to choose the host's environments
    "MISE_ENV",
    "MISE_PROFILE",
    "MISE_ENVIRONMENT",
    // the host command sets these to load the staged project
    "MISE_TRUSTED_CONFIG_PATHS",
    "MISE_CEILING_PATHS",
    "MISE_CONFIG_DIR",
    "MISE_GLOBAL_CONFIG_FILE",
    crate::host_context::ENV_VAR,
    // turns off the config the host's bootstrap applies
    "MISE_NO_CONFIG",
    // the wrapper's own variable, see remote::FORWARDED_SECRETS_SCRIPT
    "__mise_forwarded_secrets",
];

fn reserved_forwarded_env(name: &str) -> bool {
    RESERVED_FORWARDED_ENV.contains(&name) || name.starts_with("LD_") || name.starts_with("DYLD_")
}

impl ForwardedSecrets {
    pub fn from_config(
        config: Arc<dyn crate::host::BootstrapConfig>,
        prompt: bool,
    ) -> Result<Self> {
        let mut chosen: IndexMap<
            String,
            (
                mise_config::remote::RemoteForwardTomlConfig,
                std::path::PathBuf,
            ),
        > = IndexMap::new();
        // most local first, so the most local file's entry wins
        for (path, cf) in config.config_files() {
            if let Some(bootstrap) = cf.bootstrap_config() {
                for (name, secret) in bootstrap.remote.forward {
                    chosen.entry(name).or_insert((secret, path.clone()));
                }
            }
        }
        let mut declarations: IndexMap<String, SecretDeclaration> = IndexMap::new();
        if !chosen.is_empty() {
            for declaration in declarations_from_config(&config)? {
                declarations.insert(declaration.name.clone(), declaration);
            }
        }
        let mut secrets: Vec<ForwardedSecret> = vec![];
        for (name, (secret, path)) in chosen {
            use mise_config::remote::RemoteForwardTomlConfig;
            let command = match secret {
                RemoteForwardTomlConfig::Forward(false) => continue,
                RemoteForwardTomlConfig::Forward(true) => None,
                RemoteForwardTomlConfig::Options(options) => options.command,
            };
            if command
                .as_deref()
                .is_some_and(|command| command.trim().is_empty())
            {
                bail!(
                    "[bootstrap.remote.forward.{name}] in {} has an empty command",
                    path.display()
                );
            }
            let declaration = declarations.get(&name).cloned().ok_or_else(|| {
                jdx_err::err!(
                    "[bootstrap.remote.forward] in {} forwards '{name}', which no [bootstrap.secrets] declares",
                    path.display()
                )
            })?;
            if reserved_forwarded_env(&declaration.env) {
                bail!(
                    "bootstrap secret '{name}' cannot be forwarded in {}: that variable changes how the host runs mise",
                    declaration.env
                );
            }
            if let Some(other) = secrets
                .iter()
                .find(|secret| secret.declaration.env == declaration.env)
            {
                bail!(
                    "bootstrap secrets '{}' and '{name}' are both forwarded in {}",
                    other.declaration.name,
                    declaration.env
                );
            }
            secrets.push(ForwardedSecret {
                declaration,
                command,
            });
        }
        Ok(Self {
            secrets,
            prompt,
            config: Some(config),
            cache: Default::default(),
            terminal: Default::default(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        self.secrets
            .iter()
            .map(|secret| secret.declaration.name.clone())
            .collect()
    }

    /// The environment variables the forwarded secrets are set in.
    pub fn envs(&self) -> impl Iterator<Item = &str> {
        self.secrets
            .iter()
            .map(|secret| secret.declaration.env.as_str())
    }

    /// Fail before any host is contacted when a secret has no way to get a
    /// value: its variable is unset or empty here, it has no command, and
    /// nothing will prompt for it.
    pub fn check_available(&self) -> Result<()> {
        let missing = self
            .secrets
            .iter()
            .filter(|secret| secret.command.is_none() && !self.prompt)
            .filter_map(|secret| match env_value(&secret.declaration) {
                Ok(Some(_)) => None,
                Ok(None) => Some(format!(
                    "{} ({})",
                    secret.declaration.name, secret.declaration.env
                )),
                Err(detail) => Some(detail),
            })
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            bail!(
                "bootstrap secrets forwarded to remote hosts are unavailable on this machine: {}. Set them in the environment (for example, `fnox exec -- mise bootstrap remote ...`), give them a command in [bootstrap.remote.forward], or pass --prompt-secrets",
                missing.join(", ")
            );
        }
        Ok(())
    }

    /// Each forwarded secret's environment variable and value for the
    /// bootstrap of `host`: the variable's value on this machine, else its
    /// command's output, else a prompt.
    pub async fn resolve(&self, host: &str) -> Result<Vec<(String, String)>> {
        let mut values = vec![];
        for secret in &self.secrets {
            let declaration = &secret.declaration;
            let cached = self
                .cache
                .lock()
                .map_err(|_| jdx_err::err!("bootstrap secret resolver is unavailable"))?
                .get(&declaration.name)
                .cloned();
            let value = match cached {
                Some(value) => value,
                None => match env_value(declaration).map_err(|detail| jdx_err::err!(detail))? {
                    Some(value) => self.keep(declaration, value)?,
                    None => match &secret.command {
                        Some(command) => {
                            let _terminal = self.terminal.lock().await;
                            run_secret_command(declaration, command, host).await?
                        }
                        None if self.prompt => {
                            // one prompt at a time, and a host that waited
                            // takes the answer the one before it got
                            let _terminal = self.terminal.lock().await;
                            let answered = self
                                .cache
                                .lock()
                                .map_err(|_| {
                                    jdx_err::err!("bootstrap secret resolver is unavailable")
                                })?
                                .get(&declaration.name)
                                .cloned();
                            match answered {
                                Some(value) => value,
                                None => self.keep(declaration, prompt_value(declaration)?)?,
                            }
                        }
                        None => bail!(
                            "bootstrap secret '{}' is forwarded to {host}, but {} is not set on this machine",
                            declaration.name,
                            declaration.env
                        ),
                    },
                },
            };
            if value.is_empty() && !declaration.allow_empty {
                bail!(
                    "bootstrap secret '{}' ({}) must not be empty",
                    declaration.name,
                    declaration.env
                );
            }
            if value.len() > FORWARDED_VALUE_LIMIT {
                bail!(
                    "bootstrap secret '{}' ({}) is {} bytes; a forwarded value can be at most {FORWARDED_VALUE_LIMIT} bytes",
                    declaration.name,
                    declaration.env,
                    value.len()
                );
            }
            if let Some(config) = &self.config {
                let env = EnvMap::from([(declaration.env.clone(), value.clone())]);
                config.add_redactions_excluding(
                    vec![declaration.env.clone()],
                    &env,
                    &BTreeSet::new(),
                );
            }
            values.push((declaration.env.clone(), value));
        }
        Ok(values)
    }

    fn keep(&self, declaration: &SecretDeclaration, value: String) -> Result<String> {
        self.cache
            .lock()
            .map_err(|_| jdx_err::err!("bootstrap secret resolver is unavailable"))?
            .insert(declaration.name.clone(), value.clone());
        Ok(value)
    }
}

/// The declared variable's value on this machine, or `None` when it is unset,
/// or empty and the declaration does not allow that.
fn env_value(declaration: &SecretDeclaration) -> std::result::Result<Option<String>, String> {
    match std::env::var_os(&declaration.env) {
        None => Ok(None),
        Some(value) => match value.into_string() {
            Ok(value) if value.is_empty() && !declaration.allow_empty => Ok(None),
            Ok(value) => Ok(Some(value)),
            Err(_) => Err(format!(
                "{} ({}) contains non-Unicode data",
                declaration.name, declaration.env
            )),
        },
    }
}

/// Run a forwarded secret's command on this machine with the default inline
/// shell. Its standard output is the value, so it is captured and never
/// shown; standard error and input stay the terminal's, so the command can
/// report a failure or ask for a login.
async fn run_secret_command(
    declaration: &SecretDeclaration,
    command: &str,
    host: &str,
) -> Result<String> {
    use tokio::io::AsyncReadExt as _;
    let name = &declaration.name;
    let shell = mise_util::shells::default_inline_shell(&mise_settings::Settings::get())?;
    let Some((program, shell_args)) = shell.split_first() else {
        bail!("default inline shell args must not be empty");
    };
    debug!("bootstrap secret '{name}': running its command for {host}");
    let mut child = tokio::process::Command::new(program)
        .args(shell_args)
        .arg(command)
        .env("MISE_BOOTSTRAP_REMOTE_HOST", host)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| {
            jdx_err::err!(
                "bootstrap secret '{name}': failed to run its command with {program}: {err}"
            )
        })?;
    let stdout = child.stdout.take().expect("piped stdout");
    let mut output = Vec::new();
    // room for a trailing line ending, which is trimmed before the value's
    // own length is checked
    let read_limit = FORWARDED_VALUE_LIMIT + 2;
    stdout
        .take(read_limit as u64 + 1)
        .read_to_end(&mut output)
        .await?;
    if output.len() > read_limit {
        bail!(
            "bootstrap secret '{name}': its command wrote more than {FORWARDED_VALUE_LIMIT} bytes"
        );
    }
    let status = child.wait().await?;
    if !status.success() {
        bail!("bootstrap secret '{name}': its command failed with {status}");
    }
    let mut value = String::from_utf8(output).map_err(|_| {
        jdx_err::err!("bootstrap secret '{name}': its command printed non-Unicode data")
    })?;
    // like a shell's command substitution
    let trimmed = value.trim_end_matches(['\n', '\r']).len();
    value.truncate(trimmed);
    if value.is_empty() && !declaration.allow_empty {
        bail!("bootstrap secret '{name}': its command printed nothing");
    }
    if value.len() > FORWARDED_VALUE_LIMIT {
        bail!(
            "bootstrap secret '{name}': its command wrote more than {FORWARDED_VALUE_LIMIT} bytes"
        );
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn command_values_are_limited_after_trimming_the_line_ending() -> Result<()> {
        let declaration = SecretDeclaration {
            name: "token".to_string(),
            env: "MISE_TEST_UNSET_TOKEN".to_string(),
            description: None,
            allow_empty: false,
            fnox: None,
        };
        let at_limit = format!("head -c {FORWARDED_VALUE_LIMIT} /dev/zero | tr '\\0' a; echo");
        let value = run_secret_command(&declaration, &at_limit, "host").await?;
        assert_eq!(value.len(), FORWARDED_VALUE_LIMIT);
        let over = format!(
            "head -c {} /dev/zero | tr '\\0' a",
            FORWARDED_VALUE_LIMIT + 1
        );
        assert!(
            run_secret_command(&declaration, &over, "host")
                .await
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn reads_fnox_output() {
        let read = |out: &str| fnox_output("KEY", out.as_bytes().to_vec());
        assert_eq!(read("token\n").unwrap(), "token");
        assert_eq!(read("token\r\n").unwrap(), "token\r");
        assert_eq!(read("\n").unwrap(), "");
        assert!(read("").is_err());
    }

    #[test]
    fn validates_names() {
        assert!(valid_env_name("CACHE_TOKEN"));
        assert!(!valid_env_name("CACHE-TOKEN"));
        assert!(
            declaration_from_toml(
                "cache.token".to_string(),
                SecretTomlConfig::Env("CACHE_TOKEN".to_string()),
                Path::new("/project"),
            )
            .is_ok()
        );
        assert!(
            declaration_from_toml(
                "cache token".to_string(),
                SecretTomlConfig::Env("CACHE_TOKEN".to_string()),
                Path::new("/project"),
            )
            .is_err()
        );
    }

    #[test]
    fn fnox_dir_is_relative_to_the_config_root() {
        let root = std::env::temp_dir().join("mise-fnox-dir");
        let dir = |options: &str| {
            let options: SecretOptionsTomlConfig = toml::from_str(options).unwrap();
            declaration_from_toml("token".into(), SecretTomlConfig::Options(options), &root)
                .map(|declaration| declaration.fnox.unwrap().dir)
        };
        assert_eq!(dir("env = 'T'\nfnox = 'T'").unwrap(), root);
        assert_eq!(
            dir("env = 'T'\nfnox = 'T'\nfnox_dir = 'stacks/home'").unwrap(),
            root.join("stacks/home")
        );
        let absolute = std::env::temp_dir().join("elsewhere");
        assert_eq!(
            dir(&format!(
                "env = 'T'\nfnox = 'T'\nfnox_dir = '{}'",
                absolute.display()
            ))
            .unwrap(),
            absolute
        );
        assert!(dir("env = 'T'\nfnox = 'T'\nfnox_dir = ''").is_err());
        assert!(dir("env = 'T'\nfnox_dir = 'stacks/home'").is_err());
    }

    #[test]
    fn finds_deferred_placeholders() {
        let text = "a = \"‹secret:token›\"\nb = \"Bearer ‹secret:cache.token›\" # ‹secret:token›";
        assert!(has_deferred(text));
        assert_eq!(
            deferred_names(text),
            BTreeSet::from(["cache.token".to_string(), "token".to_string()])
        );
        assert!(!has_deferred("a = \"secret:token\""));
        assert!(deferred_names("a = \"‹secret:unterminated\"").is_empty());
    }

    #[test]
    fn deferred_placeholders_cover_declared_names_only() {
        let resolution = Arc::new(Mutex::new(SecretResolution {
            declarations: IndexMap::from([(
                "token".to_string(),
                SecretDeclaration {
                    name: "token".to_string(),
                    env: "TOKEN".to_string(),
                    description: None,
                    allow_empty: false,
                    fnox: None,
                },
            )]),
            ..Default::default()
        }));
        let calls = DeferredCalls::default();
        assert_eq!(
            deferred_placeholder(&resolution, &calls, "token").unwrap(),
            "‹secret:token›"
        );
        assert!(deferred_placeholder(&resolution, &calls, "other").is_err());
        assert_eq!(
            *calls.lock().unwrap(),
            BTreeMap::from([("token".into(), 1)])
        );
        assert!(resolution.lock().unwrap().values.is_empty());
    }

    #[test]
    fn counts_the_placeholders_a_filter_would_hide() {
        let text = "a = \"‹secret:token›\"\nb = \"‹secret:token›\"";
        assert_eq!(
            deferred_counts(text),
            BTreeMap::from([("token".to_string(), 2)])
        );
        // an encoded or upper-cased placeholder no longer counts
        assert!(deferred_counts("a = \"4oC5c2VjcmV0OnRva2Vu\"").is_empty());
        assert!(deferred_counts("a = \"‹SECRET:TOKEN›\"").is_empty());
    }

    #[test]
    fn renders_only_declared_secret_values() {
        let values = SecretValues::from_values([("token".to_string(), "sensitive".to_string())]);
        assert_eq!(
            values
                .render_inner(
                    None,
                    "token={{ secret(name=\"token\") }}",
                    Path::new("/tmp"),
                    Path::new("/etc/example"),
                    None,
                )
                .unwrap(),
            "token=sensitive"
        );
        assert!(
            values
                .render_inner(
                    None,
                    "{{ secret(name=\"missing\") }}",
                    Path::new("/tmp"),
                    Path::new("/etc/example"),
                    None,
                )
                .is_err()
        );
    }

    #[test]
    fn unavailable_secret_is_scoped_to_templates_that_use_it() {
        let name = "token".to_string();
        let values = SecretValues {
            resolution: Arc::new(Mutex::new(SecretResolution {
                declarations: [(
                    name.clone(),
                    SecretDeclaration {
                        name: name.clone(),
                        env: "MISE_TEST_UNAVAILABLE_SECRET".to_string(),
                        description: None,
                        allow_empty: false,
                        fnox: None,
                    },
                )]
                .into_iter()
                .collect(),
                unavailable: [(name, "token is unavailable".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            })),
            prompt: false,
        };
        assert_eq!(
            values
                .render_inner(
                    None,
                    "literal",
                    Path::new("/tmp"),
                    Path::new("/etc/static"),
                    None
                )
                .unwrap(),
            "literal"
        );
        assert!(
            values
                .render_inner(
                    None,
                    "{{ secret(name=\"token\") }}",
                    Path::new("/tmp"),
                    Path::new("/etc/secret"),
                    None,
                )
                .is_err()
        );
    }
}
