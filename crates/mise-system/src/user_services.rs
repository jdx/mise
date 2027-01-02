//! User-scope services from `[bootstrap.services]` (`scope = "user"`).
//!
//! One declaration is rendered for the platform's user service manager: a
//! systemd user unit on Linux (`dev.mise.<name>.service`), a LaunchAgent on
//! macOS (`dev.mise.<name>`), a Scheduled Task on Windows (`mise\<name>`).
//! `builtin = "<name>"` selects a definition mise supplies, run through a
//! durable mise executable.

use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use jdx_err::{Result, bail};
use serde::Serialize;

use crate::host::Config;
use crate::launchd::{self, LaunchdRequest, LaunchdState, LaunchdTomlConfig};
use crate::resources::{ResourceAction, ResourceId, ResourceOrigin, ResourcePlan};
use crate::restart_gate::{self, Gated};
use crate::scheduled_tasks::{self, ScheduledTaskRequest, ScheduledTaskState};
use crate::services_common::{
    ServiceRestart, ServiceState, ServiceTomlConfig, compose_user_declarations,
};
use crate::systemd::{self, SystemdRequest, SystemdState, SystemdTomlConfig};
use mise_util::platform::os_selectors_include_os;

/// A service definition mise supplies.
struct Builtin {
    args: &'static [&'static str],
    description: &'static str,
    restart: ServiceRestart,
    nice: Option<i8>,
}

const BUILTIN_NAMES: &[&str] = &["history-watch", "tool-update"];

