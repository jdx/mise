//! macOS user defaults (preferences) for the `[bootstrap.macos.defaults]` config section.
//!
//! Entries are read and written with Core Foundation's preferences API so
//! nested property-list values retain their types. Like `[bootstrap.packages]`
//! they are machine-global, declarative, and only ever applied when explicitly
//! requested with `mise bootstrap macos defaults apply` or `mise bootstrap`.

use indexmap::IndexMap;
pub use mise_config::defaults::{DefaultsScope, HostScope};
use serde::{Deserialize, Serialize};

mod dock;

use jdx_err::Result;

/// The host scope is part of a preference's identity.
pub(super) fn canonical_domain(domain: &str) -> &str {
    match domain {
        "-g" | "-globalDomain" => "NSGlobalDomain",
        domain => domain,
    }
}

/// A typed preference and its host scope.
#[derive(Debug, Clone, PartialEq)]
pub struct DefaultsRequest {
    /// preferences domain, e.g. "com.apple.dock" or "NSGlobalDomain"
    pub domain: String,
    pub key: String,
    /// Use the current host instead of the any-host preference scope.
    pub host: HostScope,
    /// The user's own preferences, or the machine-wide ones in /Library/Preferences.
    pub scope: DefaultsScope,
    /// A nonempty dictionary path, or None to replace the whole preference.
    pub path: Option<Vec<String>>,
    pub value: DefaultsValue,
    /// The winning friendly Dock declaration uses application identity, not raw plist equality.
    pub dock_apps: bool,
}

impl DefaultsRequest {
    pub fn display_key(&self) -> String {
        let mut key = self.key.clone();
        if let Some(path) = &self.path {
            for component in path {
                key.push('[');
                key.push_str(&serde_json::to_string(component).expect("string serialization"));
                key.push(']');
            }
        }
        key
    }

    pub fn display_domain(&self) -> String {
        match (self.scope, self.host) {
            (DefaultsScope::System, _) => format!("{} (system)", self.domain),
            (DefaultsScope::User, HostScope::Current) => format!("{} (current host)", self.domain),
            (DefaultsScope::User, HostScope::Any) => self.domain.clone(),
        }
    }

    /// Whether writing this preference needs root.
    pub fn is_system(&self) -> bool {
        self.scope == DefaultsScope::System
    }

    /// Whether an app reads this preference only when it starts, so a write
    /// takes effect after the app relaunches: the Dock, Finder and menu bar
    /// domains, and `NSGlobalDomain`, which every app reads at launch. Other
    /// domains, such as `com.apple.screensaver`, are read when they are used,
    /// and a machine-wide preference is read by the system, not a running app.
    pub fn needs_relaunch(&self) -> bool {
        self.scope == DefaultsScope::User
            && (canonical_domain(&self.domain) == "NSGlobalDomain"
                || self.relaunch_process().is_some())
    }

    /// The process `killall` restarts so it reads this preference.
    pub fn relaunch_process(&self) -> Option<&'static str> {
        if self.scope != DefaultsScope::User {
            return None;
        }
        RELAUNCH_PROCESSES
            .iter()
            .find(|(domain, _)| *domain == canonical_domain(&self.domain))
            .map(|(_, process)| *process)
    }
}

/// Domains whose process caches preferences until it restarts, and that process.
const RELAUNCH_PROCESSES: &[(&str, &str)] = &[
    ("com.apple.dock", "Dock"),
    ("com.apple.finder", "Finder"),
    ("com.apple.systemuiserver", "SystemUIServer"),
    ("com.apple.menuextra.clock", "SystemUIServer"),
];

/// What to tell the user to relaunch after writing `written`, or None when no
/// written preference needs a relaunch.
pub fn relaunch_hint(written: &[DefaultsRequest]) -> Option<String> {
    let mut processes: Vec<&str> = vec![];
    for process in written.iter().filter_map(DefaultsRequest::relaunch_process) {
        if !processes.contains(&process) {
            processes.push(process);
        }
    }
    // a global default is read by every app, which no single killall covers
    let global = written
        .iter()
        .any(|request| request.needs_relaunch() && request.relaunch_process().is_none());
    match (processes.is_empty(), global) {
        (true, false) => None,
        (true, true) => Some("relaunch apps to pick up changed global macOS defaults".to_string()),
        (false, false) => Some(format!(
            "relaunch apps that read changed macOS defaults (`killall {}`)",
            processes.join(" ")
        )),
        (false, true) => Some(format!(
            "relaunch apps to pick up changed global macOS defaults, starting with `killall {}`",
            processes.join(" ")
        )),
    }
}

/// One machine-wide preference for the privileged helper to write: the whole
/// value of `key`, as an XML property list, already patched where a `path`
/// selected part of it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SystemPreference {
    pub key: String,
    pub xml: String,
}

impl std::fmt::Display for DefaultsRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} = {}",
            self.display_domain(),
            self.display_key(),
            self.value
        )
    }
}

/// Property-list values that mise can write and verify. TOML arrays and tables
/// are converted recursively, preserving the types of nested values.
#[derive(Debug, Clone, PartialEq)]
pub enum DefaultsValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<Self>),
    Dict(IndexMap<String, Self>),
}

impl DefaultsValue {
    pub(crate) fn from_toml(value: &toml::Value) -> Option<Self> {
        match value {
            toml::Value::Boolean(b) => Some(Self::Bool(*b)),
            toml::Value::Integer(i) => Some(Self::Int(*i)),
            toml::Value::Float(f) => Some(Self::Float(*f)),
            toml::Value::String(s) => Some(Self::Str(s.clone())),
            toml::Value::Array(values) => values
                .iter()
                .map(Self::from_toml)
                .collect::<Option<Vec<_>>>()
                .map(Self::Array),
            toml::Value::Table(values) => values
                .iter()
                .map(|(key, value)| Some((key.clone(), Self::from_toml(value)?)))
                .collect::<Option<IndexMap<_, _>>>()
                .map(Self::Dict),
            toml::Value::Datetime(_) => None,
        }
    }

    /// A copy-pasteable `defaults write` suffix for scalar values. The CLI
    /// cannot safely represent nested typed property-list values.
    fn write_args(&self) -> Option<Vec<String>> {
        match self {
            Self::Bool(b) => Some(vec!["-bool".into(), b.to_string()]),
            Self::Int(i) => Some(vec!["-int".into(), i.to_string()]),
            Self::Float(f) => Some(vec!["-float".into(), f.to_string()]),
            Self::Str(s) => Some(vec!["-string".into(), s.clone()]),
            Self::Array(_) | Self::Dict(_) => None,
        }
    }

    pub(crate) fn to_plist(&self) -> plist::Value {
        match self {
            Self::Bool(value) => plist::Value::Boolean(*value),
            Self::Int(value) => plist::Value::Integer((*value).into()),
            Self::Float(value) => plist::Value::Real(*value),
            Self::Str(value) => plist::Value::String(value.clone()),
            Self::Array(values) => plist::Value::Array(values.iter().map(Self::to_plist).collect()),
            Self::Dict(values) => {
                let mut dict = plist::Dictionary::new();
                for (key, value) in values {
                    dict.insert(key.clone(), value.to_plist());
                }
                plist::Value::Dictionary(dict)
            }
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Bool(b) => (*b).into(),
            Self::Int(i) => (*i).into(),
            Self::Float(f) => (*f).into(),
            Self::Str(s) => s.clone().into(),
            Self::Array(values) => values.iter().map(Self::to_json).collect::<Vec<_>>().into(),
            Self::Dict(values) => values
                .iter()
                .map(|(key, value)| (key.clone(), value.to_json()))
                .collect::<serde_json::Map<_, _>>()
                .into(),
        }
    }