fn builtin(name: &str) -> Option<Builtin> {
    match name {
        "history-watch" => Some(Builtin {
            args: &["dot", "watch"],
            description: "mise dot history: save tracked files as they change",
            restart: ServiceRestart::OnFailure,
            nice: Some(10),
        }),
        "tool-update" => Some(Builtin {
            args: &["__tool-update", "--watch"],
            description: "mise auto_update: update global tools in the background",
            restart: ServiceRestart::OnFailure,
            nice: Some(10),
        }),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserServiceRequest {
    pub name: String,
    pub description: Option<String>,
    /// The resolved command line; `None` when a builtin has no durable
    /// executable to run through (see `unresolved`).
    pub command: Option<String>,
    pub unresolved: Option<String>,
    /// The durable mise executable a Windows task that sets `environment`
    /// runs through; `None` when none was found, which `unresolved` reports.
    pub launcher: Option<String>,
    pub builtin: Option<String>,
    pub restart: ServiceRestart,
    pub nice: Option<i8>,
    pub environment: IndexMap<String, String>,
    pub working_directory: Option<String>,
    pub requires_tools: bool,
    pub requires_paths: Vec<String>,
    pub state: ServiceState,
    pub enabled: bool,
    pub origin: Option<ResourceOrigin>,
    /// The platforms the entry is limited to, which include this one.
    pub os: Vec<String>,
    /// Holds a restart or removal of the running service until this check passes.
    pub restart_when: Option<crate::restart_gate::RestartWhen>,
}

impl UserServiceRequest {
    pub(crate) fn from_toml(
        name: String,
        config: ServiceTomlConfig,
        origin: Option<ResourceOrigin>,
    ) -> Result<Self> {
        Self::from_toml_with_executable(name, config, origin, durable_mise_executable())
    }

    fn from_toml_with_executable(
        name: String,
        config: ServiceTomlConfig,
        origin: Option<ResourceOrigin>,
        executable: Option<PathBuf>,
    ) -> Result<Self> {
        if !valid_name(&name) {
            bail!(
                "user service name '{name}' must contain only letters, numbers, '.', '_', or '-'"
            );
        }
        if !config.requires_paths.is_empty() {
            if !cfg!(target_os = "linux") {
                bail!("user service '{name}': `requires_paths` needs systemd");
            }
            systemd::validate_required_paths(&name, &config.requires_paths)?;
        }
        if config.masked {
            bail!("user service '{name}' cannot be masked; use `state = \"absent\"` to remove it");
        }
        if config.state == ServiceState::Unchanged {
            bail!(
                "user service '{name}' cannot use `state = \"unchanged\"`, which applies to system services and existing user units"
            );
        }
        if config.on_change != super::services_common::ServiceChangeAction::default() {
            bail!("user service '{name}': `on_change` only applies to system services");
        }
        let enabled = config.enabled();
        let mut description = config.description;
        let mut restart = config.restart;
        let mut nice = None;
        let mut unresolved = None;
        let command = match (config.builtin.as_deref(), config.command.as_deref()) {
            (Some(_), Some(_)) => {
                bail!("user service '{name}' sets both `builtin` and `command`; choose one")
            }
            (None, None) => {
                bail!("user service '{name}' must set `command` or `builtin`")
            }
            (Some(builtin_name), None) => {
                let Some(definition) = builtin(builtin_name) else {
                    bail!(
                        "user service '{name}' names unknown builtin '{builtin_name}'; available: {}",
                        BUILTIN_NAMES.join(", ")
                    );
                };
                description.get_or_insert_with(|| definition.description.to_string());
                restart.get_or_insert(definition.restart);
                nice = definition.nice;
                match &executable {
                    Some(exe) => Some(
                        std::iter::once(quote_program(&exe.to_string_lossy()))
                            .chain(definition.args.iter().map(|arg| arg.to_string()))
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                    None => {
                        unresolved = Some(
                            "no durable mise executable; install mise on this host first"
                                .to_string(),
                        );
                        None
                    }
                }
            }
            (None, Some(command)) => {
                let command = command.trim();
                if command.is_empty() {
                    bail!("user service '{name}' must set a non-empty `command`");
                }
                Some(command.to_string())
            }
        };
        // On Windows a service that sets `environment` runs through mise,
        // which applies it (Task Scheduler's XML has no environment block).
        // Without a durable mise there is nothing to carry it with. Reported
        // per service, the way the builtin case is: a staged binary is a
        // whole-host condition, and failing the render would take every
        // other bootstrap resource down with this one.
        let restart_when = crate::restart_gate::RestartWhen::from_toml(
            &format!("user service '{name}'"),
            config.restart_when,
        )?;
        let launcher = executable.map(|exe| exe.to_string_lossy().to_string());
        if cfg!(windows)
            && !config.environment.is_empty()
            && launcher.is_none()
            && unresolved.is_none()
        {
            unresolved = Some(
                "no durable mise executable to carry `environment`; install mise on this host first"
                    .to_string(),
            );
        }
        Ok(Self {
            name,
            description,
            command,
            unresolved,
            launcher,
            builtin: config.builtin,
            restart: restart.unwrap_or_default(),
            nice,
            environment: config.environment,
            working_directory: config.working_directory,
            requires_tools: config.requires_tools,
            requires_paths: config.requires_paths,
            state: config.state,
            enabled,
            origin,
            os: config.os,
            restart_when,
        })
    }

    pub(crate) fn desired(&self) -> String {
        match self.state {
            ServiceState::Absent => "absent".to_string(),
            state if self.enabled => state.as_str().to_string(),
            state => format!("{} (not at login)", state.as_str()),
        }
    }

    fn start(&self) -> bool {
        self.state == ServiceState::Running
    }

    pub(crate) fn systemd_request(&self) -> Result<SystemdRequest> {
        let config = SystemdTomlConfig {
            description: self.description.clone(),
            exec_start: self.command.clone(),
            environment: self.environment.clone(),
            working_directory: self.working_directory.clone(),
            nice: self.nice,
            restart: Some(
                match self.restart {
                    ServiceRestart::Always => "always",
                    ServiceRestart::OnFailure => "on-failure",
                    ServiceRestart::Never => "no",
                }
                .to_string(),
            ),
            restart_sec: Some("5s".to_string()),
            start: self.start(),
            requires_paths: self.requires_paths.clone(),
            wanted_by: (!self.enabled).then(Vec::new),
            ..Default::default()
        };
        let mut request = SystemdRequest::from_toml(self.name.clone(), config)?;
        if self.is_throttled_builtin() {
            request.start_limit = Some((300, 3));
        }
        Ok(request)
    }

    /// A builtin that runs until stopped; a crash loop is capped rather than
    /// restarted every 5s forever.
    fn is_throttled_builtin(&self) -> bool {
        self.builtin
            .as_deref()
            .is_some_and(|builtin| BUILTIN_NAMES.contains(&builtin))
    }

    pub(crate) fn launchd_request(&self) -> Result<LaunchdRequest> {
        let command = self.command.clone().unwrap_or_default();
        let mut words = shell_words::split(&command).map_err(|err| {
            jdx_err::err!("user service '{}': invalid `command`: {err}", self.name)
        })?;
        let program = if words.is_empty() {
            None
        } else {
            Some(words.remove(0))
        };
        let config = LaunchdTomlConfig {
            program,
            args: words,
            run_at_load: self.enabled && self.start(),
            // launchd reads any `KeepAlive` as "run at load" too, so a
            // disabled agent is written without one: it neither starts at
            // login nor is restarted until it is enabled again
            keep_alive: self.enabled && self.start() && self.restart == ServiceRestart::Always,
            keep_alive_on_failure: self.enabled
                && self.start()
                && self.restart == ServiceRestart::OnFailure,
            throttle_interval: self.is_throttled_builtin().then_some(300),
            environment: self.environment.clone(),
            working_directory: self.working_directory.clone(),
            kickstart: self.start(),
            nice: self.nice,
            ..Default::default()
        };
        LaunchdRequest::from_toml(self.name.clone(), config)
    }

    pub(crate) fn scheduled_task_request(&self) -> ScheduledTaskRequest {
        let mut request = ScheduledTaskRequest::new(&self.name);
        request.description = self.description.clone();
        request.command = self.command.clone().unwrap_or_default();
        request.restart_on_failure = self.restart != ServiceRestart::Never;
        request.environment = self.environment.clone();
        request.launcher = self.launcher.clone();
        request.working_directory = self.working_directory.clone();
        request.start = self.start();
        request.at_logon = self.enabled;
        request.nice = self.nice;
        request
    }
}

impl std::fmt::Display for UserServiceRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (user)", self.name)
    }
}

/// Quote an executable path for the platform's command line: double quotes
/// on Windows (what Task Scheduler and `cmd.exe` understand), POSIX shell
/// quoting elsewhere.
fn quote_program(path: &str) -> String {
    if cfg!(windows) {
        if path.contains(char::is_whitespace) {
            format!("\"{path}\"")
        } else {
            path.to_string()
        }
    } else {
        shell_words::quote(path).to_string()
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

/// Every user-scope service, validated, with names that collide with
/// `[bootstrap.linux.systemd.units]` or `[bootstrap.macos.launchd.agents]`
/// rejected (both would write the same unit or plist). A service that `os`
/// keeps off the other entry's platform cannot collide with it.
pub fn requests_from_config(config: &Config) -> Result<Vec<UserServiceRequest>> {
    let requests = compose_user_declarations(config)?
        .into_iter()
        .map(|(name, (declaration, origin))| {
            UserServiceRequest::from_toml(name, declaration, Some(origin))
        })
        .collect::<Result<Vec<_>>>()?;
    if requests.is_empty() {
        return Ok(requests);
    }
    crate::unit_conflicts::check_services(
        config,
        requests.iter().filter_map(|request| {
            if !os_selectors_include_os(&request.os, "linux") {
                return None;
            }
            let origin = request.origin.as_ref()?;
            Some(crate::unit_conflicts::DeclaredService {
                name: &request.name,
                state: request.state,
                gated: request.restart_when.is_some(),
                origin,
            })
        }),
    )?;
    // Names as declared, not the requests built from them: an entry that fails
    // validation is skipped with a warning, but its plist may already be
    // installed, and a service of the same name must not take it over. The same
    // goes for a `skip = true` entry, which leaves whatever is installed alone.
    let mut agents = std::collections::HashSet::new();
    for cf in config.config_files().values() {
        if let Some(sys) = cf.bootstrap_config() {
            agents.extend(sys.macos.launchd.agents.into_iter().map(|(name, _)| name));
        }
    }
    for request in &requests {
        if agents.contains(&request.name) && os_selectors_include_os(&request.os, "macos") {
            bail!(
                "user service '{}' is also declared in [bootstrap.macos.launchd.agents]; declare it once",
                request.name
            );
        }
    }
    Ok(requests)
}

/// The mise executable a service definition may reference: the running
/// binary unless it lives in a temporary or remote-bootstrap staging
/// directory, else a `mise` on `PATH` outside those. Durability is judged
/// by where the binary really is, but the path kept is the one found: a
/// Homebrew or package-manager symlink survives an upgrade, the versioned
/// file behind it does not.
/// Set by `mise bootstrap remote` on a dry run or `remote status` that runs a
/// staged mise: the host's `install_mise` executable, which a real run would
/// install and name in service definitions.
pub const DURABLE_MISE_ENV: &str = "__MISE_BOOTSTRAP_DURABLE_MISE";

pub(crate) fn durable_mise_executable() -> Option<PathBuf> {
    configured_durable_mise(std::env::var_os(DURABLE_MISE_ENV).map(PathBuf::from))
        .or_else(running_or_path_durable_mise)
}

/// The `install_mise` path `mise bootstrap remote` named, if it is durable.
/// It need not exist yet: a real run installs mise there before it writes
/// the service definitions that name it.
fn configured_durable_mise(configured: Option<PathBuf>) -> Option<PathBuf> {
    configured.filter(|path| {
        if path.exists() {
            durable_behind(path)
        } else {
            path.is_absolute() && is_durable(path)
        }
    })
}

fn running_or_path_durable_mise() -> Option<PathBuf> {
    let current = mise_util::env::MISE_BIN.clone();
    if durable_behind(&current) {
        return Some(current);
    }
    // every `mise` on PATH, not only the first: a staged binary earlier on
    // PATH (a remote bootstrap) must not hide a durable one behind it; on
    // Windows that is `mise.exe`
    let names = mise_util::file::executable_names("mise");
    mise_util::env::PATH
        .iter()
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .filter(|candidate| candidate.is_file() && mise_util::file::is_executable(candidate))
        .find(|candidate| durable_behind(candidate))
}

/// Whether a path may be embedded in a service definition: absolute and
/// durable itself (a link inside a staging directory is not, whatever it
/// points at), and leading (through any links) to a durable file.
fn durable_behind(path: &Path) -> bool {
    path.is_absolute()
        && is_durable(path)
        && std::fs::canonicalize(path).is_ok_and(|real| is_durable(&real))
}

fn is_durable(path: &Path) -> bool {
    let temp = std::env::temp_dir();
    let temp = std::fs::canonicalize(&temp).unwrap_or(temp);
    if path.starts_with(&temp) {
        return false;
    }
    let text = path.to_string_lossy();
    !(text.contains("/mise-bootstrap.") || text.contains("\\mise-bootstrap."))
}

pub(crate) fn is_available() -> bool {
    if crate::bootstrap_user::acting_for_account() {
        false
    } else if cfg!(target_os = "linux") {
        systemd::is_available()
    } else if cfg!(target_os = "macos") {
        launchd::is_available()
    } else if cfg!(windows) {
        scheduled_tasks::is_available()
    } else {
        false
    }
}

pub(crate) fn unavailable_reason() -> String {
    if crate::bootstrap_user::acting_for_account() {
        "the bootstrap user's own service manager runs it".to_string()
    } else if cfg!(target_os = "linux") {
        systemd::unavailable_reason()
    } else if cfg!(target_os = "macos") {
        launchd::unavailable_reason()
    } else if cfg!(windows) {
        scheduled_tasks::unavailable_reason()
    } else {
        "user services are only supported on linux, macos, and windows".to_string()
    }
}

/// Why the service manager of `user`, an account a root bootstrap acts for,
/// cannot be used, or `None` when it can.
pub fn unavailable_reason_for(user: &crate::bootstrap_user::BootstrapUser) -> Option<String> {
    if cfg!(target_os = "macos") {
        (!launchd::is_available()).then(launchd::unavailable_reason)
    } else {
        systemd::unavailable_reason_for(user)
    }
}

/// The name of the platform's user service manager, for messages.
pub fn manager_name() -> &'static str {
    if cfg!(target_os = "linux") {
        "systemd user unit"
    } else if cfg!(target_os = "macos") {
        "LaunchAgent"
    } else {
        "Scheduled Task"
    }
}

/// Reported when no definition is installed for a declared service.
const NOT_INSTALLED: &str = "not installed";
/// Reported when the installed definition no longer matches the declaration.
const DIFFERS: &str = "installed, differs";
/// Reported for a service declared absent that has nothing installed.
const ABSENT: &str = "absent";

#[derive(Clone, Debug, Serialize)]
pub struct UserServiceStatus {
    pub name: String,
    pub scope: &'static str,
    pub current: String,
    pub desired: String,
    pub action: ResourceAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builtin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub requires_tools: bool,
    pub restart: &'static str,
    /// The definition mise renders for this platform, for inspection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definition: Option<String>,
    #[serde(skip)]
    pub request: UserServiceRequest,
}

impl UserServiceStatus {
    /// Whether nothing is installed for this service.
    pub(crate) fn not_installed(&self) -> bool {
        self.current == NOT_INSTALLED || self.current == ABSENT
    }

    /// Whether the installed definition is known to match the declaration.
    ///
    /// Drift is reported as "installed, differs"; an unavailable manager or an
    /// unresolved command means the comparison could not be made at all. An
    /// apply rewrites the definition in every one of those cases, so only
    /// removal has to tell them apart.
    pub(crate) fn matches_declaration(&self) -> bool {
        !(self.current == DIFFERS
            || self.current.starts_with("unknown:")
            || self.current.starts_with("unavailable:"))
    }

    pub fn plan(&self) -> ResourcePlan {
        let mut desired = self.desired.clone();
        if let Some(check) = &self.request.restart_when
            && self.action == ResourceAction::Update
        {
            desired.push_str(&format!("; a restart waits {}", check.describe()));
        }
        let plan = ResourcePlan::new(
            ResourceId::new("user-service", &self.name),
            self.current.clone(),
            desired,
            self.action,
        );
        match &self.request.origin {
            Some(origin) => plan.with_origin(origin.clone()),
            None => plan,
        }
    }

    fn new(request: &UserServiceRequest, current: String, action: ResourceAction) -> Self {
        Self {
            name: request.name.clone(),
            scope: "user",
            current,
            desired: request.desired(),
            action,
            path: None,
            builtin: request.builtin.clone(),
            command: request.command.clone(),
            requires_tools: request.requires_tools,
            restart: request.restart.as_str(),
            definition: None,
            request: request.clone(),
        }
    }
}

/// Whether the platform's user service manager reports this service's own
/// process as running right now. A service whose installed definition
/// differs from the declaration is not it: an apply rewrites and restarts
/// that one anyway.
pub async fn is_process_running(request: &UserServiceRequest) -> Result<bool> {
    if !is_available() {
        return Ok(false);
    }
    if cfg!(target_os = "linux") {
        let unit = request.systemd_request()?;
        let status = systemd::status(std::slice::from_ref(&unit))
            .await?
            .pop()
            .expect("one status per request");
        Ok(status.state == SystemdState::Active)
    } else if cfg!(target_os = "macos") {
        let agent = request.launchd_request()?;
        let status = launchd::status(std::slice::from_ref(&agent))
            .await?
            .pop()
            .expect("one status per request");
        Ok(status.state == LaunchdState::Loaded && launchd::is_running(&agent.label).await?)
    } else {
        let task = request.scheduled_task_request();
        let status = scheduled_tasks::status(std::slice::from_ref(&task))
            .await?
            .pop()
            .expect("one status per request");
        Ok(status.state == ScheduledTaskState::Running)
    }
}

pub async fn status(requests: &[UserServiceRequest]) -> Result<Vec<UserServiceStatus>> {
    let mut out = vec![];
    for request in requests {
        out.push(status_one(request).await?);
    }
    Ok(out)
}

/// The definition mise would install for this platform, for inspection.
fn render_definition(request: &UserServiceRequest) -> Result<String> {
    if cfg!(target_os = "linux") {
        Ok(systemd::render_unit(&request.systemd_request()?))
    } else if cfg!(target_os = "macos") {
        let plist = launchd::render_plist(&request.launchd_request()?)?;
        Ok(String::from_utf8_lossy(&plist).to_string())
    } else {
        scheduled_tasks::render_xml(&request.scheduled_task_request(), "<user>")
    }
}

fn definition_path(name: &str) -> PathBuf {
    if cfg!(target_os = "linux") {
        systemd::service_unit_path(name)
    } else if cfg!(target_os = "macos") {
        launchd::agent_plist_path(name)
    } else {
        scheduled_tasks::definition_path(name)
    }
}

async fn status_one(request: &UserServiceRequest) -> Result<UserServiceStatus> {
    let path = definition_path(&request.name);
    // removal needs no command: an absent builtin is removed even when no
    // durable executable resolves
    if request.state == ServiceState::Absent {
        if !is_available() {
            let mut out = UserServiceStatus::new(
                request,
                format!("unavailable: {}", unavailable_reason()),
                ResourceAction::Unknown,
            );
            out.path = Some(path);
            return Ok(out);
        }
        let installed = if cfg!(windows) {
            scheduled_tasks::exists(&request.name).await?
        } else {
            path.exists()
        };
        let (current, action) = absent_state(installed);
        let mut out = UserServiceStatus::new(request, current.to_string(), action);
        out.path = Some(path);
        return Ok(out);
    }
    if let Some(reason) = &request.unresolved {
        return Ok(UserServiceStatus::new(
            request,
            format!("unknown: {reason}"),
            ResourceAction::Unknown,
        ));
    }
    let definition = render_definition(request)?;
    if !is_available() {
        let mut out = UserServiceStatus::new(
            request,
            format!("unavailable: {}", unavailable_reason()),
            ResourceAction::Unknown,
        );
        out.path = Some(path);
        out.definition = Some(definition);
        return Ok(out);
    }
    let (current, action) = if cfg!(target_os = "linux") {
        let unit = request.systemd_request()?;
        {
            let status = systemd::status(std::slice::from_ref(&unit))
                .await?
                .pop()
                .expect("one status per request");
            let current = match status.state {
                SystemdState::Missing => NOT_INSTALLED,
                SystemdState::Differs => DIFFERS,
                SystemdState::Active => "running",
                SystemdState::Inactive => "stopped",
            };
            (
                current,
                converge_action(status.is_desired(), status.state == SystemdState::Missing),
            )
        }
    } else if cfg!(target_os = "macos") {
        let agent = request.launchd_request()?;
        {
            let status = launchd::status(std::slice::from_ref(&agent))
                .await?
                .pop()
                .expect("one status per request");
            let running = status.loaded && launchd::is_running(&agent.label).await?;
            let (current, desired) = match status.state {
                LaunchdState::Missing => (NOT_INSTALLED, false),
                LaunchdState::Differs => (DIFFERS, false),
                LaunchdState::Unloaded => ("installed, not loaded", false),
                LaunchdState::Loaded if running => ("running", request.start()),
                LaunchdState::Loaded => ("stopped", !request.start()),
            };
            (
                current,
                converge_action(desired, status.state == LaunchdState::Missing),
            )
        }
    } else {
        let task = request.scheduled_task_request();
        {
            let status = scheduled_tasks::status(std::slice::from_ref(&task))
                .await?
                .pop()
                .expect("one status per request");
            let current = match status.state {
                ScheduledTaskState::Missing => NOT_INSTALLED,
                ScheduledTaskState::Differs => DIFFERS,
                ScheduledTaskState::Disabled => "installed, disabled",
                ScheduledTaskState::Running => "running",
                ScheduledTaskState::Ready => "stopped",
            };
            (
                current,
                converge_action(
                    status.is_desired(),
                    status.state == ScheduledTaskState::Missing,
                ),
            )
        }
    };
    let mut out = UserServiceStatus::new(request, current.to_string(), action);
    if action != ResourceAction::Noop
        && (request.start() || request.enabled)
        && let Some(path) = systemd::missing_path(&request.requires_paths)?
    {
        out.desired.push_str(&format!("; waiting for {path}"));
    }
    out.path = Some(path);
    out.definition = Some(definition);
    Ok(out)
}

fn absent_state(installed: bool) -> (&'static str, ResourceAction) {
    if installed {
        ("installed", ResourceAction::Remove)
    } else {
        (ABSENT, ResourceAction::Noop)
    }
}

fn converge_action(desired: bool, missing: bool) -> ResourceAction {
    if desired {
        ResourceAction::Noop
    } else if missing {
        ResourceAction::Create
    } else {
        ResourceAction::Update
    }
}

/// Whether this service needs a forced restart to watch this store correctly.
///
/// A `history-watch` service declared running can be stale when its process
/// does not hold this store's watch lock (its locks predate 2026.9.5 or it
/// uses a different `MISE_STATE_DIR`). It can also hold the lock while being
/// too old to read the current enrollment schema. An apply restarts either
/// case, so diagnostics only recommend it when it will act.
pub fn stale_history_watcher(request: &UserServiceRequest) -> bool {
    request.builtin.as_deref() == Some("history-watch")
        // `enabled` only decides whether it also starts at login; a service
        // declared running is meant to be running now either way
        && request.state == ServiceState::Running
        // a watcher stops on its own when history is switched off, and
        // restarting it would only stop it again
        && mise_settings::Settings::get().history.enabled
        && history_watcher_needs_restart(
            crate::history::watch::runtime::is_running(
                &crate::history::store::state_dir(),
            ),
            crate::history::health::read(&crate::history::store::state_dir())
                .as_ref()
                .and_then(crate::history::health::Health::failing_capture),
        )
}

fn history_watcher_needs_restart(watch_lock_held: bool, failing_capture: Option<&str>) -> bool {
    !watch_lock_held
        || failing_capture.is_some_and(crate::history::health::is_stale_watcher_schema_error)
}

#[derive(Default)]
pub struct ApplyReport {
    /// Why the whole section was skipped, if the manager was unavailable.
    pub skipped_reason: Option<String>,
    /// Services whose state could not be checked, even on a partial apply.
    pub unchecked: Vec<String>,
}

/// Converge the given user services.
pub async fn apply(
    requests: &[UserServiceRequest],
    dry_run: bool,
    yes: bool,
) -> Result<ApplyReport> {
    let mut report = ApplyReport::default();
    if requests.is_empty() {
        return Ok(report);
    }
    if !is_available() {
        let reason = unavailable_reason();
        debug!("user services: skipping, {reason}");
        report.skipped_reason = Some(reason);
        report.unchecked = requests.iter().map(|req| req.name.clone()).collect();
        return Ok(report);
    }
    let statuses = status(requests).await?;
    let mut targets = vec![];
    for status in &statuses {
        match status.action {
            ResourceAction::Noop => {
                if stale_history_watcher(&status.request) {
                    info!(
                        "user service {}: its process is not watching the history store; restarting it",
                        status.name
                    );
                    // a converged definition is rewritten unchanged, so the
                    // restart has to be asked for explicitly
                    targets.push((status.request.clone(), Restart::Forced));
                }
            }
            ResourceAction::Unknown => {
                report.unchecked.push(status.name.clone());
                warn!(
                    "user service {}: {}; not written",
                    status.name, status.current
                );
            }
            _ => targets.push((status.request.clone(), Restart::Converge)),
        }
    }
    let applied = statuses.len() - targets.len() - report.unchecked.len();
    if applied > 0 {
        info!("user services: {applied} service(s) already applied");
    }
    if targets.is_empty() {
        return Ok(report);
    }
    let list = targets
        .iter()
        .map(|(request, _)| request.name.clone())
        .collect::<Vec<_>>();
    if !dry_run && mise_ui::prompt::should_ask(yes) {
        let msg = format!("user services: apply {}?", list.join(", "));
        if !mise_ui::prompt::confirm(msg)?.is_yes() {
            info!("user services: skipped");
            return Ok(report);
        }
    }
    // one of these may be the history watcher, which must not wait for the
    // operation this apply is part of before it exits
    let _stopping = (!dry_run).then(crate::history::watch::stop::announce);
    // A service whose restart waits for its `restart_when` check is applied
    // after the others, as soon as its check passes.
    let mut gated = vec![];
    let mut waiting = vec![];
    for (request, mut restart) in targets {
        if request.state != ServiceState::Absent
            && !request.requires_paths.is_empty()
            && request.systemd_request()?.stage_if_waiting(dry_run, true)?
        {
            waiting.push(request.name.clone());
            if request.start() || !is_running(&request).await? {
                continue;
            }
            restart = Restart::StopOnly;
        }
        match &request.restart_when {
            Some(check) if is_running(&request).await? => gated.push(Gated {
                name: request.name.clone(),
                check: check.clone(),
                item: (request, restart),
            }),
            _ => apply_one(&request, restart, dry_run).await?,
        }
    }
    let outcome = restart_gate::apply_when_ready(
        "user services",
        gated,
        dry_run,
        async |(request, restart)| {
            if restart != Restart::StopOnly
                && request.state != ServiceState::Absent
                && !request.requires_paths.is_empty()
                && request.systemd_request()?.stage_if_waiting(dry_run, true)?
            {
                waiting.push(request.name.clone());
                if !request.start() {
                    systemd::stop_only(&request.systemd_request()?.unit, dry_run).await?;
                }
                return Ok(());
            }
            apply_one(&request, restart, dry_run).await
        },
    )
    .await?;
    if !dry_run {
        let applied = list
            .into_iter()
            .filter(|name| !outcome.held.contains(name) && !waiting.contains(name))
            .collect::<Vec<_>>();
        if !applied.is_empty() {
            info!("user services: applied {}", applied.join(", "));
        }
    }
    Ok(report)
}

/// Whether the service's process is running now, so that applying it would
/// restart or stop it.
async fn is_running(request: &UserServiceRequest) -> Result<bool> {
    if cfg!(target_os = "linux") {
        systemd::is_active(&format!("dev.mise.{}.service", request.name)).await
    } else if cfg!(target_os = "macos") {
        launchd::any_copy_running(&format!("dev.mise.{}", request.name)).await
    } else {
        scheduled_tasks::is_running(&request.scheduled_task_request().task).await
    }
}

/// Whether applying a service must restart its process even when nothing
/// about its definition changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Restart {
    /// Restart only as converging the definition requires.
    Converge,
    /// Restart regardless: the registered process is not the wanted one.
    Forced,
    /// Stop without changing enablement or the installed definition.
    StopOnly,
}

async fn apply_one(request: &UserServiceRequest, restart: Restart, dry_run: bool) -> Result<()> {
    if request.state == ServiceState::Absent {
        remove_installed(&request.name, dry_run).await?;
        return Ok(());
    }
    if cfg!(target_os = "linux") {
        if restart == Restart::StopOnly {
            return systemd::stop_only(&request.systemd_request()?.unit, dry_run).await;
        }
        // `systemctl restart` restarts a running unit whatever changed
        systemd::apply(&[request.systemd_request()?], dry_run)
            .await
            .map(|_| ())
    } else if cfg!(target_os = "macos") {
        // an apply boots the agent out and back in, which restarts it
        launchd::apply(&[request.launchd_request()?], dry_run)
            .await
            .map(|_| ())
    } else {
        // Task Scheduler keeps a running instance across an unchanged
        // registration, so a forced restart has to end and run it
        let mut task = request.scheduled_task_request();
        task.restart = restart == Restart::Forced;
        scheduled_tasks::apply(&[task], dry_run).await
    }
}

/// Remove the installed definition for `name`, declared or not. Returns
/// whether one existed.
pub async fn remove_named(name: &str, dry_run: bool) -> Result<bool> {
    // the service may be the history watcher: see `apply`
    let _stopping = (!dry_run).then(crate::history::watch::stop::announce);
    remove_installed(name, dry_run).await
}

async fn remove_installed(name: &str, dry_run: bool) -> Result<bool> {
    if !valid_name(name) {
        bail!("user service name '{name}' must contain only letters, numbers, '.', '_', or '-'");
    }
    if !is_available() {
        bail!(
            "cannot remove user service '{name}': {}",
            unavailable_reason()
        );
    }
    if cfg!(target_os = "linux") {
        systemd::remove_service(name, dry_run).await
    } else if cfg!(target_os = "macos") {
        launchd::remove_agent(name, dry_run).await
    } else {
        scheduled_tasks::remove_task(name, dry_run).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services_common::ServiceScope;

    #[test]
    fn a_service_kept_off_macos_can_share_the_name_of_an_agent() {
        let here = std::env::consts::OS;
        for (os, allowed) in [
            (r#"["linux", "windows"]"#.to_string(), true),
            (format!(r#"["macos", "{here}"]"#), false),
        ] {
            let config = crate::test_host::config_with_file(
                Path::new("/project/mise.toml"),
                &format!(
                    r#"
                    [bootstrap.services.watch]
                    scope = "user"
                    command = "/bin/watch"
                    os = {os}

                    [bootstrap.macos.launchd.agents.watch]
                    program = "/bin/watch"
                    "#
                ),
            );
            let requests = requests_from_config(config.as_ref());
            assert_eq!(requests.is_ok(), allowed, "{os}");
        }
    }

    /// A launchd agent that fails validation is skipped, but its plist may be
    /// installed: a user service of the same name must still be refused.
    #[test]
    fn a_service_cannot_take_the_name_of_an_invalid_agent() {
        let config = crate::test_host::config_with_file(
            Path::new("/project/mise.toml"),
            r#"
            [bootstrap.services.watch]
            scope = "user"
            command = "/bin/watch"

            [bootstrap.macos.launchd.agents.watch]
            program = "/bin/watch"
            keep_alive = true
            keep_alive_path_state = { "/tmp/active" = true }
            "#,
        );
        assert!(crate::launchd_from_config(config.as_ref()).is_empty());
        let err = requests_from_config(config.as_ref())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("also declared in [bootstrap.macos.launchd.agents]"),
            "{err}"
        );
    }

    fn user_config(command: &str) -> ServiceTomlConfig {
        ServiceTomlConfig {
            scope: Some(ServiceScope::User),
            command: Some(command.to_string()),
            ..Default::default()
        }
    }

    fn request(config: ServiceTomlConfig) -> UserServiceRequest {
        UserServiceRequest::from_toml_with_executable(
            "agent".to_string(),
            config,
            None,
            Some(PathBuf::from("/usr/bin/mise")),
        )
        .unwrap()
    }

    #[test]
    fn removal_only_trusts_a_definition_that_matches() {
        let request = request(user_config("sleep 100"));
        let status = |current: &str| {
            UserServiceStatus::new(&request, current.to_string(), ResourceAction::Update)
        };
        assert!(status(NOT_INSTALLED).not_installed());
        // A service declared absent reports its converged state differently.
        assert!(status(ABSENT).not_installed());
        assert!(!status(DIFFERS).not_installed());

        assert!(status("running").matches_declaration());
        assert!(status("stopped").matches_declaration());
        // Drift, an unavailable manager, and an unresolved command all mean the
        // installed definition is not known to be the declared one.
        assert!(!status(DIFFERS).matches_declaration());
        assert!(!status("unavailable: systemd user manager not available").matches_declaration());
        assert!(!status("unknown: no durable mise executable").matches_declaration());
    }

    #[test]
    fn requires_a_command_or_builtin() {
        let err = request_result(ServiceTomlConfig {
            scope: Some(ServiceScope::User),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.to_string().contains("must set `command` or `builtin`"));
        let err = request_result(ServiceTomlConfig {
            builtin: Some("history-watch".into()),
            command: Some("x".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.to_string().contains("both `builtin` and `command`"));
        let err = request_result(ServiceTomlConfig {
            builtin: Some("nope".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown builtin 'nope'; available: history-watch, tool-update")
        );
        let err = request_result(ServiceTomlConfig {
            masked: true,
            ..user_config("agent")
        })
        .unwrap_err();
        assert!(err.to_string().contains("cannot be masked"));
        let err = request_result(ServiceTomlConfig {
            on_change: super::super::services_common::ServiceChangeAction::Restart,
            ..user_config("agent")
        })
        .unwrap_err();
        assert!(err.to_string().contains("only applies to system services"));
    }

    fn request_result(config: ServiceTomlConfig) -> Result<UserServiceRequest> {
        UserServiceRequest::from_toml_with_executable(
            "agent".to_string(),
            config,
            None,
            Some(PathBuf::from("/usr/bin/mise")),
        )
    }

    /// A converged watcher service whose process is not watching this store
    /// is restarted by an apply; nothing else is. Without it an apply reports
    /// the service as already applied while no edit is saved automatically.
    #[test]
    fn a_watcher_that_is_not_watching_this_store_is_restarted() {
        assert!(!crate::history::watch::runtime::is_running(
            &crate::history::store::state_dir()
        ));
        assert!(stale_history_watcher(&request(ServiceTomlConfig {
            builtin: Some("history-watch".into()),
            ..Default::default()
        })));
        assert!(!stale_history_watcher(&request(ServiceTomlConfig {
            builtin: Some("history-watch".into()),
            state: ServiceState::Stopped,
            ..Default::default()
        })));
        // `enabled = false` only keeps it from starting at login
        assert!(stale_history_watcher(&request(ServiceTomlConfig {
            builtin: Some("history-watch".into()),
            enabled: Some(false),
            ..Default::default()
        })));
        assert!(!stale_history_watcher(&request(user_config("agent"))));
    }

    #[test]
    fn a_watcher_with_a_legacy_enrollment_error_is_restarted() {
        let legacy_error =
            "unknown field `exclude`, expected one of `path`, `autosave`, `encrypt`, `variants`";
        assert!(history_watcher_needs_restart(true, Some(legacy_error)));
        assert!(history_watcher_needs_restart(false, None));
        assert!(!history_watcher_needs_restart(
            true,
            Some(
                "unknown field `future`, expected one of `path`, `autosave`, `encrypt`, `variants`"
            ),
        ));
        assert!(!history_watcher_needs_restart(true, None));
    }

    /// Task Scheduler keeps a running instance across an unchanged
    /// registration, so the forced restart has to reach its request: without
    /// it an apply rewrites the same definition and leaves the old process.
    #[test]
    fn a_forced_restart_reaches_the_scheduled_task() {
        let request = request(ServiceTomlConfig {
            builtin: Some("history-watch".into()),
            ..Default::default()
        });
        assert!(!request.scheduled_task_request().restart);
        let mut forced = request.scheduled_task_request();
        forced.restart = true;
        assert!(forced.start);
    }

    #[test]
    fn builtin_expands_through_the_durable_executable() {
        let request = request(ServiceTomlConfig {
            builtin: Some("history-watch".into()),
            ..Default::default()
        });
        assert_eq!(request.command.as_deref(), Some("/usr/bin/mise dot watch"));
        assert_eq!(request.restart, ServiceRestart::OnFailure);
        assert_eq!(request.nice, Some(10));
        assert!(request.description.is_some());
        assert!(request.unresolved.is_none());
        let unit = systemd::render_unit(&request.systemd_request().unwrap());
        assert!(unit.contains("StartLimitIntervalSec=300\nStartLimitBurst=3\n"));
        let agent = request.launchd_request().unwrap();
        assert_eq!(agent.throttle_interval, Some(300));

        let staged = UserServiceRequest::from_toml_with_executable(
            "agent".to_string(),
            ServiceTomlConfig {
                builtin: Some("history-watch".into()),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        assert!(staged.command.is_none());
        assert!(
            staged
                .unresolved
                .as_deref()
                .unwrap()
                .contains("no durable mise executable")
        );
    }

    #[test]
    fn tool_update_builtin_runs_the_watch_loop() {
        let request = request(ServiceTomlConfig {
            builtin: Some("tool-update".into()),
            ..Default::default()
        });
        assert_eq!(
            request.command.as_deref(),
            Some("/usr/bin/mise __tool-update --watch")
        );
        assert_eq!(request.restart, ServiceRestart::OnFailure);
        let unit = systemd::render_unit(&request.systemd_request().unwrap());
        assert!(unit.contains("StartLimitIntervalSec=300\nStartLimitBurst=3\n"));
        assert_eq!(
            request.launchd_request().unwrap().throttle_interval,
            Some(300)
        );
    }

    #[test]
    fn configured_durable_mise_is_outside_staging() {
        // a durable directory outside the temp directory, which never is;
        // the checkout itself may sit under it
        let Some(parent) = [
            Some(PathBuf::from(env!("CARGO_MANIFEST_DIR"))),
            std::env::home_dir(),
        ]
        .into_iter()
        .flatten()
        .find(|dir| durable_behind(dir)) else {
            return;
        };
        let home = tempfile::tempdir_in(parent).unwrap();
        let installed = home.path().join("mise");
        // not installed yet: the path a real run would install to
        assert_eq!(
            configured_durable_mise(Some(installed.clone())),
            Some(installed.clone())
        );
        std::fs::write(&installed, "").unwrap();
        assert_eq!(
            configured_durable_mise(Some(installed.clone())),
            Some(installed)
        );
        assert_eq!(configured_durable_mise(Some("relative/mise".into())), None);
        let staged = std::env::temp_dir().join("mise-bootstrap.abc").join("mise");
        assert_eq!(configured_durable_mise(Some(staged)), None);
        assert_eq!(configured_durable_mise(None), None);
    }

    #[test]
    fn staged_binaries_are_not_durable() {
        let temp = std::env::temp_dir();
        let temp = std::fs::canonicalize(&temp).unwrap_or(temp);
        assert!(!is_durable(
            &temp.join("mise-bootstrap.abc123").join("mise")
        ));
        assert!(!is_durable(Path::new("/tmp/mise-bootstrap.abc123/mise")));
        assert!(is_durable(Path::new("/usr/bin/mise")));
        assert!(is_durable(Path::new("/home/me/.local/bin/mise")));
    }

    #[test]
    fn renders_a_systemd_unit() {
        let mut config = user_config("~/.local/bin/agent --serve");
        config.restart = Some(ServiceRestart::Always);
        config.environment.insert("RUST_LOG".into(), "info".into());
        config.working_directory = Some("~".into());
        let unit = systemd::render_unit(&request(config).systemd_request().unwrap());
        assert!(unit.contains("ExecStart="));
        assert!(unit.contains("agent --serve\n"));
        assert!(unit.contains("Restart=always\n"));
        assert!(unit.contains("RestartSec=5s\n"));
        assert!(!unit.contains("StartLimit"));
        assert!(unit.contains("Environment=\"RUST_LOG=info\"\n"));
        assert!(unit.contains("WorkingDirectory="));
        assert!(unit.contains("WantedBy=default.target\n"));

        let mut config = user_config("agent");
        config.enabled = Some(false);
        config.restart = Some(ServiceRestart::Never);
        let unit = systemd::render_unit(&request(config).systemd_request().unwrap());
        assert!(unit.contains("Restart=no\n"));
        assert!(!unit.contains("[Install]"));
    }

    #[test]
    fn renders_a_launch_agent() {
        let mut config = user_config("\"/Applications/My Agent.app/agent\" --serve");
        config.environment.insert("RUST_LOG".into(), "info".into());
        let agent = request(config).launchd_request().unwrap();
        assert_eq!(agent.program, "/Applications/My Agent.app/agent");
        assert_eq!(agent.args, vec!["--serve".to_string()]);
        assert!(agent.run_at_load);
        assert!(agent.kickstart);
        assert!(!agent.keep_alive);
        assert!(agent.keep_alive_on_failure);
        assert_eq!(agent.throttle_interval, None);
        let plist = String::from_utf8(launchd::render_plist(&agent).unwrap()).unwrap();
        assert!(plist.contains("<key>SuccessfulExit</key>"));
        assert!(plist.contains("<key>RUST_LOG</key>"));

        let mut config = user_config("agent");
        config.state = ServiceState::Stopped;
        config.restart = Some(ServiceRestart::Always);
        let agent = request(config).launchd_request().unwrap();
        assert!(!agent.run_at_load);
        assert!(!agent.kickstart);
        assert!(!agent.keep_alive);
        assert!(!agent.keep_alive_on_failure);

        // a disabled agent carries no KeepAlive either: launchd would read
        // it as RunAtLoad and start the agent at login
        let mut config = user_config("agent");
        config.enabled = Some(false);
        let agent = request(config).launchd_request().unwrap();
        assert!(!agent.run_at_load);
        assert!(agent.kickstart);
        assert!(!agent.keep_alive);
        assert!(!agent.keep_alive_on_failure);
        let plist = String::from_utf8(launchd::render_plist(&agent).unwrap()).unwrap();
        assert!(!plist.contains("<key>KeepAlive</key>"));
        assert!(!plist.contains("<key>RunAtLoad</key>"));
    }

    #[test]
    fn renders_a_scheduled_task() {
        let mut config = user_config("C:\\Tools\\agent.exe --serve");
        config.enabled = Some(false);
        config.restart = Some(ServiceRestart::Never);
        let task = request(config).scheduled_task_request();
        assert_eq!(task.task, "mise\\agent");
        assert!(!task.at_logon);
        assert!(!task.restart_on_failure);
        assert!(task.start);
        let xml = scheduled_tasks::render_xml(&task, "me").unwrap();
        assert!(xml.contains("<Command>C:\\Tools\\agent.exe</Command>"));
    }

    #[test]
    fn windows_restarts_failed_runs_only_for_always_and_on_failure() {
        // Task Scheduler cannot restart a clean exit: both policies become
        // "restart failed runs" (documented), and `never` sets nothing
        for restart in [ServiceRestart::Always, ServiceRestart::OnFailure] {
            let mut config = user_config("agent --serve");
            config.restart = Some(restart);
            let task = request(config).scheduled_task_request();
            assert!(task.restart_on_failure, "{restart:?}");
            let xml = scheduled_tasks::render_xml(&task, "me").unwrap();
            assert!(xml.contains("<RestartOnFailure>"), "{restart:?}");
        }
        let mut config = user_config("agent --serve");
        config.restart = Some(ServiceRestart::Never);
        let task = request(config).scheduled_task_request();
        let xml = scheduled_tasks::render_xml(&task, "me").unwrap();
        assert!(!xml.contains("<RestartOnFailure>"));
    }

    #[test]
    fn desired_state_is_readable() {
        assert_eq!(request(user_config("agent")).desired(), "running");
        let mut config = user_config("agent");
        config.enabled = Some(false);
        assert_eq!(request(config).desired(), "running (not at login)");
        let mut config = user_config("agent");
        config.state = ServiceState::Absent;
        assert_eq!(request(config).desired(), "absent");
    }
}