    fn matches(&self, current: &plist::Value) -> bool {
        match (self, current) {
            (Self::Bool(expected), plist::Value::Boolean(current)) => expected == current,
            (Self::Int(expected), plist::Value::Integer(current)) => {
                current.as_signed() == Some(*expected)
            }
            (Self::Float(expected), plist::Value::Real(current)) => {
                (current - expected).abs() < 1e-9
            }
            (Self::Str(expected), plist::Value::String(current)) => expected == current,
            (Self::Array(expected), plist::Value::Array(current)) => {
                expected.len() == current.len()
                    && expected
                        .iter()
                        .zip(current)
                        .all(|(expected, current)| expected.matches(current))
            }
            (Self::Dict(expected), plist::Value::Dictionary(current)) => {
                expected.len() == current.len()
                    && expected.iter().all(|(key, expected)| {
                        current
                            .get(key)
                            .is_some_and(|current| expected.matches(current))
                    })
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for DefaultsValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bool(b) => write!(f, "{b}"),
            Self::Int(i) => write!(f, "{i}"),
            Self::Float(v) => write!(f, "{v}"),
            Self::Str(s) => write!(f, "{s}"),
            Self::Array(_) | Self::Dict(_) => write!(f, "{}", self.to_json()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DefaultsState {
    /// current value matches the config
    Set,
    /// a value exists but differs from the config (in value or type)
    Differs { current: String },
    /// the key is not set in this domain
    Unset,
}

#[derive(Debug, Clone)]
pub struct DefaultsStatus {
    pub request: DefaultsRequest,
    pub state: DefaultsState,
}

pub fn is_available() -> bool {
    cfg!(target_os = "macos")
}

pub fn unavailable_reason() -> String {
    "only available on macos".to_string()
}

/// Query the current state of each entry. Side-effect free.
pub async fn status(requests: &[DefaultsRequest]) -> Result<Vec<DefaultsStatus>> {
    validate_requests(requests)?;
    let requests = requests.to_vec();
    tokio::task::spawn_blocking(move || status_sync(&requests)).await?
}

fn status_sync(requests: &[DefaultsRequest]) -> Result<Vec<DefaultsStatus>> {
    let mut out = vec![];
    for req in requests {
        let current = match req.scope {
            DefaultsScope::User => read(&req.domain, &req.key, req.host)?,
            DefaultsScope::System => read_system(&req.domain, &req.key)?,
        };
        let current = selected_value(current.as_ref(), req)?;
        let state = match current {
            Some(current) => {
                let matches = if req.dock_apps {
                    dock::matches(&req.value, current)?
                } else {
                    req.value.matches(current)
                };
                if matches {
                    DefaultsState::Set
                } else {
                    DefaultsState::Differs {
                        current: display_difference(&req.value, current),
                    }
                }
            }
            None => DefaultsState::Unset,
        };
        out.push(DefaultsStatus {
            request: req.clone(),
            state,
        });
    }
    Ok(out)
}

/// A domain whose sandbox container could not be written, which takes a person to
/// fix: by granting the terminal Full Disk Access, or by opening an app that has no
/// container yet.
#[derive(Debug)]
pub struct UnwrittenDomain {
    pub domain: String,
    pub host: HostScope,
    pub keys: Vec<String>,
    pub error: jdx_err::Report,
}

impl UnwrittenDomain {
    /// Whether this failure left `request` unwritten.
    pub fn covers(&self, request: &DefaultsRequest) -> bool {
        !request.is_system()
            && canonical_domain(&request.domain) == self.domain
            && request.host == self.host
    }
}

/// Write the given entries (already filtered to unset/differing ones).
///
/// A sandbox container that cannot be written, or a sandboxed app that has no
/// container yet, does not stop the other entries:
/// its domain is returned for the caller to report. Any other failure is an error.
pub async fn apply(requests: &[DefaultsRequest], dry_run: bool) -> Result<Vec<UnwrittenDomain>> {
    validate_requests(requests)?;
    // what a dry run shows would be left unwritten, as apply would leave it
    let mut uncontained = IndexMap::<(String, HostScope), UnwrittenDomain>::new();
    for req in requests {
        if dry_run {
            let error = match req.scope {
                DefaultsScope::User => uncontained_error_for(&req.domain, req.host)?,
                DefaultsScope::System => None,
            };
            if let Some(error) = error {
                let domain = canonical_domain(&req.domain).to_string();
                uncontained
                    .entry((domain.clone(), req.host))
                    .or_insert_with(|| {
                        warn!("defaults: {error}");
                        UnwrittenDomain {
                            domain,
                            host: req.host,
                            keys: vec![],
                            error,
                        }
                    })
                    .keys
                    .push(req.key.clone());
                continue;
            }
            if let Some(write_args) = req.value.write_args().filter(|_| req.path.is_none()) {
                let (domain, host) = match req.scope {
                    DefaultsScope::User => command_target(&req.domain, req.host)?,
                    DefaultsScope::System => (system_plist(&req.domain), HostScope::Any),
                };
                let mut args = vec![];
                if req.is_system() {
                    args.push("defaults".to_string());
                }
                if host == HostScope::Current {
                    args.push("-currentHost".to_string());
                }
                args.extend(["write".to_string(), domain, req.key.clone()]);
                args.extend(write_args);
                if req.is_system() {
                    miseprintln!("sudo {}", shell_words::join(&args));
                } else {
                    miseprintln!("defaults {}", shell_words::join(&args));
                }
            } else {
                miseprintln!("macOS preference {req}");
            }
            continue;
        }
        debug!("setting macOS preference {req}");
    }
    if dry_run {
        return Ok(uncontained.into_values().collect());
    }
    let mut unwritten = vec![];
    let (system, user): (Vec<_>, Vec<_>) =
        requests.iter().cloned().partition(|req| req.is_system());
    if !user.is_empty() {
        unwritten = tokio::task::spawn_blocking(move || write_all(&user)).await??;
    }
    if !system.is_empty() {
        tokio::task::spawn_blocking(move || write_system(&system)).await??;
    }
    Ok(unwritten)
}

/// The plist `defaults` names for a machine-wide domain, without `.plist`.
fn system_plist(domain: &str) -> String {
    match canonical_domain(domain) {
        "NSGlobalDomain" => "/Library/Preferences/.GlobalPreferences".to_string(),
        domain => format!("/Library/Preferences/{domain}"),
    }
}

/// Prepare the machine-wide values as the current user, who can read them,
/// and have the privileged helper write them.
fn write_system(requests: &[DefaultsRequest]) -> Result<()> {
    let writes = prepare_writes(requests, |domain, key, _| read_system(domain, key))?;
    let mut by_domain: IndexMap<String, Vec<SystemPreference>> = IndexMap::new();
    for ((domain, key, _), value) in writes {
        let mut xml = Vec::new();
        plist::to_writer_xml(&mut xml, &value)?;
        by_domain.entry(domain).or_default().push(SystemPreference {
            key,
            xml: String::from_utf8(xml)?,
        });
    }
    let actions =
        by_domain
            .into_iter()
            .map(|(domain, values)| {
                crate::managed_files::PrivilegedAction::WriteSystemPreferences { domain, values }
            })
            .collect();
    crate::managed_files::PrivilegedPlan { actions }.run()
}

/// Write machine-wide preferences. Runs in the privileged helper, as root.
pub(crate) fn write_system_preferences(domain: &str, values: &[SystemPreference]) -> Result<()> {
    validate_system_domain(domain)?;
    let values = values
        .iter()
        .map(|value| {
            Ok((
                value.key.clone(),
                plist::Value::from_reader_xml(value.xml.as_bytes())?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    write_system_values(domain, &values)
}

/// A machine-wide domain is a bundle identifier or `NSGlobalDomain`, never a path.
fn validate_system_domain(domain: &str) -> Result<()> {
    jdx_err::ensure!(
        !domain.is_empty()
            && !domain.starts_with('.')
            && !domain.contains('/')
            && !domain.contains(".."),
        "invalid system preferences domain: {domain}"
    );
    Ok(())
}

/// Reject conflicting ownership before inspecting or writing preferences.
fn validate_requests(requests: &[DefaultsRequest]) -> Result<()> {
    for (i, request) in requests.iter().enumerate() {
        if request.is_system() {
            jdx_err::ensure!(
                request.host == HostScope::Any,
                "system preferences do not support host = \"current\": {request}"
            );
            jdx_err::ensure!(
                !request.dock_apps,
                "Dock applications are per-user preferences: {request}"
            );
            validate_system_domain(&request.domain)?;
        }
        if request.dock_apps {
            dock::paths(&request.value)?;
        }
        if let Some(path) = &request.path {
            jdx_err::ensure!(
                !path.is_empty(),
                "defaults patch path must not be empty: {request}"
            );
        }
        for other in &requests[..i] {
            if canonical_domain(&request.domain) != canonical_domain(&other.domain)
                || request.key != other.key
                || request.host != other.host
                || request.scope != other.scope
            {
                continue;
            }
            let overlaps = match (&request.path, &other.path) {
                (None, None) => false, // Preserve existing whole-value declarations.
                (Some(a), Some(b)) => a.starts_with(b) || b.starts_with(a),
                _ => true,
            };
            jdx_err::ensure!(
                !overlaps,
                "overlapping macOS defaults declarations: {other}; {request}"
            );
        }
    }
    Ok(())
}

fn selected_value<'a>(
    mut current: Option<&'a plist::Value>,
    request: &DefaultsRequest,
) -> Result<Option<&'a plist::Value>> {
    if let Some(path) = &request.path {
        for component in path {
            current = match current {
                Some(plist::Value::Dictionary(dict)) => dict.get(component),
                None => return Ok(None),
                Some(_) => {
                    jdx_err::bail!("expected dictionary along defaults patch path: {request}")
                }
            };
        }
    }
    Ok(current)
}

fn patch_value(current: &mut plist::Value, path: &[String], value: plist::Value) -> Result<()> {
    let Some((key, rest)) = path.split_first() else {
        jdx_err::bail!("defaults patch path must not be empty");
    };
    let dict = current
        .as_dictionary_mut()
        .ok_or_else(|| jdx_err::err!("expected dictionary along defaults patch path"))?;
    if rest.is_empty() {
        dict.insert(key.clone(), value);
    } else {
        if !dict.contains_key(key) {
            dict.insert(
                key.clone(),
                plist::Value::Dictionary(plist::Dictionary::new()),
            );
        }
        patch_value(
            dict.get_mut(key).expect("dictionary entry inserted"),
            rest,
            value,
        )?;
    }
    Ok(())
}

/// Prepare every value before writing, including all patches of the same key.
fn prepare_writes(
    requests: &[DefaultsRequest],
    mut read: impl FnMut(&str, &str, HostScope) -> Result<Option<plist::Value>>,
) -> Result<IndexMap<(String, String, HostScope), plist::Value>> {
    validate_requests(requests)?;
    let mut writes = IndexMap::new();
    for request in requests {
        let domain = canonical_domain(&request.domain);
        let key = (domain.to_string(), request.key.clone(), request.host);
        if request.dock_apps {
            let current = read(domain, &request.key, request.host)?;
            writes.insert(key, dock::reconcile(&request.value, current.as_ref())?);
        } else if let Some(path) = &request.path {
            if !writes.contains_key(&key) {
                let current = read(domain, &request.key, request.host)?
                    .unwrap_or_else(|| plist::Value::Dictionary(plist::Dictionary::new()));
                writes.insert(key.clone(), current);
            }
            patch_value(
                writes.get_mut(&key).expect("preference inserted"),
                path,
                request.value.to_plist(),
            )
            .map_err(|err| jdx_err::err!("{request}: {err}"))?;
        } else {
            writes.insert(key, request.value.to_plist());
        }
    }
    Ok(writes)
}

fn display_difference(expected: &DefaultsValue, current: &plist::Value) -> String {
    let expected_type = match expected {
        DefaultsValue::Bool(_) => "boolean",
        DefaultsValue::Int(_) => "integer",
        DefaultsValue::Float(_) => "real",
        DefaultsValue::Str(_) => "string",
        DefaultsValue::Array(_) => "array",
        DefaultsValue::Dict(_) => "dictionary",
    };
    let current_type = plist_type(current);
    let value = display_plist(current);
    if expected_type == current_type {
        value
    } else {
        format!("{value} ({current_type}; expected {expected_type})")
    }
}

fn plist_type(value: &plist::Value) -> &'static str {
    match value {
        plist::Value::Boolean(_) => "boolean",
        plist::Value::Integer(_) => "integer",
        plist::Value::Real(_) => "real",
        plist::Value::String(_) => "string",
        plist::Value::Array(_) => "array",
        plist::Value::Dictionary(_) => "dictionary",
        plist::Value::Data(_) => "data",
        plist::Value::Date(_) => "date",
        plist::Value::Uid(_) => "uid",
        _ => "unknown",
    }
}

fn display_plist(value: &plist::Value) -> String {
    match value {
        plist::Value::Boolean(value) => value.to_string(),
        plist::Value::Integer(value) => value
            .as_signed()
            .map(|value| value.to_string())
            .or_else(|| value.as_unsigned().map(|value| value.to_string()))
            .unwrap_or_else(|| format!("{value:?}")),
        plist::Value::Real(value) => value.to_string(),
        plist::Value::String(value) => value.clone(),
        plist::Value::Array(values) => plist_to_json(value)
            .map(|value| value.to_string())
            .unwrap_or_else(|| format!("array ({} items)", values.len())),
        plist::Value::Dictionary(values) => plist_to_json(value)
            .map(|value| value.to_string())
            .unwrap_or_else(|| format!("dictionary ({} entries)", values.len())),
        plist::Value::Data(value) => format!("data ({} bytes)", value.len()),
        plist::Value::Date(value) => format!("{value:?}"),
        plist::Value::Uid(value) => format!("{value:?}"),
        _ => format!("{value:?}"),
    }
}

fn plist_to_json(value: &plist::Value) -> Option<serde_json::Value> {
    match value {
        plist::Value::Boolean(value) => Some((*value).into()),
        plist::Value::Integer(value) => value
            .as_signed()
            .map(Into::into)
            .or_else(|| value.as_unsigned().map(Into::into)),
        plist::Value::Real(value) => Some((*value).into()),
        plist::Value::String(value) => Some(value.clone().into()),
        plist::Value::Array(values) => values
            .iter()
            .map(plist_to_json)
            .collect::<Option<Vec<_>>>()
            .map(Into::into),
        plist::Value::Dictionary(values) => values
            .iter()
            .map(|(key, value)| Some((key.clone(), plist_to_json(value)?)))
            .collect::<Option<serde_json::Map<_, _>>>()
            .map(Into::into),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn read(domain: &str, key: &str, host: HostScope) -> Result<Option<plist::Value>> {
    macos::read(domain, key, host)
}

#[cfg(not(target_os = "macos"))]
fn read(_domain: &str, _key: &str, _host: HostScope) -> Result<Option<plist::Value>> {
    Ok(None)
}

/// Read a machine-wide preference, from /Library/Preferences.
#[cfg(target_os = "macos")]
pub(crate) fn read_system(domain: &str, key: &str) -> Result<Option<plist::Value>> {
    macos::read_system(domain, key)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn read_system(_domain: &str, _key: &str) -> Result<Option<plist::Value>> {
    Ok(None)
}

#[cfg(target_os = "macos")]
fn write_system_values(domain: &str, values: &[(String, plist::Value)]) -> Result<()> {
    macos::write_system(domain, values)
}

#[cfg(not(target_os = "macos"))]
fn write_system_values(_domain: &str, _values: &[(String, plist::Value)]) -> Result<()> {
    jdx_err::bail!("system preferences are only supported on macOS")
}

/// The domain and host scope a `defaults` command needs to reach the plist `apply` writes.
#[cfg(target_os = "macos")]
fn command_target(domain: &str, host: HostScope) -> Result<(String, HostScope)> {
    macos::command_target(domain, host)
}

/// Why `domain` cannot be written yet, when it belongs to a sandboxed app that has
/// no container.
#[cfg(target_os = "macos")]
fn uncontained_error_for(domain: &str, host: HostScope) -> Result<Option<jdx_err::Report>> {
    macos::uncontained_error_for(domain, host)
}

#[cfg(not(target_os = "macos"))]
fn uncontained_error_for(_domain: &str, _host: HostScope) -> Result<Option<jdx_err::Report>> {
    Ok(None)
}

#[cfg(not(target_os = "macos"))]
fn command_target(domain: &str, host: HostScope) -> Result<(String, HostScope)> {
    Ok((domain.to_string(), host))
}

#[cfg(target_os = "macos")]
fn write_all(requests: &[DefaultsRequest]) -> Result<Vec<UnwrittenDomain>> {
    macos::write_all(requests)
}

#[cfg(not(target_os = "macos"))]
fn write_all(_requests: &[DefaultsRequest]) -> Result<Vec<UnwrittenDomain>> {
    Ok(vec![])
}

/// The plist (without `.plist`) a sandboxed app reads a domain from, or None when the
/// domain has no container. Sandboxed apps keep preferences in their container, which
/// Core Foundation resolves only for the app itself, so other processes must address
/// the plist by path, as `defaults` does.
#[cfg(any(target_os = "macos", test))]
fn container_plist(
    home: &std::path::Path,
    domain: &str,
    host: HostScope,
) -> Result<Option<std::path::PathBuf>> {
    if domain.is_empty() || domain.starts_with('.') || domain.contains('/') {
        return Ok(None);
    }
    // Check the container itself, not its plist: an app that has never saved a
    // preference has no plist yet, and privacy protection may hide the container's
    // contents. Writing a protected container then fails instead of falling back to a
    // plist the app never reads.
    let container = home.join("Library/Containers").join(domain);
    match std::fs::metadata(&container) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(None),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(err) => {
            return Err(jdx_err::err!(
                "cannot inspect the sandbox container {}: {err}",
                container.display()
            ));
        }
    }
    let prefs = container.join("Data/Library/Preferences");
    // Core Foundation appends the host UUID to a path in a ByHost folder, as it does
    // for current-host preferences under ~/Library/Preferences.
    Ok(Some(match host {
        HostScope::Any => prefs.join(domain),
        HostScope::Current => prefs.join("ByHost").join(domain),
    }))
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use core_foundation::base::TCFType;
    use core_foundation::data::CFData;
    use core_foundation::propertylist::{CFPropertyList, create_data, create_with_data};
    use core_foundation::string::CFString;
    use core_foundation_sys::preferences::{
        CFPreferencesCopyValue, CFPreferencesSetValue, CFPreferencesSynchronize,
        kCFPreferencesAnyApplication, kCFPreferencesAnyHost, kCFPreferencesAnyUser,
        kCFPreferencesCurrentHost, kCFPreferencesCurrentUser,
    };
    use core_foundation_sys::propertylist::{
        kCFPropertyListImmutable, kCFPropertyListXMLFormat_v1_0,
    };

    fn host_id(host: HostScope) -> core_foundation_sys::string::CFStringRef {
        unsafe {
            match host {
                HostScope::Any => kCFPreferencesAnyHost,
                HostScope::Current => kCFPreferencesCurrentHost,
            }
        }
    }

    /// Where Core Foundation should read and write a domain's preferences.
    struct Location {
        /// Owns the string `application` points into.
        _application: Option<CFString>,
        application: core_foundation_sys::string::CFStringRef,
        /// The current user, or any user for the machine-wide preferences.
        user: core_foundation_sys::string::CFStringRef,
        host: core_foundation_sys::string::CFStringRef,
        /// The sandbox container plist (without `.plist`), if the domain has one.
        container: Option<std::path::PathBuf>,
        /// The installed sandboxed app whose domain this is, when the app has no
        /// container yet. Its preferences cannot be read or written until it has one.
        uncontained_app: Option<std::path::PathBuf>,
    }

    /// The machine-wide preferences of a domain: any user on any host, which
    /// Core Foundation keeps in /Library/Preferences.
    fn locate_system(domain: &str) -> Location {
        let (application, owned) = if canonical_domain(domain) == "NSGlobalDomain" {
            (unsafe { kCFPreferencesAnyApplication }, None)
        } else {
            let application = CFString::new(domain);
            (application.as_concrete_TypeRef(), Some(application))
        };
        Location {
            _application: owned,
            application,
            user: unsafe { kCFPreferencesAnyUser },
            host: unsafe { kCFPreferencesAnyHost },
            container: None,
            uncontained_app: None,
        }
    }

    pub(super) fn read_system(domain: &str, key: &str) -> Result<Option<plist::Value>> {
        read_at(&locate_system(domain), key)
    }

    pub(super) fn write_system(domain: &str, values: &[(String, plist::Value)]) -> Result<()> {
        let location = locate_system(domain);
        for (key, value) in values {
            set(&location, key, value)?;
        }
        synchronize(&location, domain)
    }

    fn locate(domain: &str, host: HostScope) -> Result<Location> {
        locate_in(&preferences_home(), domain, host)
    }

    fn locate_in(home: &std::path::Path, domain: &str, host: HostScope) -> Result<Location> {
        if canonical_domain(domain) == "NSGlobalDomain" {
            return Ok(Location {
                _application: None,
                application: unsafe { kCFPreferencesAnyApplication },
                user: unsafe { kCFPreferencesCurrentUser },
                host: host_id(host),
                container: None,
                uncontained_app: None,
            });
        }
        let container = container_plist(home, domain, host)?;
        // Without a container, Core Foundation would use ~/Library/Preferences, which a
        // sandboxed app never reads.
        let uncontained_app = match container {
            Some(_) => None,
            None => sandboxed_app(domain),
        };
        // A container path already selects the ByHost folder for current-host entries.
        let (application, host) = match &container {
            Some(path) => (
                CFString::new(&path.to_string_lossy()),
                host_id(HostScope::Any),
            ),
            None => (CFString::new(domain), host_id(host)),
        };
        Ok(Location {
            application: application.as_concrete_TypeRef(),
            _application: Some(application),
            user: unsafe { kCFPreferencesCurrentUser },
            host,
            container,
            uncontained_app,
        })
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn LSCopyApplicationURLsForBundleIdentifier(
            bundle_id: core_foundation_sys::string::CFStringRef,
            error: *mut core_foundation_sys::error::CFErrorRef,
        ) -> core_foundation_sys::array::CFArrayRef;
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecCodeInfoEntitlementsDict: core_foundation_sys::string::CFStringRef;
        fn SecStaticCodeCreateWithPath(
            path: core_foundation_sys::url::CFURLRef,
            flags: u32,
            code: *mut core_foundation_sys::base::CFTypeRef,
        ) -> i32;
        fn SecCodeCopySigningInformation(
            code: core_foundation_sys::base::CFTypeRef,
            flags: u32,
            information: *mut core_foundation_sys::dictionary::CFDictionaryRef,
        ) -> i32;
    }

    /// `kSecCSSigningInformation | kSecCSRequirementInformation`, which includes the
    /// entitlements.
    const SIGNING_AND_REQUIREMENT_INFORMATION: u32 = (1 << 1) | (1 << 2);

    /// The app Launch Services would open for the bundle identifier `domain`, if that
    /// app has the App Sandbox entitlement. Anything that cannot be determined counts
    /// as not sandboxed, which keeps the preferences in ~/Library/Preferences.
    pub(super) fn sandboxed_app(domain: &str) -> Option<std::path::PathBuf> {
        // whether an app is sandboxed does not change during a run, and status and
        // apply look up every key of a domain
        static APPS: std::sync::LazyLock<
            std::sync::Mutex<std::collections::HashMap<String, Option<std::path::PathBuf>>>,
        > = std::sync::LazyLock::new(Default::default);
        let mut apps = APPS.lock().unwrap_or_else(|err| err.into_inner());
        apps.entry(domain.to_string())
            .or_insert_with(|| find_sandboxed_app(domain))
            .clone()
    }

    fn find_sandboxed_app(domain: &str) -> Option<std::path::PathBuf> {
        use core_foundation::array::CFArray;
        use core_foundation::url::CFURL;
        let id = CFString::new(domain);
        let urls = unsafe {
            LSCopyApplicationURLsForBundleIdentifier(id.as_concrete_TypeRef(), std::ptr::null_mut())
        };
        if urls.is_null() {
            return None;
        }
        let urls: CFArray<CFURL> = unsafe { CFArray::wrap_under_create_rule(urls) };
        // the first is the best match since macOS 10.15
        let app = urls.get(0)?;
        let sandboxed = entitlements(&app)?
            .as_dictionary()?
            .get("com.apple.security.app-sandbox")?
            .as_boolean()?;
        sandboxed.then(|| app.to_path()).flatten()
    }

    fn entitlements(app: &core_foundation::url::CFURL) -> Option<plist::Value> {
        use core_foundation::base::CFType;
        use core_foundation::dictionary::CFDictionary;
        let mut code = std::ptr::null();
        let status =
            unsafe { SecStaticCodeCreateWithPath(app.as_concrete_TypeRef(), 0, &mut code) };
        if status != 0 || code.is_null() {
            return None;
        }
        let code = unsafe { CFType::wrap_under_create_rule(code) };
        let mut information = std::ptr::null();
        let status = unsafe {
            SecCodeCopySigningInformation(
                code.as_CFTypeRef(),
                SIGNING_AND_REQUIREMENT_INFORMATION,
                &mut information,
            )
        };
        if status != 0 || information.is_null() {
            return None;
        }
        let information: CFDictionary =
            unsafe { CFDictionary::wrap_under_create_rule(information) };
        let key = unsafe { kSecCodeInfoEntitlementsDict };
        let entitlements = *information.find(key.cast())?;
        to_plist(entitlements).ok()
    }

    pub(super) fn uncontained_error_for(
        domain: &str,
        host: HostScope,
    ) -> Result<Option<jdx_err::Report>> {
        Ok(locate(domain, host)?
            .uncontained_app
            .map(|app| uncontained_error(domain, &app)))
    }

    /// `defaults` passes a path domain to Core Foundation as `apply` does, so a container
    /// entry is printed as its plist path in the any-host scope.
    pub(super) fn command_target(domain: &str, host: HostScope) -> Result<(String, HostScope)> {
        Ok(match locate(domain, host)?.container {
            Some(path) => (path.to_string_lossy().into_owned(), HostScope::Any),
            None => (domain.to_string(), host),
        })
    }

    /// The home folder Core Foundation keeps preferences under. Like Core Foundation, this
    /// ignores `$HOME` and uses `CFFIXED_USER_HOME` or the account's home folder.
    pub(super) fn preferences_home() -> std::path::PathBuf {
        if let Some(home) = std::env::var_os("CFFIXED_USER_HOME").filter(|home| !home.is_empty()) {
            return home.into();
        }
        mise_util::unix_accounts::user_by_uid(nix::unistd::getuid())
            .ok()
            .flatten()
            .map(|user| user.dir)
            .unwrap_or_else(|| mise_util::dirs::HOME.to_path_buf())
    }

    /// The hardware UUID that names this Mac's ByHost preference files.
    #[cfg(test)]
    pub(super) fn host_uuid() -> Result<String> {
        let mut id = [0u8; 16];
        let wait = nix::libc::timespec {
            tv_sec: 5,
            tv_nsec: 0,
        };
        if unsafe { nix::libc::gethostuuid(id.as_mut_ptr(), &wait) } != 0 {
            return Err(jdx_err::err!(
                "failed to read the host UUID: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(uuid::Uuid::from_bytes(id)
            .hyphenated()
            .encode_upper(&mut uuid::Uuid::encode_buffer())
            .to_string())
    }

    pub(super) fn read(domain: &str, key: &str, host: HostScope) -> Result<Option<plist::Value>> {
        read_at(&locate(domain, host)?, key)
    }

    fn read_at(location: &Location, key: &str) -> Result<Option<plist::Value>> {
        // nothing the app reads exists yet
        if location.uncontained_app.is_some() {
            return Ok(None);
        }
        let key = CFString::new(key);
        let value = unsafe {
            CFPreferencesCopyValue(
                key.as_concrete_TypeRef(),
                location.application,
                location.user,
                location.host,
            )
        };
        if value.is_null() {
            return Ok(None);
        }
        let value = unsafe { CFPropertyList::wrap_under_create_rule(value) };
        Ok(Some(to_plist(value.as_CFTypeRef())?))
    }

    fn to_plist(value: core_foundation_sys::base::CFTypeRef) -> Result<plist::Value> {
        let data = create_data(value, kCFPropertyListXMLFormat_v1_0)
            .map_err(|err| jdx_err::err!("failed to serialize macOS preference: {err}"))?;
        Ok(plist::Value::from_reader_xml(data.bytes())?)
    }

    /// A container's folder must exist first: see `create_container_folder`.
    fn set(location: &Location, key: &str, value: &plist::Value) -> Result<()> {
        let mut xml = Vec::new();
        plist::to_writer_xml(&mut xml, value)?;
        let data = CFData::from_buffer(&xml);
        let (value, _) = create_with_data(data, kCFPropertyListImmutable)
            .map_err(|err| jdx_err::err!("failed to parse macOS preference: {err}"))?;
        let value = unsafe { CFPropertyList::wrap_under_create_rule(value) };
        let key = CFString::new(key);
        unsafe {
            CFPreferencesSetValue(
                key.as_concrete_TypeRef(),
                value.as_CFTypeRef(),
                location.application,
                location.user,
                location.host,
            );
        }
        Ok(())
    }

    /// A container that has never saved a preference, or a ByHost one, may not have
    /// its folder yet.
    fn create_container_folder(location: &Location, domain: &str) -> Result<()> {
        if let Some(parent) = location.container.as_deref().and_then(|path| path.parent()) {
            std::fs::create_dir_all(parent).map_err(|err| container_error(domain, err))?;
        }
        Ok(())
    }

    fn synchronize(location: &Location, domain: &str) -> Result<()> {
        unsafe {
            if CFPreferencesSynchronize(location.application, location.user, location.host) == 0 {
                if location.container.is_some() {
                    jdx_err::bail!(
                        "failed to synchronize macOS preference domain {domain}; writing a sandboxed app's container may require Full Disk Access for your terminal"
                    );
                }
                jdx_err::bail!("failed to synchronize macOS preference domain {domain}");
            }
        }
        Ok(())
    }

    fn container_error(domain: &str, err: std::io::Error) -> jdx_err::Report {
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            jdx_err::err!(
                "cannot write the sandbox container for {domain}: {err}; grant your terminal Full Disk Access in System Settings > Privacy & Security"
            )
        } else {
            jdx_err::err!("cannot write the sandbox container for {domain}: {err}")
        }
    }

    pub(super) fn write_all(requests: &[DefaultsRequest]) -> Result<Vec<UnwrittenDomain>> {
        write_all_in(&preferences_home(), requests)
    }

    pub(super) fn write_all_in(
        home: &std::path::Path,
        requests: &[DefaultsRequest],
    ) -> Result<Vec<UnwrittenDomain>> {
        // Resolve each domain once, so an app creating its container during apply
        // cannot split a read, write, and synchronize across two plists.
        let mut locations = IndexMap::new();
        let writes = prepare_writes(requests, |domain, key, host| {
            read_at(located(&mut locations, home, domain, host)?, key)
        })?;
        let mut failed = IndexMap::new();
        for ((domain, key, host), value) in &writes {
            let id = (domain.clone(), *host);
            if failed.contains_key(&id) {
                continue;
            }
            let location = located(&mut locations, home, domain, *host)?;
            if let Some(app) = &location.uncontained_app {
                defer(&mut failed, id, uncontained_error(domain, app));
                continue;
            }
            // only a container has a folder to create
            if let Err(err) = create_container_folder(location, domain) {
                defer(&mut failed, id, err);
                continue;
            }
            set(location, key, value)?;
        }
        for (id, location) in &locations {
            if failed.contains_key(id) {
                continue;
            }
            if let Err(err) = synchronize(location, &id.0) {
                if location.container.is_none() {
                    return Err(err);
                }
                defer(&mut failed, id.clone(), err);
            }
        }
        Ok(failed
            .into_iter()
            .map(|((domain, host), error)| UnwrittenDomain {
                keys: writes
                    .keys()
                    .filter(|(d, _, h)| *d == domain && *h == host)
                    .map(|(_, key, _)| key.clone())
                    .collect(),
                domain,
                host,
                error,
            })
            .collect())
    }

    /// Keep a container's failure for the caller. It is warned about here too, since a
    /// later write that fails ends the run without reaching the caller.
    fn defer(
        failed: &mut IndexMap<(String, HostScope), jdx_err::Report>,
        id: (String, HostScope),
        err: jdx_err::Report,
    ) {
        warn!("defaults: {err}");
        failed.insert(id, err);
    }

    fn uncontained_error(domain: &str, app: &std::path::Path) -> jdx_err::Report {
        let name = app
            .file_stem()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| app.display().to_string());
        jdx_err::err!(
            "cannot write {domain}: {name} is sandboxed and has no container yet; open {name} once, then run this again"
        )
    }

    fn located<'a>(
        locations: &'a mut IndexMap<(String, HostScope), Location>,
        home: &std::path::Path,
        domain: &str,
        host: HostScope,
    ) -> Result<&'a Location> {
        let key = (domain.to_string(), host);
        if !locations.contains_key(&key) {
            let location = locate_in(home, domain, host)?;
            locations.insert(key.clone(), location);
        }
        Ok(&locations[&key])
    }

    #[cfg(test)]
    pub(super) fn remove(domain: &str, key: &str, host: HostScope) -> Result<()> {
        let key = CFString::new(key);
        let location = locate(domain, host)?;
        unsafe {
            CFPreferencesSetValue(
                key.as_concrete_TypeRef(),
                std::ptr::null(),
                location.application,
                kCFPreferencesCurrentUser,
                location.host,
            );
            if CFPreferencesSynchronize(
                location.application,
                kCFPreferencesCurrentUser,
                location.host,
            ) == 0
            {
                jdx_err::bail!("failed to synchronize macOS preference domain {domain}");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scoped(domain: &str, scope: DefaultsScope, host: HostScope) -> DefaultsRequest {
        DefaultsRequest {
            domain: domain.into(),
            key: "Key".into(),
            host,
            scope,
            path: None,
            value: DefaultsValue::Bool(true),
            dock_apps: false,
        }
    }

    #[test]
    fn relaunch_hint_names_only_what_reads_at_launch() {
        let user = |domain| scoped(domain, DefaultsScope::User, HostScope::Any);
        assert_eq!(relaunch_hint(&[user("com.apple.screensaver")]), None);
        assert_eq!(
            relaunch_hint(&[
                user("com.apple.dock"),
                user("com.apple.screensaver"),
                user("com.apple.finder"),
                user("com.apple.dock"),
            ])
            .as_deref(),
            Some("relaunch apps that read changed macOS defaults (`killall Dock Finder`)")
        );
        assert_eq!(
            relaunch_hint(&[user("-g")]).as_deref(),
            Some("relaunch apps to pick up changed global macOS defaults")
        );
        assert_eq!(
            relaunch_hint(&[user("-g"), user("com.apple.dock")]).as_deref(),
            Some(
                "relaunch apps to pick up changed global macOS defaults, starting with `killall Dock`"
            )
        );
        assert_eq!(
            relaunch_hint(&[scoped(
                "com.apple.dock",
                DefaultsScope::System,
                HostScope::Any
            )]),
            None
        );
    }

    #[test]
    fn system_preferences_are_any_host_bundle_domains() {
        let system = |domain, host| scoped(domain, DefaultsScope::System, host);
        assert!(validate_requests(&[system("com.apple.loginwindow", HostScope::Any)]).is_ok());
        assert!(validate_requests(&[system("com.apple.loginwindow", HostScope::Current)]).is_err());
        assert!(validate_requests(&[system("../etc/passwd", HostScope::Any)]).is_err());
        assert!(validate_requests(&[system("/tmp/evil", HostScope::Any)]).is_err());
        // the user and system preferences of a key are separate
        assert!(
            validate_requests(&[
                scoped("com.apple.loginwindow", DefaultsScope::User, HostScope::Any),
                system("com.apple.loginwindow", HostScope::Any),
            ])
            .is_ok()
        );
        assert_eq!(
            system_plist("NSGlobalDomain"),
            "/Library/Preferences/.GlobalPreferences"
        );
        assert_eq!(
            system_plist("com.apple.loginwindow"),
            "/Library/Preferences/com.apple.loginwindow"
        );
    }

    fn val(s: &str) -> toml::Value {
        s.parse().unwrap()
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_dock_apps_native_round_trip() {
        let domain = format!("com.mise.dock-test.{}", uuid::Uuid::now_v7());
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("Example App.app");
        std::fs::create_dir(&app).unwrap();
        let request = DefaultsRequest {
            domain: domain.clone(),
            key: "persistent-apps".into(),
            host: HostScope::Any,
            scope: DefaultsScope::User,
            path: None,
            dock_apps: true,
            value: DefaultsValue::Array(vec![DefaultsValue::Str(app.to_str().unwrap().into())]),
        };
        let result = (|| -> Result<()> {
            write_all(std::slice::from_ref(&request))?;
            assert_eq!(
                status_sync(std::slice::from_ref(&request))?[0].state,
                DefaultsState::Set
            );
            let original = read(&domain, &request.key, HostScope::Any)?.unwrap();
            write_all(std::slice::from_ref(&request))?;
            assert_eq!(
                read(&domain, &request.key, HostScope::Any)?.unwrap(),
                original
            );
            let clear = DefaultsRequest {
                value: DefaultsValue::Array(vec![]),
                ..request.clone()
            };
            write_all(std::slice::from_ref(&clear))?;
            assert_eq!(status_sync(&[clear])?[0].state, DefaultsState::Set);
            Ok(())
        })();
        macos::remove(&domain, "persistent-apps", HostScope::Any).unwrap();
        result.unwrap();
    }

    #[test]
    fn test_from_toml() {
        assert_eq!(
            DefaultsValue::from_toml(&val("true")),
            Some(DefaultsValue::Bool(true))
        );
        assert_eq!(
            DefaultsValue::from_toml(&val("48")),
            Some(DefaultsValue::Int(48))
        );
        assert_eq!(
            DefaultsValue::from_toml(&val("1.5")),
            Some(DefaultsValue::Float(1.5))
        );
        assert_eq!(
            DefaultsValue::from_toml(&val(r#""right""#)),
            Some(DefaultsValue::Str("right".into()))
        );
        assert_eq!(
            DefaultsValue::from_toml(&val("[1, true]")),
            Some(DefaultsValue::Array(vec![
                DefaultsValue::Int(1),
                DefaultsValue::Bool(true),
            ]))
        );
        assert_eq!(
            DefaultsValue::from_toml(&val(r#"{ a = 1, nested = { enabled = true } }"#)),
            Some(DefaultsValue::Dict(IndexMap::from([
                ("a".into(), DefaultsValue::Int(1)),
                (
                    "nested".into(),
                    DefaultsValue::Dict(IndexMap::from([(
                        "enabled".into(),
                        DefaultsValue::Bool(true),
                    )])),
                ),
            ])))
        );

        // Dates and times remain unsupported; this change only adds arrays and tables.
        assert_eq!(DefaultsValue::from_toml(&val("1979-05-27T07:32:00Z")), None);
    }

    #[test]
    fn test_write_args() {
        assert_eq!(
            DefaultsValue::Bool(true).write_args().unwrap(),
            ["-bool", "true"]
        );
        assert_eq!(
            DefaultsValue::Bool(false).write_args().unwrap(),
            ["-bool", "false"]
        );
        assert_eq!(DefaultsValue::Int(2).write_args().unwrap(), ["-int", "2"]);
        assert_eq!(
            DefaultsValue::Float(0.5).write_args().unwrap(),
            ["-float", "0.5"]
        );
        assert_eq!(
            DefaultsValue::Str("left".into()).write_args().unwrap(),
            ["-string", "left"]
        );
        assert_eq!(DefaultsValue::Array(vec![]).write_args(), None);
    }

    #[test]
    fn differing_types_are_visible_even_when_values_render_identically() {
        for (expected, current, display) in [
            (
                DefaultsValue::Int(2),
                plist::Value::Real(2.0),
                "2 (real; expected integer)",
            ),
            (
                DefaultsValue::Float(15.0),
                plist::Value::Integer(15.into()),
                "15 (integer; expected real)",
            ),
            (
                DefaultsValue::Int(2),
                plist::Value::String("2".into()),
                "2 (string; expected integer)",
            ),
            (
                DefaultsValue::Bool(true),
                plist::Value::String("true".into()),
                "true (string; expected boolean)",
            ),
            (DefaultsValue::Int(2), plist::Value::Integer(3.into()), "3"),
        ] {
            assert!(!expected.matches(&current));
            assert_eq!(display_difference(&expected, &current), display);
        }
    }

    #[test]
    fn test_matches() {
        assert!(DefaultsValue::Bool(true).matches(&plist::Value::Boolean(true)));
        assert!(DefaultsValue::Bool(false).matches(&plist::Value::Boolean(false)));
        assert!(!DefaultsValue::Bool(true).matches(&plist::Value::Boolean(false)));
        // strict typing: integer 1 does not satisfy `true`
        assert!(!DefaultsValue::Bool(true).matches(&plist::Value::Integer(1.into())));

        assert!(DefaultsValue::Int(2).matches(&plist::Value::Integer(2.into())));
        assert!(!DefaultsValue::Int(2).matches(&plist::Value::Integer(3.into())));
        assert!(!DefaultsValue::Int(2).matches(&plist::Value::Real(2.0)));

        assert!(DefaultsValue::Float(48.0).matches(&plist::Value::Real(48.0)));
        assert!(DefaultsValue::Float(0.5).matches(&plist::Value::Real(0.5)));
        assert!(!DefaultsValue::Float(0.5).matches(&plist::Value::Real(0.6)));

        assert!(DefaultsValue::Str("left".into()).matches(&plist::Value::String("left".into())));
        assert!(!DefaultsValue::Str("left".into()).matches(&plist::Value::String("right".into())));

        let nested = DefaultsValue::from_toml(&val("[{ enabled = true, count = 2 }]")).unwrap();
        assert!(nested.matches(&nested.to_plist()));
    }

    #[test]
    fn test_display_plist_collections() {
        let nested = DefaultsValue::from_toml(&val("[{ enabled = true, count = 2 }]")).unwrap();
        assert_eq!(
            display_plist(&nested.to_plist()),
            r#"[{"enabled":true,"count":2}]"#
        );
        assert_eq!(
            display_plist(&plist::Value::Array(vec![plist::Value::Data(vec![1])])),
            "array (1 items)"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_host_scopes_are_independent() {
        let domain = format!("com.mise.defaults-test.{}", uuid::Uuid::now_v7());
        let any = DefaultsRequest {
            dock_apps: false,
            domain: domain.clone(),
            key: "ScopeValue".into(),
            host: HostScope::Any,
            scope: DefaultsScope::User,
            path: None,
            value: DefaultsValue::Bool(true),
        };
        let host = DefaultsRequest {
            host: HostScope::Current,
            scope: DefaultsScope::User,
            value: DefaultsValue::from_toml(&val("{ nested = [1, false] }")).unwrap(),
            ..any.clone()
        };
        write_all(std::slice::from_ref(&any)).unwrap();
        let missing = status_sync(std::slice::from_ref(&host));
        let write = write_all(&[any.clone(), host.clone()]);
        let any_value = read(&domain, &any.key, HostScope::Any);
        let host_value = read(&domain, &host.key, HostScope::Current);
        let statuses = status_sync(&[any.clone(), host.clone()]);
        let cleanup_any = macos::remove(&domain, &any.key, HostScope::Any);
        let cleanup_host = macos::remove(&domain, &host.key, HostScope::Current);
        assert_eq!(missing.unwrap()[0].state, DefaultsState::Unset);
        write.unwrap();
        assert_eq!(any_value.unwrap(), Some(any.value.to_plist()));
        assert_eq!(host_value.unwrap(), Some(host.value.to_plist()));
        for status in statuses.unwrap() {
            assert_eq!(status.state, DefaultsState::Set);
        }
        cleanup_any.unwrap();
        cleanup_host.unwrap();
    }

    fn patch(path: &[&str], value: DefaultsValue) -> DefaultsRequest {
        DefaultsRequest {
            dock_apps: false,
            domain: "com.mise.patch-test".into(),
            key: "Shortcuts".into(),
            host: HostScope::Any,
            scope: DefaultsScope::User,
            path: Some(path.iter().map(|s| s.to_string()).collect()),
            value,
        }
    }

    #[test]
    fn test_patches_preserve_siblings_and_plist_types() {
        let mut original = DefaultsValue::from_toml(&val(
            r#"{ "64" = { enabled = true, parameters = [32, 49, 1048576] }, "65" = { enabled = true } }"#,
        )).unwrap().to_plist();
        let dict = original.as_dictionary_mut().unwrap();
        dict.insert("data".into(), plist::Value::Data(vec![0, 255]));
        dict.insert(
            "date".into(),
            plist::Value::Date(std::time::UNIX_EPOCH.into()),
        );
        let requests = [
            patch(&["64", "enabled"], DefaultsValue::Bool(false)),
            patch(&["new.key", "enabled"], DefaultsValue::Bool(true)),
        ];
        let mut reads = 0;
        let writes = prepare_writes(&requests, |_, _, _| {
            reads += 1;
            Ok(Some(original.clone()))
        })
        .unwrap();
        assert_eq!(reads, 1);
        let updated = writes.values().next().unwrap();
        let mut expected = original.clone();
        let dict = expected.as_dictionary_mut().unwrap();
        dict.get_mut("64")
            .unwrap()
            .as_dictionary_mut()
            .unwrap()
            .insert("enabled".into(), plist::Value::Boolean(false));
        dict.insert(
            "new.key".into(),
            DefaultsValue::from_toml(&val("{ enabled = true }"))
                .unwrap()
                .to_plist(),
        );
        assert_eq!(updated, &expected);
        for request in &requests {
            assert!(
                request
                    .value
                    .matches(selected_value(Some(updated), request).unwrap().unwrap())
            );
        }
        let again = prepare_writes(&requests, |_, _, _| Ok(Some(updated.clone()))).unwrap();
        assert_eq!(again, writes);
    }

    #[test]
    fn test_patches_create_missing_dictionaries_but_reject_wrong_types() {
        let request = patch(&["64", "enabled"], DefaultsValue::Bool(false));
        let writes = prepare_writes(std::slice::from_ref(&request), |_, _, _| Ok(None)).unwrap();
        assert_eq!(
            writes.values().next().unwrap(),
            &DefaultsValue::from_toml(&val(r#"{ "64" = { enabled = false } }"#,))
                .unwrap()
                .to_plist()
        );
        assert_eq!(selected_value(None, &request).unwrap(), None);
        for value in [
            plist::Value::Boolean(true),
            DefaultsValue::from_toml(&val(r#"{ "64" = [true] }"#))
                .unwrap()
                .to_plist(),
        ] {
            assert!(selected_value(Some(&value), &request).is_err());
            assert!(
                prepare_writes(std::slice::from_ref(&request), |_, _, _| Ok(Some(
                    value.clone()
                )))
                .is_err()
            );
        }
    }

    #[test]
    fn test_patches_reject_overlapping_ownership() {
        let request = patch(&["64", "enabled"], DefaultsValue::Bool(false));
        for path in [
            None,
            Some(vec!["64".into()]),
            request.path.clone(),
            Some(vec!["64".into(), "enabled".into(), "child".into()]),
        ] {
            let other = DefaultsRequest {
                path,
                ..request.clone()
            };
            assert!(validate_requests(&[request.clone(), other]).is_err());
        }
        assert!(validate_requests(&[patch(&[], DefaultsValue::Bool(false))]).is_err());
        let any = DefaultsRequest {
            domain: "-g".into(),
            ..request.clone()
        };
        let global = DefaultsRequest {
            domain: "NSGlobalDomain".into(),
            path: None,
            ..request
        };
        assert!(validate_requests(&[any, global]).is_err());
    }

    #[test]
    fn test_patch_host_scopes_have_independent_ownership_and_reads() {
        let any = patch(&["enabled"], DefaultsValue::Bool(false));
        let current = DefaultsRequest {
            host: HostScope::Current,
            scope: DefaultsScope::User,
            ..any.clone()
        };
        let whole_current = DefaultsRequest {
            path: None,
            ..current.clone()
        };
        assert!(validate_requests(&[any.clone(), whole_current]).is_ok());
        let mut scopes = vec![];
        let writes = prepare_writes(&[any, current], |_, _, host| {
            scopes.push(host);
            Ok(Some(
                DefaultsValue::from_toml(&val(if host == HostScope::Any {
                    "{ sibling = 1 }"
                } else {
                    "{ sibling = 2 }"
                }))
                .unwrap()
                .to_plist(),
            ))
        })
        .unwrap();
        assert_eq!(scopes, vec![HostScope::Any, HostScope::Current]);
        for ((_, _, host), value) in writes {
            let dict = value.as_dictionary().unwrap();
            assert_eq!(dict.get("enabled"), Some(&plist::Value::Boolean(false)));
            assert_eq!(
                dict.get("sibling").unwrap().as_signed_integer(),
                Some(if host == HostScope::Any { 1 } else { 2 })
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_patch_native_round_trip_and_preflight() {
        let domain = format!("com.mise.patch-test.{}", uuid::Uuid::now_v7());
        let original =
            DefaultsValue::from_toml(&val(r#"{ "64" = { enabled = true }, data = [1, 2] }"#))
                .unwrap();
        let whole = DefaultsRequest {
            domain: domain.clone(),
            path: None,
            value: original.clone(),
            ..patch(&["64"], DefaultsValue::Bool(false))
        };
        let request = DefaultsRequest {
            domain: domain.clone(),
            ..patch(&["64", "enabled"], DefaultsValue::Bool(false))
        };
        write_all(&[whole]).unwrap();
        let apply = write_all(std::slice::from_ref(&request));
        let current = read(&domain, &request.key, HostScope::Any);
        let status = status_sync(std::slice::from_ref(&request));
        // A later invalid patch must prevent an earlier valid write.
        let invalid = DefaultsRequest {
            path: Some(vec!["data".into(), "child".into()]),
            ..request.clone()
        };
        let valid = DefaultsRequest {
            value: DefaultsValue::Bool(true),
            ..request.clone()
        };
        let failed = write_all(&[valid, invalid]);
        let after_failed = read(&domain, &request.key, HostScope::Any);
        let cleanup = macos::remove(&domain, &request.key, HostScope::Any);
        apply.unwrap();
        let current = current.unwrap().unwrap();
        assert_eq!(
            current.as_dictionary().unwrap().get("data"),
            original.to_plist().as_dictionary().unwrap().get("data")
        );
        assert_eq!(status.unwrap()[0].state, DefaultsState::Set);
        assert!(failed.is_err());
        assert_eq!(after_failed.unwrap(), Some(current));
        cleanup.unwrap();
    }

    /// `status()` must not fail when keys don't exist yet — this is the
    /// expected path on a fresh macOS install.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_status_missing_keys_are_unset() {
        let reqs = vec![
            // key doesn't exist in a real domain
            DefaultsRequest {
                dock_apps: false,
                host: HostScope::Any,
                scope: DefaultsScope::User,
                path: None,
                domain: "NSGlobalDomain".into(),
                key: "_mise_test_nonexistent_key_42".into(),
                value: DefaultsValue::Bool(true),
            },
            // domain doesn't exist at all
            DefaultsRequest {
                dock_apps: false,
                host: HostScope::Any,
                scope: DefaultsScope::User,
                path: None,
                domain: "com.mise.nonexistent".into(),
                key: "TestKey".into(),
                value: DefaultsValue::Bool(true),
            },
        ];
        let statuses = status(&reqs).await.unwrap();
        assert_eq!(statuses.len(), 2);
        for s in &statuses {
            assert_eq!(
                s.state,
                DefaultsState::Unset,
                "expected Unset for {}, got {:?}",
                s.request,
                s.state
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_nested_value_round_trip() {
        let domain = "com.mise.defaults-test";
        let key = "NestedValue";
        let value = DefaultsValue::from_toml(&val(
            r#"[{ name = "Terminal", enabled = true, position = 1, scale = 1.5, metadata = { kind = "file-tile" } }]"#,
        ))
        .unwrap();

        write_all(&[DefaultsRequest {
            dock_apps: false,
            host: HostScope::Any,
            scope: DefaultsScope::User,
            path: None,
            domain: domain.into(),
            key: key.into(),
            value: value.clone(),
        }])
        .unwrap();
        let current = read(domain, key, HostScope::Any);
        let cleanup = macos::remove(domain, key, HostScope::Any);

        assert_eq!(current.unwrap(), Some(value.to_plist()));
        cleanup.unwrap();
    }

    #[test]
    fn test_container_plist_uses_existing_container() {
        let home = tempfile::tempdir().unwrap();
        let domain = "com.example.Sandboxed";
        let container = |host| container_plist(home.path(), domain, host).unwrap();
        assert_eq!(container(HostScope::Any), None);
        assert_eq!(container(HostScope::Current), None);

        // A launched app has a container before it has ever saved a preference.
        let root = home.path().join("Library/Containers").join(domain);
        std::fs::create_dir_all(&root).unwrap();
        let prefs = root.join("Data/Library/Preferences");
        assert_eq!(container(HostScope::Any), Some(prefs.join(domain)));
        assert_eq!(
            container(HostScope::Current),
            Some(prefs.join("ByHost").join(domain))
        );

        for domain in ["/tmp/elsewhere", "..", ""] {
            assert_eq!(
                container_plist(home.path(), domain, HostScope::Any).unwrap(),
                None
            );
        }
    }

    /// cfprefsd writes plists shortly after synchronizing, so poll for the file until the
    /// deadline. Callers share one deadline, which stays within the three seconds these
    /// tests get in `.config/nextest.toml`.
    #[cfg(target_os = "macos")]
    fn wait_for_plist(
        path: &std::path::Path,
        deadline: std::time::Instant,
    ) -> Option<plist::Value> {
        loop {
            if let Ok(value) = plist::Value::from_file(path) {
                return Some(value);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[cfg(target_os = "macos")]
    fn plist_deadline() -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(2)
    }

    #[cfg(target_os = "macos")]
    fn list_files(dir: &std::path::Path) -> Vec<String> {
        walkdir::WalkDir::new(dir)
            .into_iter()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path().display().to_string())
            .collect()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_sandboxed_round_trip_writes_container() {
        let domain = format!("com.mise.sandbox-test.{}", uuid::Uuid::now_v7());
        let home = macos::preferences_home();
        let container = home.join("Library/Containers").join(&domain);
        let prefs = container.join("Data/Library/Preferences");
        let request = |host| DefaultsRequest {
            dock_apps: false,
            host,
            scope: DefaultsScope::User,
            path: None,
            domain: domain.clone(),
            key: "Sandboxed".into(),
            value: DefaultsValue::Bool(true),
        };
        let requests = [request(HostScope::Any), request(HostScope::Current)];
        let host_uuid = macos::host_uuid().unwrap();
        let written = [
            prefs.join(format!("{domain}.plist")),
            prefs.join(format!("ByHost/{domain}.{host_uuid}.plist")),
        ];
        let unsandboxed = [
            home.join(format!("Library/Preferences/{domain}.plist")),
            home.join(format!(
                "Library/Preferences/ByHost/{domain}.{host_uuid}.plist"
            )),
        ];
        // Only the container exists, as for an app that has never saved a preference.
        std::fs::create_dir_all(&container).unwrap();

        let result = (|| -> Result<()> {
            // A dry run prints the same plist paths apply writes.
            assert_eq!(
                command_target(&domain, HostScope::Current)?,
                (
                    prefs.join("ByHost").join(&domain).display().to_string(),
                    HostScope::Any
                )
            );
            write_all(&requests)?;
            for status in status_sync(&requests)? {
                assert_eq!(status.state, DefaultsState::Set);
            }
            let deadline = plist_deadline();
            for plist in &written {
                let value = wait_for_plist(plist, deadline).unwrap_or_else(|| {
                    let elsewhere: Vec<_> = list_files(&home.join("Library/Preferences"))
                        .into_iter()
                        .filter(|path| path.contains(&domain))
                        .collect();
                    panic!(
                        "{} was not written; container holds {:#?}; Library/Preferences holds {elsewhere:#?}",
                        plist.display(),
                        list_files(&container)
                    )
                });
                assert_eq!(
                    value.as_dictionary().unwrap().get("Sandboxed"),
                    Some(&plist::Value::Boolean(true)),
                    "{}",
                    plist.display()
                );
            }
            for plist in &unsandboxed {
                assert!(!plist.exists(), "{}", plist.display());
            }
            Ok(())
        })();
        for host in [HostScope::Any, HostScope::Current] {
            macos::remove(&domain, "Sandboxed", host).unwrap();
        }
        std::fs::remove_dir_all(&container).unwrap();
        for plist in &unsandboxed {
            let _ = std::fs::remove_file(plist);
        }
        result.unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_unwritable_container_does_not_stop_other_domains() {
        use std::os::unix::fs::PermissionsExt;
        // a file where the container keeps its data fails while its folder is
        // made; a read-only preferences folder fails when it is synchronized
        for fails_to_synchronize in [false, true] {
            let id = uuid::Uuid::now_v7();
            let blocked = format!("com.mise.blocked-test.{id}");
            let other = format!("com.mise.unblocked-test.{id}");
            let request = |domain: &str| DefaultsRequest {
                domain: domain.to_string(),
                ..scoped("", DefaultsScope::User, HostScope::Any)
            };
            let container = macos::preferences_home()
                .join("Library/Containers")
                .join(&blocked);
            let prefs = container.join("Data/Library/Preferences");
            let set_mode = |mode| {
                std::fs::set_permissions(&prefs, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            if fails_to_synchronize {
                std::fs::create_dir_all(&prefs).unwrap();
                set_mode(0o500);
            } else {
                std::fs::create_dir_all(&container).unwrap();
                std::fs::write(container.join("Data"), "").unwrap();
            }
            // the blocked domain is first, so the other is written after its failure
            let requests = [request(&blocked), request(&other)];
            let result = write_all(&requests);
            let current = read(&other, "Key", HostScope::Any);
            macos::remove(&other, "Key", HostScope::Any).unwrap();
            if fails_to_synchronize {
                set_mode(0o700);
            }
            std::fs::remove_dir_all(&container).unwrap();
            let unwritten = result.unwrap();
            assert_eq!(unwritten.len(), 1, "{unwritten:?}");
            assert_eq!(unwritten[0].keys, ["Key"]);
            assert!(unwritten[0].covers(&requests[0]));
            assert!(!unwritten[0].covers(&requests[1]));
            let error = unwritten[0].error.to_string();
            assert_eq!(
                error.starts_with("failed to synchronize"),
                fails_to_synchronize,
                "{error}"
            );
            assert_eq!(current.unwrap(), Some(plist::Value::Boolean(true)));
        }
    }

    /// Safari is sandboxed and ships with macOS; a home without its container stands in
    /// for a Mac where it has never been launched.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_sandboxed_app_without_container_is_not_written() {
        let safari = macos::sandboxed_app("com.apple.Safari").expect("Safari is sandboxed");
        assert_eq!(safari.file_stem().unwrap(), "Safari");
        // not sandboxed, and not an app
        assert_eq!(macos::sandboxed_app("com.apple.dock"), None);
        assert_eq!(macos::sandboxed_app("com.example.mise-no-such-app"), None);

        let home = tempfile::tempdir().unwrap();
        let request = DefaultsRequest {
            domain: "com.apple.Safari".into(),
            key: "MiseUncontainedTest".into(),
            ..scoped("", DefaultsScope::User, HostScope::Any)
        };
        let unwritten = macos::write_all_in(home.path(), std::slice::from_ref(&request)).unwrap();
        assert_eq!(unwritten.len(), 1, "{unwritten:?}");
        assert!(unwritten[0].covers(&request));
        assert_eq!(unwritten[0].keys, ["MiseUncontainedTest"]);
        let error = unwritten[0].error.to_string();
        assert!(error.contains("open Safari once"), "{error}");
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
    }

    /// The sandbox round trip expects ByHost files named with this UUID, so it must match
    /// the one Core Foundation names its own ByHost files with.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_host_uuid_names_core_foundation_byhost_files() {
        let domain = format!("com.mise.byhost-test.{}", uuid::Uuid::now_v7());
        let request = DefaultsRequest {
            dock_apps: false,
            host: HostScope::Current,
            scope: DefaultsScope::User,
            path: None,
            domain: domain.clone(),
            key: "ByHost".into(),
            value: DefaultsValue::Bool(true),
        };
        let byhost = macos::preferences_home().join("Library/Preferences/ByHost");
        let expected = byhost.join(format!("{domain}.{}.plist", macos::host_uuid().unwrap()));
        let result = write_all(std::slice::from_ref(&request));
        let found = wait_for_plist(&expected, plist_deadline()).is_some();
        let written: Vec<_> = list_files(&byhost)
            .into_iter()
            .filter(|path| path.contains(&domain))
            .collect();
        macos::remove(&domain, "ByHost", HostScope::Current).unwrap();
        for path in &written {
            let _ = std::fs::remove_file(path);
        }
        result.unwrap();
        assert!(
            found,
            "expected {}, Core Foundation wrote {written:#?}",
            expected.display()
        );
    }
}
