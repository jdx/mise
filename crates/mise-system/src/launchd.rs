//! macOS user LaunchAgents for `[bootstrap.macos.launchd.agents]`.
//!
//! Entries are rendered to `~/Library/LaunchAgents/dev.mise.<name>.plist` and
//! loaded with `launchctl bootstrap gui/$UID ...` when explicitly applied.
//! A user with no desktop login has no `gui/$UID` domain; their agents are
//! loaded into the background `user/$UID` domain instead (see [`Session`]).

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use indexmap::IndexMap;
use jdx_err::{Result, bail};
pub use mise_config::launchd::{
    LaunchdCalendarInterval, LaunchdCalendarIntervals, LaunchdResourceLimits, LaunchdTomlConfig,
};
use plist::{Dictionary, Value};

use crate::defaults::DefaultsValue;

#[derive(Debug, Clone, PartialEq)]
pub struct LaunchdRequest {
    pub name: String,
    pub label: String,
    pub program: String,
    pub args: Vec<String>,
    pub run_at_load: bool,
    pub keep_alive: bool,
    pub keep_alive_on_failure: bool,
    pub keep_alive_crashed: bool,
    /// `KeepAlive.PathState`: path, and whether the job runs while it exists.
    pub keep_alive_path_state: IndexMap<String, bool>,
    pub start_interval: Option<u64>,
    pub throttle_interval: Option<u64>,
    pub nice: Option<i8>,
    pub process_type: Option<String>,
    pub low_priority_io: bool,
    pub abandon_process_group: bool,
    pub start_calendar_interval: Option<LaunchdCalendarIntervals>,
    pub start_on_mount: bool,
    pub queue_directories: Vec<String>,
    pub launch_events: Dictionary,
    pub environment: IndexMap<String, String>,
    pub working_directory: Option<String>,
    pub stdout_path: Option<String>,
    pub stderr_path: Option<String>,
    pub soft_resource_limits: Option<LaunchdResourceLimits>,
    pub hard_resource_limits: Option<LaunchdResourceLimits>,
    pub kickstart: bool,
    /// Holds the reload of a loaded job until this check passes.
    pub restart_when: Option<crate::restart_gate::RestartWhen>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchdState {
    Loaded,
    Unloaded,
    Differs,
    Missing,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LaunchdStatus {
    pub request: LaunchdRequest,
    pub path: PathBuf,
    pub loaded: bool,
    pub state: LaunchdState,
}

impl LaunchdRequest {
    pub(crate) fn from_toml(name: String, config: LaunchdTomlConfig) -> Result<Self> {
        Self::from_toml_as("agent", name, config)
    }

    /// Validate and build a job, naming it as a `kind` ("agent" or "daemon") in errors.
    pub(crate) fn from_toml_as(
        kind: &str,
        name: String,
        config: LaunchdTomlConfig,
    ) -> Result<Self> {
        let job = format!("{kind} '{name}'");
        if !valid_name(&name) {
            bail!("{kind} name '{name}' must contain only letters, numbers, '.', '_', or '-'");
        }
        let Some(program) = config.program.map(|s| s.trim().to_string()) else {
            bail!("{job} must set `program`");
        };
        if program.is_empty() {
            bail!("{job} must set a non-empty `program`");
        }
        if config.keep_alive && config.keep_alive_on_failure {
            bail!("{job} cannot set both `keep_alive` and `keep_alive_on_failure`");
        }
        if config.keep_alive && config.keep_alive_crashed {
            bail!("{job} cannot set both `keep_alive` and `keep_alive_crashed`");
        }
        if config.keep_alive && !config.keep_alive_path_state.is_empty() {
            bail!("{job} cannot set both `keep_alive` and `keep_alive_path_state`");
        }
        let mut expanded_paths: IndexMap<String, &str> = IndexMap::new();
        for path in config.keep_alive_path_state.keys() {
            // a POSIX check on the string, as for `queue_directories` below
            if !is_absolute_launchd_path(path) {
                bail!(
                    "{job} `keep_alive_path_state` path '{path}' must be an absolute path \
                     (launchd requires absolute paths; `~` and `~/` are expanded)"
                );
            }
            // `~/x` and the absolute path it expands to would be one plist key,
            // and the later value would silently replace the earlier one;
            // `/a/./b` and `/a//b` would be two keys for one file
            let same_file = lexical_path_key(&expand_path_string(path));
            if let Some(other) = expanded_paths.insert(same_file, path) {
                bail!(
                    "{job} `keep_alive_path_state` paths '{other}' and '{path}' name the same \
                     file; list it once"
                );
            }
        }
        if config.nice.is_some_and(|nice| !(-20..=20).contains(&nice)) {
            bail!("{job} `nice` must be between -20 and 20");
        }
        // Validated rather than passed through: launchd silently ignores a
        // `ProcessType` it does not recognize, so a typo would leave the job in
        // the default band while the config claims otherwise.
        let process_type = config
            .process_type
            .as_deref()
            .map(|value| canonical_process_type(value, &job))
            .transpose()?;
        if let Some(interval) = &config.start_calendar_interval {
            interval.validate(&job)?;
        }
        if let Some(limits) = &config.soft_resource_limits {
            limits.validate(&job, "soft_resource_limits")?;
        }
        if let Some(limits) = &config.hard_resource_limits {
            limits.validate(&job, "hard_resource_limits")?;
        }
        // setrlimit(2) refuses a soft limit above the hard limit, and launchd
        // only logs that refusal, so the job would start with its default
        // limits while the config claims otherwise.
        if let (Some(soft), Some(hard)) =
            (&config.soft_resource_limits, &config.hard_resource_limits)
        {
            for (key, soft_value) in soft.entries() {
                if let Some((_, hard_value)) = hard.entries().into_iter().find(|(k, _)| *k == key)
                    && soft_value > hard_value
                {
                    bail!(
                        "{job} `soft_resource_limits` {key} ({soft_value}) must not exceed \
                         `hard_resource_limits` {key} ({hard_value})"
                    );
                }
            }
        }
        for dir in &config.queue_directories {
            if dir.trim().is_empty() {
                bail!("{job} `queue_directories` must not contain empty entries");
            }
            // checked against the raw string rather than `Path::is_absolute` on the
            // expanded value: the plist is consumed by macOS launchd, so POSIX rules
            // apply regardless of the platform parsing the config, and on Windows
            // `Path::new("/var/spool").is_absolute()` is false (root, but no prefix)
            if !is_absolute_launchd_path(dir) {
                bail!(
                    "{job} `queue_directories` entry '{dir}' must be an absolute path \
                     (launchd requires absolute paths; `~` and `~/` are expanded)"
                );
            }
        }
        let mut launch_events = Dictionary::new();
        for (stream, events) in config.launch_events {
            let mut event_dict = Dictionary::new();
            for (event, properties) in events {
                let value =
                    DefaultsValue::from_toml(&toml::Value::Table(properties)).ok_or_else(|| {
                        jdx_err::err!(
                            "{job} `launch_events.{stream}.{event}` contains an unsupported \
                             datetime value; use strings, booleans, numbers, arrays, or tables"
                        )
                    })?;
                event_dict.insert(event, value.to_plist());
            }
            launch_events.insert(stream, Value::Dictionary(event_dict));
        }
        let restart_when = crate::restart_gate::RestartWhen::from_toml(&job, config.restart_when)?;
        Ok(Self {
            label: format!("dev.mise.{name}"),
            name,
            program,
            args: config.args,
            run_at_load: config.run_at_load,
            keep_alive: config.keep_alive,
            keep_alive_on_failure: config.keep_alive_on_failure,
            keep_alive_crashed: config.keep_alive_crashed,
            keep_alive_path_state: config.keep_alive_path_state,
            start_interval: config.start_interval,
            throttle_interval: config.throttle_interval,
            nice: config.nice,
            process_type,
            low_priority_io: config.low_priority_io,
            abandon_process_group: config.abandon_process_group,
            start_calendar_interval: config.start_calendar_interval,
            start_on_mount: config.start_on_mount,
            queue_directories: config.queue_directories,
            launch_events,
            environment: config.environment,
            working_directory: config.working_directory,
            stdout_path: config.stdout_path,
            stderr_path: config.stderr_path,
            soft_resource_limits: config.soft_resource_limits,
            hard_resource_limits: config.hard_resource_limits,
            kickstart: config.kickstart,
            restart_when,
        })
    }
}

impl std::fmt::Display for LaunchdRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.name, self.label)
    }
}

pub fn is_available() -> bool {
    cfg!(target_os = "macos") && mise_util::file::which("launchctl").is_some()
}

pub fn unavailable_reason() -> String {
    if cfg!(target_os = "macos") {
        "`launchctl` not found".to_string()
    } else {
        "only available on macos".to_string()
    }
}

pub async fn status(requests: &[LaunchdRequest]) -> Result<Vec<LaunchdStatus>> {
    let mut out = vec![];
    for req in requests {
        let path = plist_path(req);
        let loaded = is_loaded(&req.label).await?;
        let state = match std::fs::read(&path) {
            Ok(current) if plist_matches(&current, req) => {
                if loaded {
                    LaunchdState::Loaded
                } else {
                    LaunchdState::Unloaded
                }
            }
            Ok(_) => LaunchdState::Differs,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => LaunchdState::Missing,
            Err(err) => return Err(err.into()),
        };
        out.push(LaunchdStatus {
            request: req.clone(),
            path,
            loaded,
            state,
        });
    }
    Ok(out)
}

/// Install and load each agent. An agent with `restart_when` whose process
/// is running is reloaded only once its check passes; the result names the
/// agents a timed-out check left as they were.
pub async fn apply(
    requests: &[LaunchdRequest],
    dry_run: bool,
) -> Result<crate::restart_gate::Outcome> {
    let mut gated = vec![];
    for req in requests {
        match &req.restart_when {
            Some(check) if any_copy_running(&req.label).await? => {
                gated.push(crate::restart_gate::Gated {
                    name: req.to_string(),
                    check: check.clone(),
                    item: req.clone(),
                })
            }
            _ => apply_one(req, dry_run).await?,
        }
    }
    crate::restart_gate::apply_when_ready("launchd", gated, dry_run, |req| async move {
        apply_one(&req, dry_run).await
    })
    .await
}

async fn apply_one(req: &LaunchdRequest, dry_run: bool) -> Result<()> {
    {
        let path = plist_path(req);
        let domain = launchctl_domain();
        let target = format!("{domain}/{}", req.label);
        let plist = render_plist(req)?;
        if dry_run {
            miseprintln!(
                "{}",
                shell_words::join([
                    "mkdir".to_string(),
                    "-p".to_string(),
                    launch_agents_dir().display().to_string(),
                ])
            );
            miseprintln!("write {}", shell_words::join([path.display().to_string()]));
            print_stale_bootouts(&req.label).await?;
            miseprintln!(
                "{}",
                shell_words::join([
                    "launchctl".to_string(),
                    "bootout".to_string(),
                    domain.clone(),
                    path.display().to_string(),
                ])
            );
            miseprintln!(
                "{}",
                shell_words::join([
                    "launchctl".to_string(),
                    "bootstrap".to_string(),
                    domain.clone(),
                    path.display().to_string(),
                ])
            );
            miseprintln!(
                "{}",
                shell_words::join([
                    "launchctl".to_string(),
                    "enable".to_string(),
                    target.clone()
                ])
            );
            if req.kickstart {
                miseprintln!(
                    "{}",
                    shell_words::join(["launchctl".to_string(), "kickstart".to_string(), target,])
                );
            }
            return Ok(());
        }
        std::fs::create_dir_all(launch_agents_dir())?;
        std::fs::write(&path, plist)?;
        for stale in stale_domains(session(), current_uid()) {
            bootout_label(&stale, &req.label).await?;
        }
        bootout(&domain, &path).await?;
        launchctl(&[
            "bootstrap".to_string(),
            domain.clone(),
            path.to_string_lossy().to_string(),
        ])
        .await?;
        launchctl(&["enable".to_string(), target.clone()]).await?;
        if session() == Session::Background {
            warn!(
                "LaunchAgent {}: no desktop login for this user, so it was loaded into {domain}; \
                 launchd may not start it again after a restart until the user logs in. \
                 For an agent that must survive a restart, log in at the desktop and apply again",
                req.label
            );
        }
        if req.kickstart {
            // bootstrap just loaded the new definition. Do not kill a process
            // RunAtLoad/KeepAlive already started: a second spawn can wait for
            // ThrottleInterval, leaving an otherwise healthy service stopped.
            launchctl(&["kickstart".to_string(), target]).await?;
        }
    }
    Ok(())
}

/// Whether a copy of the agent that an apply would unload has a running
/// process: the one in the current domain, or one in a stale domain, such as
/// `user/<uid>` from before a desktop login, which apply boots out too.
pub(crate) async fn any_copy_running(label: &str) -> Result<bool> {
    let domains = std::iter::once(launchctl_domain())
        .chain(stale_domains(session(), current_uid()))
        .collect::<Vec<_>>();
    for domain in domains {
        if target_is_running(&format!("{domain}/{label}")).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the agent's process is currently running (not merely loaded).
pub(crate) async fn is_running(label: &str) -> Result<bool> {
    target_is_running(&format!("{}/{}", launchctl_domain(), label)).await
}

/// Whether the job `target`, such as `system/dev.mise.x`, has a running
/// process. Like [`target_is_loaded`], this needs no privilege.
pub(crate) async fn target_is_running(target: &str) -> Result<bool> {
    let output = tokio::process::Command::new("launchctl")
        .args(["print", target])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await?;
    if !output.status.success() {
        return Ok(false);
    }
    Ok(print_reports_running(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

fn print_reports_running(output: &str) -> bool {
    output.lines().map(str::trim).any(|line| {
        line.strip_prefix("state = ")
            .is_some_and(|state| state.trim() == "running")
    })
}

/// Unload (stopping its process) the agent `label` if it is loaded, keeping
/// the plist in place.
pub(crate) async fn unload(label: &str, dry_run: bool) -> Result<()> {
    let domain = launchctl_domain();
    let path = launch_agents_dir().join(format!("{label}.plist"));
    if dry_run {
        print_stale_bootouts(label).await?;
        miseprintln!(
            "{}",
            shell_words::join([
                "launchctl".to_string(),
                "bootout".to_string(),
                domain,
                path.display().to_string(),
            ])
        );
        return Ok(());
    }
    for stale in stale_domains(session(), current_uid()) {
        bootout_label(&stale, label).await?;
    }
    bootout(&domain, &path).await
}

/// Unload and delete the LaunchAgent mise wrote for `name`
/// (`dev.mise.<name>`). Returns whether a plist existed.
pub(crate) async fn remove_agent(name: &str, dry_run: bool) -> Result<bool> {
    let label = format!("dev.mise.{name}");
    let path = launch_agents_dir().join(format!("{label}.plist"));
    if !path.exists() {
        return Ok(false);
    }
    unload(&label, dry_run).await?;
    if dry_run {
        miseprintln!(
            "{}",
            shell_words::join(["rm".to_string(), path.display().to_string()])
        );
        return Ok(true);
    }
    std::fs::remove_file(&path)?;
    Ok(true)
}

/// The plist path mise uses for an agent named `name`.
pub(crate) fn agent_plist_path(name: &str) -> PathBuf {
    launch_agents_dir().join(format!("dev.mise.{name}.plist"))
}

pub(crate) fn render_plist(request: &LaunchdRequest) -> Result<Vec<u8>> {
    let mut out = vec![];
    plist::to_writer_xml(&mut out, &plist_value(request))?;
    Ok(out)
}

fn plist_value(request: &LaunchdRequest) -> Value {
    plist_value_in(request, session())
}

fn plist_value_in(request: &LaunchdRequest, session: Session) -> Value {
    Value::Dictionary(plist_dictionary(request, session.session_type()))
}

/// The plist of a job, as a dictionary a LaunchDaemon adds its keys to.
/// `session_type` is the `LimitLoadToSessionType` of an agent; a
/// LaunchDaemon, which loads into the system domain, has none.
pub(crate) fn plist_dictionary(request: &LaunchdRequest, session_type: Option<&str>) -> Dictionary {
    let mut dict = Dictionary::new();
    dict.insert("Label".into(), Value::String(request.label.clone()));
    if let Some(session_type) = session_type {
        dict.insert(
            "LimitLoadToSessionType".into(),
            Value::String(session_type.into()),
        );
    }
    let mut program_args = vec![Value::String(expand_path_string(&request.program))];
    program_args.extend(request.args.iter().cloned().map(Value::String));
    dict.insert("ProgramArguments".into(), Value::Array(program_args));
    if request.run_at_load {
        dict.insert("RunAtLoad".into(), Value::Boolean(true));
    }
    if request.keep_alive {
        dict.insert("KeepAlive".into(), Value::Boolean(true));
    } else {
        // launchd keeps the job running while any of these conditions holds
        let mut keep_alive = Dictionary::new();
        if request.keep_alive_on_failure {
            keep_alive.insert("SuccessfulExit".into(), Value::Boolean(false));
        }
        if request.keep_alive_crashed {
            keep_alive.insert("Crashed".into(), Value::Boolean(true));
        }
        if !request.keep_alive_path_state.is_empty() {
            let mut paths = Dictionary::new();
            for (path, exists) in &request.keep_alive_path_state {
                paths.insert(expand_path_string(path), Value::Boolean(*exists));
            }
            keep_alive.insert("PathState".into(), Value::Dictionary(paths));
        }
        if !keep_alive.is_empty() {
            dict.insert("KeepAlive".into(), Value::Dictionary(keep_alive));
        }
    }
    if let Some(interval) = request.start_interval {
        dict.insert("StartInterval".into(), Value::Integer(interval.into()));
    }
    if let Some(interval) = request.throttle_interval {
        dict.insert("ThrottleInterval".into(), Value::Integer(interval.into()));
    }
    if let Some(process_type) = &request.process_type {
        dict.insert("ProcessType".into(), Value::String(process_type.clone()));
    }
    if let Some(nice) = request.nice {
        dict.insert("Nice".into(), Value::Integer(nice.into()));
    }
    if request.low_priority_io {
        dict.insert("LowPriorityIO".into(), Value::Boolean(true));
    }
    if request.abandon_process_group {
        dict.insert("AbandonProcessGroup".into(), Value::Boolean(true));
    }
    if let Some(interval) = &request.start_calendar_interval {
        dict.insert(
            "StartCalendarInterval".into(),
            calendar_intervals_value(interval),
        );
    }
    if request.start_on_mount {
        dict.insert("StartOnMount".into(), Value::Boolean(true));
    }
    if !request.queue_directories.is_empty() {
        dict.insert(
            "QueueDirectories".into(),
            Value::Array(
                request
                    .queue_directories
                    .iter()
                    .map(|path| Value::String(expand_path_string(path)))
                    .collect(),
            ),
        );
    }
    if !request.launch_events.is_empty() {
        dict.insert(
            "LaunchEvents".into(),
            Value::Dictionary(request.launch_events.clone()),
        );
    }
    if !request.environment.is_empty() {
        let mut env = Dictionary::new();
        for (key, value) in &request.environment {
            env.insert(key.clone(), Value::String(value.clone()));
        }
        dict.insert("EnvironmentVariables".into(), Value::Dictionary(env));
    }
    if let Some(path) = &request.working_directory {
        dict.insert(
            "WorkingDirectory".into(),
            Value::String(expand_path_string(path)),
        );
    }
    if let Some(path) = &request.stdout_path {
        dict.insert(
            "StandardOutPath".into(),
            Value::String(expand_path_string(path)),
        );
    }
    if let Some(path) = &request.stderr_path {
        dict.insert(
            "StandardErrorPath".into(),
            Value::String(expand_path_string(path)),
        );
    }
    if let Some(limits) = &request.soft_resource_limits {
        dict.insert(
            "SoftResourceLimits".into(),
            Value::Dictionary(resource_limits_value(limits)),
        );
    }
    if let Some(limits) = &request.hard_resource_limits {
        dict.insert(
            "HardResourceLimits".into(),
            Value::Dictionary(resource_limits_value(limits)),
        );
    }
    dict
}

fn resource_limits_value(limits: &LaunchdResourceLimits) -> Dictionary {
    limits
        .entries()
        .into_iter()
        .map(|(key, value)| (key.to_string(), Value::Integer(value.into())))
        .collect()
}

fn calendar_intervals_value(intervals: &LaunchdCalendarIntervals) -> Value {
    match intervals {
        LaunchdCalendarIntervals::Single(interval) => {
            Value::Dictionary(calendar_interval_value(interval))
        }
        LaunchdCalendarIntervals::Multiple(intervals) => Value::Array(
            intervals
                .iter()
                .map(|interval| Value::Dictionary(calendar_interval_value(interval)))
                .collect(),
        ),
    }
}

fn calendar_interval_value(interval: &LaunchdCalendarInterval) -> Dictionary {
    let mut dict = Dictionary::new();
    if let Some(value) = interval.minute {
        dict.insert("Minute".into(), Value::Integer(value.into()));
    }
    if let Some(value) = interval.hour {
        dict.insert("Hour".into(), Value::Integer(value.into()));
    }
    if let Some(value) = interval.day {
        dict.insert("Day".into(), Value::Integer(value.into()));
    }
    if let Some(value) = interval.weekday {
        dict.insert("Weekday".into(), Value::Integer(value.into()));
    }
    if let Some(value) = interval.month {
        dict.insert("Month".into(), Value::Integer(value.into()));
    }
    dict
}

fn plist_matches(current: &[u8], request: &LaunchdRequest) -> bool {
    match Value::from_reader_xml(Cursor::new(current)) {
        Ok(current) => current == plist_value(request),
        Err(_) => false,
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

fn launch_agents_dir() -> PathBuf {
    mise_util::dirs::HOME.join("Library").join("LaunchAgents")
}

fn plist_path(request: &LaunchdRequest) -> PathBuf {
    launch_agents_dir().join(format!("{}.plist", request.label))
}

/// The launchd session mise loads this user's agents into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Session {
    /// The user is logged in at the desktop: the `gui/<uid>` domain, which
    /// launchd loads `~/Library/LaunchAgents` into at each login.
    Gui,
    /// The user has no desktop login (a service account, or an account
    /// reached only over SSH), so there is no `gui/<uid>` domain to load
    /// into. Agents go to the per-user `user/<uid>` domain, whose session type
    /// is `Background`; launchd only accepts an agent there whose plist asks
    /// for that session type. Nothing loads them again after a restart.
    Background,
}

impl Session {
    /// The session for a user, from what `launchctl print gui/<uid>` printed
    /// (`None` when it failed). Only a domain in the `Aqua` session is a
    /// desktop login: launchctl run outside one can resolve `gui/<uid>` to a
    /// domain that refuses agents (`125: Domain does not support specified
    /// action`).
    fn from_gui_print(output: Option<&str>) -> Self {
        let aqua = output.is_some_and(|output| {
            output
                .lines()
                .map(str::trim)
                .any(|line| line == "session = Aqua")
        });
        if aqua { Self::Gui } else { Self::Background }
    }

    fn domain(self, uid: u32) -> String {
        match self {
            Self::Gui => format!("gui/{uid}"),
            Self::Background => format!("user/{uid}"),
        }
    }

    /// The `LimitLoadToSessionType` the plist must carry. A LaunchAgent
    /// without one loads only into a GUI (`Aqua`) session.
    fn session_type(self) -> Option<&'static str> {
        match self {
            Self::Gui => None,
            Self::Background => Some("Background"),
        }
    }
}

/// The session for the current user, looked up once from
/// `launchctl print gui/<uid>`. Where launchctl cannot run at all (not
/// macOS), the answer is the GUI session, which only matters to plist
/// rendering there.
fn session() -> Session {
    static SESSION: OnceLock<Session> = OnceLock::new();
    *SESSION.get_or_init(|| {
        let gui = Session::Gui.domain(current_uid());
        let output = match std::process::Command::new("launchctl")
            .args(["print", &gui])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        {
            Ok(output) => output,
            Err(_) => return Session::Gui,
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let session = Session::from_gui_print(output.status.success().then_some(stdout.as_ref()));
        if session == Session::Background {
            debug!(
                "launchd: no {gui} domain (no desktop login); using {}",
                session.domain(current_uid())
            );
        }
        session
    })
}

fn launchctl_domain() -> String {
    session().domain(current_uid())
}

/// Domains an agent mise loaded earlier may still be loaded in, other than
/// the current one. An agent loaded while the user had no desktop login
/// stays in `user/<uid>` after they log in, so a GUI-session apply boots it
/// out of there too rather than leave a second copy running.
fn stale_domains(session: Session, uid: u32) -> Vec<String> {
    match session {
        Session::Gui => vec![Session::Background.domain(uid)],
        Session::Background => vec![],
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    current_uid_from(
        nix::unistd::geteuid().as_raw(),
        mise_util::env::var("SUDO_UID").ok().as_deref(),
    )
}

#[cfg(not(unix))]
fn current_uid() -> u32 {
    0
}

#[cfg(unix)]
fn current_uid_from(euid: u32, sudo_uid: Option<&str>) -> u32 {
    if euid == 0
        && let Some(uid) = sudo_uid.and_then(|uid| uid.parse::<u32>().ok())
        && uid != 0
    {
        return uid;
    }
    euid
}

/// Whether `path` expands to an absolute path in `expand_path_string`.
///
/// `~user/...` is deliberately excluded: `file::replace_path` only rewrites a
/// `~/` prefix, so a tilde-username path would reach launchd verbatim.
fn is_absolute_launchd_path(path: &str) -> bool {
    path == "~" || path.starts_with("~/") || path.starts_with('/')
}

/// The four bands launchd defines for `ProcessType`, in the capitalization it
/// expects.
const PROCESS_TYPES: [&str; 4] = ["Background", "Standard", "Adaptive", "Interactive"];

/// Accept exactly launchd's own spelling of a process type.
///
/// launchd compares `ProcessType` exactly and ignores a value it does not know,
/// so a wrong spelling would be accepted by the plist parser and then quietly
/// do nothing: the config would claim a band the job is not in. That is what
/// makes this worth rejecting rather than passing through.
///
/// Exact rather than case-insensitive, so that `schema/mise.json` can say the
/// same thing. The schema is an enum of these four strings, and JSON Schema has
/// no case-insensitive enum: matching loosely here would mean either an
/// unreadable character-class regex in the schema, or editors red-lining a
/// config mise accepts. One spelling keeps parser, schema and docs in exact
/// agreement, and it is the spelling Apple documents.
///
/// A value that differs only in case or surrounding space is still a typo worth
/// naming precisely, so the error suggests the canonical form rather than
/// silently accepting it.
fn canonical_process_type(value: &str, job: &str) -> Result<String> {
    if let Some(exact) = PROCESS_TYPES.iter().find(|candidate| **candidate == value) {
        return Ok((*exact).to_string());
    }
    let suggestion = PROCESS_TYPES
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(value.trim()))
        .map(|candidate| format!(" (did you mean '{candidate}'?)"))
        .unwrap_or_default();
    Err(jdx_err::err!(
        "{job} `process_type` must be one of {}, got '{value}'{suggestion}",
        PROCESS_TYPES.join(", ")
    ))
}

/// The file an absolute POSIX path names, as far as its spelling tells:
/// without empty and `.` components or a trailing `/`. `..` is kept, since
/// what it leads to depends on symlinks along the way.
fn lexical_path_key(path: &str) -> String {
    let components: Vec<&str> = path
        .split('/')
        .filter(|component| !component.is_empty() && *component != ".")
        .collect();
    format!("/{}", components.join("/"))
}

fn expand_path_string(path: &str) -> String {
    // `~/` goes through `replace_path`, which uses the same home
    if path == "~" {
        return mise_util::dirs::TILDE_HOME.to_string_lossy().to_string();
    }
    mise_util::file::replace_path(PathBuf::from(path).as_path())
        .to_string_lossy()
        .to_string()
}

async fn is_loaded(label: &str) -> Result<bool> {
    target_is_loaded(&format!("{}/{}", launchctl_domain(), label)).await
}

/// Whether launchd knows the service `target`, such as `system/dev.mise.x`.
/// `launchctl print` needs no privilege for this, even in the system domain.
pub(crate) async fn target_is_loaded(target: &str) -> Result<bool> {
    let output = tokio::process::Command::new("launchctl")
        .args(["print", target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await?;
    Ok(output.success())
}

async fn launchctl(args: &[String]) -> Result<()> {
    debug!("$ launchctl {}", shell_words::join(args));
    let output = tokio::process::Command::new("launchctl")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    if !output.status.success() {
        bail!(
            "`launchctl {}` failed: {}",
            shell_words::join(args),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

async fn bootout(domain: &str, path: &Path) -> Result<()> {
    let args = [
        "bootout".to_string(),
        domain.to_string(),
        path.to_string_lossy().to_string(),
    ];
    match launchctl(&args).await {
        Ok(()) => Ok(()),
        Err(err) if bootout_missing_error(&err.to_string()) => Ok(()),
        Err(err) => Err(err),
    }
}

/// Whether the service `label` is loaded in `domain`.
async fn loaded_in(domain: &str, label: &str) -> Result<bool> {
    Ok(tokio::process::Command::new("launchctl")
        .args(["print", &format!("{domain}/{label}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await?
        .success())
}

/// Print, for a dry run, the bootout of each copy of `label` that a real run
/// would stop in a stale domain.
async fn print_stale_bootouts(label: &str) -> Result<()> {
    for stale in stale_domains(session(), current_uid()) {
        if loaded_in(&stale, label).await? {
            miseprintln!(
                "{}",
                shell_words::join([
                    "launchctl".to_string(),
                    "bootout".to_string(),
                    format!("{stale}/{label}"),
                ])
            );
        }
    }
    Ok(())
}

/// Boot the service `label` out of `domain` by name, if it is loaded there.
async fn bootout_label(domain: &str, label: &str) -> Result<()> {
    if !loaded_in(domain, label).await? {
        return Ok(());
    }
    let target = format!("{domain}/{label}");
    match launchctl(&["bootout".to_string(), target]).await {
        Ok(()) => Ok(()),
        Err(err) if bootout_missing_error(&err.to_string()) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) fn bootout_missing_error(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("no such process")
        || error.contains("could not find specified service")
        || error.contains("could not find service")
        || error.contains("service is not loaded")
        || error.contains("not in domain")
        // macOS (Darwin 27) returns EIO for `launchctl bootout` of a
        // service that is not currently loaded, not "No such process".
        // The trailing colon scopes this to errno 5 exactly, so codes
        // like 50/51 are not swallowed.
        || error.contains("boot-out failed: 5:")
        // the domain itself is gone (`gui/<uid>` after the user logged
        // out), so nothing can be loaded in it
        || error.contains("could not find domain")
        || error.contains("boot-out failed: 112:")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request_with_process_type(value: &str) -> Result<LaunchdRequest> {
        LaunchdRequest::from_toml(
            "band".into(),
            LaunchdTomlConfig {
                program: Some("/bin/echo".into()),
                process_type: Some(value.into()),
                ..Default::default()
            },
        )
    }

    /// The four launchd spells, and only those, so `schema/mise.json` can carry
    /// the same enum without an editor red-lining a config mise accepts.
    #[test]
    fn process_type_accepts_launchds_own_spelling() {
        for expected in ["Background", "Standard", "Adaptive", "Interactive"] {
            let request = request_with_process_type(expected).unwrap();
            assert_eq!(request.process_type.as_deref(), Some(expected));
        }
    }

    /// Rejected rather than passed through: launchd would accept the plist and
    /// silently ignore the key, so the config would claim a band the job is not
    /// in.
    #[test]
    fn an_unknown_process_type_is_an_error() {
        for input in ["Realtime", "bg", "", "Backgroundd"] {
            assert!(
                request_with_process_type(input).is_err(),
                "{input:?} should be rejected"
            );
        }
    }

    /// A near miss is the likely typo, and the one a bare list of valid values
    /// reads as unhelpful for, so the error names the exact fix. Still an
    /// error: accepting it is what would put the schema and the parser at odds.
    #[test]
    fn a_near_miss_process_type_suggests_the_exact_spelling() {
        for input in ["background", "  Adaptive  ", "INTERACTIVE"] {
            let err = request_with_process_type(input).unwrap_err().to_string();
            assert!(err.contains("did you mean"), "{input:?}: {err}");
        }
        // Quoted, so trailing space is visible in the message rather than
        // leaving the reader staring at an apparently correct value.
        let err = request_with_process_type("  Adaptive  ")
            .unwrap_err()
            .to_string();
        assert!(err.contains("'  Adaptive  '"), "{err}");
        assert!(err.contains("'Adaptive'"), "{err}");

        // A value that is not close to anything gets the list and no guess.
        let err = request_with_process_type("Realtime")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("did you mean"), "{err}");
    }

    #[test]
    fn optional_flags_reach_the_plist_only_when_set() {
        let config: LaunchdTomlConfig = toml::from_str(
            r#"
            program = "/bin/x"
            low_priority_io = true
            abandon_process_group = true
            start_on_mount = true
            "#,
        )
        .unwrap();
        let with = LaunchdRequest::from_toml("poll".into(), config).unwrap();
        let dict = plist_dictionary(&with, None);
        assert_eq!(dict.get("LowPriorityIO"), Some(&Value::Boolean(true)));
        assert_eq!(dict.get("AbandonProcessGroup"), Some(&Value::Boolean(true)));
        assert_eq!(dict.get("StartOnMount"), Some(&Value::Boolean(true)));

        let without = LaunchdRequest::from_toml(
            "poll".into(),
            LaunchdTomlConfig {
                program: Some("/bin/x".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let dict = plist_dictionary(&without, None);
        assert!(!dict.contains_key("LowPriorityIO"));
        assert!(!dict.contains_key("AbandonProcessGroup"));
        assert!(!dict.contains_key("StartOnMount"));
        assert!(!dict.contains_key("KeepAlive"));
    }

    fn keep_alive_of(toml: &str) -> Result<Option<Value>> {
        let config: LaunchdTomlConfig = toml::from_str(toml).unwrap();
        let request = LaunchdRequest::from_toml("watch".into(), config)?;
        Ok(plist_dictionary(&request, None).get("KeepAlive").cloned())
    }

    #[test]
    fn keep_alive_crashed_writes_the_crashed_condition() {
        let keep_alive = keep_alive_of(
            r#"
            program = "/bin/x"
            keep_alive_crashed = true
            "#,
        )
        .unwrap()
        .unwrap();
        let mut expected = Dictionary::new();
        expected.insert("Crashed".into(), Value::Boolean(true));
        assert_eq!(keep_alive, Value::Dictionary(expected));
        // `false` is the default, not launchd's inverse `Crashed = false`
        assert_eq!(
            keep_alive_of("program = \"/bin/x\"\nkeep_alive_crashed = false").unwrap(),
            None
        );
    }

    #[test]
    fn keep_alive_crashed_combines_with_the_other_conditions() {
        let keep_alive = keep_alive_of(
            r#"
            program = "/bin/x"
            keep_alive_on_failure = true
            keep_alive_crashed = true
            keep_alive_path_state = { "/tmp/active" = true }
            "#,
        )
        .unwrap()
        .unwrap();
        let dict = keep_alive.as_dictionary().unwrap();
        assert_eq!(dict.get("SuccessfulExit"), Some(&Value::Boolean(false)));
        assert_eq!(dict.get("Crashed"), Some(&Value::Boolean(true)));
        assert!(dict.get("PathState").unwrap().as_dictionary().is_some());
    }

    #[test]
    fn keep_alive_crashed_conflicts_with_keep_alive() {
        let err = keep_alive_of(
            r#"
            program = "/bin/x"
            keep_alive = true
            keep_alive_crashed = true
            "#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("cannot set both `keep_alive` and `keep_alive_crashed`"),
            "{err}"
        );
    }

    #[test]
    fn keep_alive_path_state_writes_path_conditions() {
        let keep_alive = keep_alive_of(
            r#"
            program = "/bin/x"
            keep_alive_path_state = { "~/.local/state/watch/active" = true, "/tmp/stop" = false }
            "#,
        )
        .unwrap()
        .unwrap();
        let mut paths = Dictionary::new();
        paths.insert(
            expand_path_string("~/.local/state/watch/active"),
            Value::Boolean(true),
        );
        paths.insert("/tmp/stop".into(), Value::Boolean(false));
        let mut expected = Dictionary::new();
        expected.insert("PathState".into(), Value::Dictionary(paths));
        assert_eq!(keep_alive, Value::Dictionary(expected));
        assert!(
            !expand_path_string("~/.local/state/watch/active").starts_with('~'),
            "`~/` is expanded"
        );
    }

    #[test]
    fn keep_alive_path_state_combines_with_keep_alive_on_failure() {
        let keep_alive = keep_alive_of(
            r#"
            program = "/bin/x"
            keep_alive_on_failure = true
            keep_alive_path_state = { "/tmp/active" = true }
            "#,
        )
        .unwrap()
        .unwrap();
        let dict = keep_alive.as_dictionary().unwrap();
        assert_eq!(dict.get("SuccessfulExit"), Some(&Value::Boolean(false)));
        assert!(dict.get("PathState").unwrap().as_dictionary().is_some());
    }

    #[test]
    fn keep_alive_path_state_is_validated() {
        let err = keep_alive_of(
            r#"
            program = "/bin/x"
            keep_alive = true
            keep_alive_path_state = { "/tmp/active" = true }
            "#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("cannot set both `keep_alive` and `keep_alive_path_state`"),
            "{err}"
        );
        for path in ["", "active", "./active", "~user/active"] {
            let err = keep_alive_of(&format!(
                "program = \"/bin/x\"\nkeep_alive_path_state = {{ \"{path}\" = true }}"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains("must be an absolute path"), "{path:?}: {err}");
        }
        // one file spelled two ways is two plist keys that launchd would both watch
        for spellings in [
            r#"{ "/tmp/active" = true, "/tmp/./active" = false }"#,
            r#"{ "/tmp/active" = true, "/tmp//active/" = false }"#,
        ] {
            let err = keep_alive_of(&format!(
                "program = \"/bin/x\"\nkeep_alive_path_state = {spellings}"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains("name the same file"), "{spellings}: {err}");
        }
        // `..` is not folded: a symlink can make `/a/b/..` other than `/a`
        assert!(
            keep_alive_of(
                r#"
                program = "/bin/x"
                keep_alive_path_state = { "/tmp/active" = true, "/tmp/x/../active" = false }
                "#,
            )
            .is_ok()
        );
        // an empty table writes nothing, so it does not conflict with `keep_alive`
        assert_eq!(
            keep_alive_of(
                r#"
                program = "/bin/x"
                keep_alive = true
                keep_alive_path_state = {}
                "#,
            )
            .unwrap(),
            Some(Value::Boolean(true))
        );
    }

    /// `~/x` beside the absolute path it expands to would be one plist key.
    /// Unix only: a Windows home is a drive-letter path, which launchd paths
    /// never are.
    #[cfg(unix)]
    #[test]
    fn keep_alive_path_state_refuses_paths_that_expand_alike() {
        let mut paths = toml::Table::new();
        paths.insert("~/active".into(), true.into());
        paths.insert(format!("{}/active", expand_path_string("~")), false.into());
        let mut config = toml::Table::new();
        config.insert("program".into(), "/bin/x".into());
        config.insert("keep_alive_path_state".into(), paths.into());
        let err = keep_alive_of(&config.to_string()).unwrap_err().to_string();
        assert!(err.contains("name the same file"), "{err}");
    }

    #[test]
    fn process_type_reaches_the_plist_only_when_set() {
        let with = request_with_process_type("Background").unwrap();
        let rendered = String::from_utf8(render_plist(&with).unwrap()).unwrap();
        assert!(rendered.contains("<key>ProcessType</key>"));
        assert!(rendered.contains("<string>Background</string>"));

        let without = LaunchdRequest::from_toml(
            "band".into(),
            LaunchdTomlConfig {
                program: Some("/bin/echo".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let rendered = String::from_utf8(render_plist(&without).unwrap()).unwrap();
        assert!(!rendered.contains("ProcessType"));
    }

    fn request_with_limits(
        soft: Option<LaunchdResourceLimits>,
        hard: Option<LaunchdResourceLimits>,
    ) -> Result<LaunchdRequest> {
        LaunchdRequest::from_toml(
            "proxy".into(),
            LaunchdTomlConfig {
                program: Some("/bin/echo".into()),
                soft_resource_limits: soft,
                hard_resource_limits: hard,
                ..Default::default()
            },
        )
    }

    /// Each limit lands under launchd's own key, and only the ones that were
    /// set: launchd reads a missing key as "leave the inherited limit alone",
    /// which a zero would not mean.
    #[test]
    fn resource_limits_reach_the_plist_under_launchds_keys() {
        let request = request_with_limits(
            Some(LaunchdResourceLimits {
                number_of_files: Some(10240),
                stack: Some(8_388_608),
                ..Default::default()
            }),
            Some(LaunchdResourceLimits {
                number_of_files: Some(65536),
                core: Some(0),
                cpu: Some(3600),
                data: Some(1),
                file_size: Some(2),
                memory_lock: Some(3),
                number_of_processes: Some(4),
                resident_set_size: Some(5),
                stack: Some(8_388_608),
            }),
        )
        .unwrap();
        let plist = render_plist(&request).unwrap();
        let dict = match Value::from_reader_xml(Cursor::new(plist.as_slice())).unwrap() {
            Value::Dictionary(dict) => dict,
            value => panic!("expected dictionary, got {value:?}"),
        };
        let soft = match dict.get("SoftResourceLimits") {
            Some(Value::Dictionary(soft)) => soft,
            value => panic!("expected SoftResourceLimits dictionary, got {value:?}"),
        };
        assert_eq!(soft.len(), 2);
        assert_eq!(
            soft.get("NumberOfFiles"),
            Some(&Value::Integer(10240.into()))
        );
        assert_eq!(soft.get("Stack"), Some(&Value::Integer(8_388_608.into())));
        let hard = match dict.get("HardResourceLimits") {
            Some(Value::Dictionary(hard)) => hard,
            value => panic!("expected HardResourceLimits dictionary, got {value:?}"),
        };
        let mut keys: Vec<_> = hard.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "CPU",
                "Core",
                "Data",
                "FileSize",
                "MemoryLock",
                "NumberOfFiles",
                "NumberOfProcesses",
                "ResidentSetSize",
                "Stack",
            ]
        );
        for (key, value) in [
            ("Core", 0),
            ("CPU", 3600),
            ("Data", 1),
            ("FileSize", 2),
            ("MemoryLock", 3),
            ("NumberOfFiles", 65536),
            ("NumberOfProcesses", 4),
            ("ResidentSetSize", 5),
            ("Stack", 8_388_608),
        ] {
            assert_eq!(hard.get(key), Some(&Value::Integer(value.into())), "{key}");
        }
        assert!(plist_matches(&plist, &request));

        let without = request_with_limits(None, None).unwrap();
        let rendered = String::from_utf8(render_plist(&without).unwrap()).unwrap();
        assert!(!rendered.contains("ResourceLimits"));
    }

    /// An empty table is almost certainly a mistake, and a soft limit above its
    /// hard limit is one setrlimit(2) refuses at launch while launchd only logs
    /// it, so both are errors here rather than plists that do nothing.
    #[test]
    fn resource_limits_are_validated() {
        let err = request_with_limits(Some(LaunchdResourceLimits::default()), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`soft_resource_limits`"), "{err}");
        let err = request_with_limits(None, Some(LaunchdResourceLimits::default()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("`hard_resource_limits`"), "{err}");

        let err = request_with_limits(
            Some(LaunchdResourceLimits {
                number_of_files: Some(65536),
                ..Default::default()
            }),
            Some(LaunchdResourceLimits {
                number_of_files: Some(10240),
                ..Default::default()
            }),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("NumberOfFiles"), "{err}");
        assert!(err.contains("65536"), "{err}");
        assert!(err.contains("10240"), "{err}");

        // Equal is fine, and a key only one side sets is not compared.
        request_with_limits(
            Some(LaunchdResourceLimits {
                number_of_files: Some(10240),
                stack: Some(1),
                ..Default::default()
            }),
            Some(LaunchdResourceLimits {
                number_of_files: Some(10240),
                core: Some(0),
                ..Default::default()
            }),
        )
        .unwrap();
    }

    #[test]
    fn test_launchd_request_validation() {
        for nice in [-21, -20, 20, 21] {
            let result = LaunchdRequest::from_toml(
                "priority".into(),
                LaunchdTomlConfig {
                    program: Some("/bin/echo".into()),
                    nice: Some(nice),
                    ..Default::default()
                },
            );
            assert_eq!(result.is_ok(), (-20..=20).contains(&nice));
        }
        let request = LaunchdRequest::from_toml(
            "my-agent".to_string(),
            LaunchdTomlConfig {
                program: Some("~/.local/bin/my-agent".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(request.label, "dev.mise.my-agent");
        assert!(LaunchdRequest::from_toml("bad/name".to_string(), Default::default()).is_err());
        assert!(
            LaunchdRequest::from_toml(
                "my-agent".to_string(),
                LaunchdTomlConfig {
                    program: Some("/bin/echo".to_string()),
                    start_calendar_interval: Some(LaunchdCalendarIntervals::Single(
                        Default::default(),
                    )),
                    ..Default::default()
                },
            )
            .is_err()
        );
        assert!(
            LaunchdRequest::from_toml(
                "my-agent".to_string(),
                LaunchdTomlConfig {
                    program: Some("/bin/echo".to_string()),
                    start_calendar_interval: Some(LaunchdCalendarIntervals::Single(
                        LaunchdCalendarInterval {
                            hour: Some(24),
                            ..Default::default()
                        }
                    )),
                    ..Default::default()
                },
            )
            .is_err()
        );
        assert!(
            LaunchdRequest::from_toml(
                "my-agent".to_string(),
                LaunchdTomlConfig {
                    program: Some("/bin/echo".to_string()),
                    start_calendar_interval: Some(LaunchdCalendarIntervals::Multiple(vec![])),
                    ..Default::default()
                },
            )
            .is_err()
        );
    }

    #[test]
    fn test_render_plist() {
        let mut environment = IndexMap::new();
        environment.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
        let request = LaunchdRequest {
            name: "sync".to_string(),
            label: "dev.mise.sync".to_string(),
            program: "/bin/echo".to_string(),
            args: vec!["hello".to_string()],
            run_at_load: true,
            keep_alive: true,
            keep_alive_on_failure: false,
            keep_alive_crashed: false,
            keep_alive_path_state: IndexMap::new(),
            start_interval: Some(60),
            throttle_interval: Some(300),
            nice: None,
            process_type: None,
            low_priority_io: false,
            abandon_process_group: false,
            start_on_mount: false,
            start_calendar_interval: Some(LaunchdCalendarIntervals::Single(
                LaunchdCalendarInterval {
                    hour: Some(2),
                    minute: Some(0),
                    ..Default::default()
                },
            )),
            queue_directories: vec!["~/Library/Queues/sync".to_string()],
            launch_events: Dictionary::new(),
            environment,
            working_directory: Some("~".to_string()),
            stdout_path: Some("~/Library/Logs/sync.log".to_string()),
            stderr_path: Some("~/Library/Logs/sync.err.log".to_string()),
            soft_resource_limits: None,
            hard_resource_limits: None,
            kickstart: false,
            restart_when: None,
        };
        let plist = render_plist(&request).unwrap();
        let dict = match Value::from_reader_xml(Cursor::new(plist.as_slice())).unwrap() {
            Value::Dictionary(dict) => dict,
            value => panic!("expected dictionary, got {value:?}"),
        };
        assert_eq!(
            dict.get("Label"),
            Some(&Value::String("dev.mise.sync".to_string()))
        );
        assert_eq!(dict.get("RunAtLoad"), Some(&Value::Boolean(true)));
        assert_eq!(dict.get("KeepAlive"), Some(&Value::Boolean(true)));
        assert_eq!(dict.get("StartInterval"), Some(&Value::Integer(60.into())));
        assert_eq!(
            dict.get("ThrottleInterval"),
            Some(&Value::Integer(300.into()))
        );
        assert_eq!(
            dict.get("QueueDirectories"),
            Some(&Value::Array(vec![Value::String(
                mise_util::dirs::HOME
                    .join("Library")
                    .join("Queues")
                    .join("sync")
                    .to_string_lossy()
                    .to_string()
            )]))
        );
        match dict.get("StartCalendarInterval") {
            Some(Value::Dictionary(interval)) => {
                assert_eq!(interval.get("Hour"), Some(&Value::Integer(2.into())));
                assert_eq!(interval.get("Minute"), Some(&Value::Integer(0.into())));
            }
            value => panic!("expected StartCalendarInterval dictionary, got {value:?}"),
        }
        assert_eq!(
            dict.get("WorkingDirectory"),
            Some(&Value::String(
                mise_util::dirs::HOME.to_string_lossy().to_string()
            ))
        );
        // joined component-by-component to match how `file::replace_path`
        // expands the `~/...` request values: the rendered string uses the
        // platform separator throughout, so `join("Library/Logs/sync.log")`
        // would keep forward slashes and mismatch on Windows
        assert_eq!(
            dict.get("StandardOutPath"),
            Some(&Value::String(
                mise_util::dirs::HOME
                    .join("Library")
                    .join("Logs")
                    .join("sync.log")
                    .to_string_lossy()
                    .to_string()
            ))
        );
        assert_eq!(
            dict.get("StandardErrorPath"),
            Some(&Value::String(
                mise_util::dirs::HOME
                    .join("Library")
                    .join("Logs")
                    .join("sync.err.log")
                    .to_string_lossy()
                    .to_string()
            ))
        );
        match dict.get("ProgramArguments") {
            Some(Value::Array(args)) => {
                assert_eq!(args[0], Value::String("/bin/echo".to_string()));
                assert_eq!(args[1], Value::String("hello".to_string()));
            }
            value => panic!("expected ProgramArguments array, got {value:?}"),
        }
        match dict.get("EnvironmentVariables") {
            Some(Value::Dictionary(env)) => {
                assert_eq!(
                    env.get("PATH"),
                    Some(&Value::String("/usr/bin:/bin".to_string()))
                );
            }
            value => panic!("expected EnvironmentVariables dictionary, got {value:?}"),
        }
        assert!(plist_matches(&plist, &request));
    }

    #[test]
    fn test_render_plist_multiple_calendar_intervals() {
        let request = LaunchdRequest {
            name: "sync".to_string(),
            label: "dev.mise.sync".to_string(),
            program: "/bin/echo".to_string(),
            args: vec![],
            run_at_load: false,
            keep_alive: false,
            keep_alive_on_failure: false,
            keep_alive_crashed: false,
            keep_alive_path_state: IndexMap::new(),
            start_interval: None,
            throttle_interval: None,
            nice: None,
            process_type: None,
            low_priority_io: false,
            abandon_process_group: false,
            start_on_mount: false,
            start_calendar_interval: Some(LaunchdCalendarIntervals::Multiple(vec![
                LaunchdCalendarInterval {
                    hour: Some(3),
                    minute: Some(0),
                    ..Default::default()
                },
                LaunchdCalendarInterval {
                    hour: Some(12),
                    weekday: Some(1),
                    ..Default::default()
                },
            ])),
            queue_directories: vec![],
            launch_events: Dictionary::new(),
            environment: IndexMap::new(),
            working_directory: None,
            stdout_path: None,
            stderr_path: None,
            soft_resource_limits: None,
            hard_resource_limits: None,
            kickstart: false,
            restart_when: None,
        };
        let plist = render_plist(&request).unwrap();
        let dict = match Value::from_reader_xml(Cursor::new(plist.as_slice())).unwrap() {
            Value::Dictionary(dict) => dict,
            value => panic!("expected dictionary, got {value:?}"),
        };
        match dict.get("StartCalendarInterval") {
            Some(Value::Array(intervals)) => {
                assert_eq!(intervals.len(), 2);
                match &intervals[0] {
                    Value::Dictionary(interval) => {
                        assert_eq!(interval.get("Hour"), Some(&Value::Integer(3.into())));
                        assert_eq!(interval.get("Minute"), Some(&Value::Integer(0.into())));
                    }
                    value => panic!("expected first calendar interval dictionary, got {value:?}"),
                }
                match &intervals[1] {
                    Value::Dictionary(interval) => {
                        assert_eq!(interval.get("Hour"), Some(&Value::Integer(12.into())));
                        assert_eq!(interval.get("Weekday"), Some(&Value::Integer(1.into())));
                    }
                    value => panic!("expected second calendar interval dictionary, got {value:?}"),
                }
            }
            value => panic!("expected StartCalendarInterval array, got {value:?}"),
        }
        assert_eq!(dict.get("ThrottleInterval"), None);
        assert_eq!(dict.get("QueueDirectories"), None);
    }

    #[test]
    fn test_render_plist_throttle_and_queue_directories() {
        let request = LaunchdRequest::from_toml(
            "sync".to_string(),
            LaunchdTomlConfig {
                program: Some("/bin/echo".to_string()),
                throttle_interval: Some(10),
                nice: None,
                process_type: None,
                queue_directories: vec![
                    "~/Library/Queues/sync".to_string(),
                    "/var/spool/sync".to_string(),
                ],
                ..Default::default()
            },
        )
        .unwrap();
        let plist = render_plist(&request).unwrap();
        let dict = match Value::from_reader_xml(Cursor::new(plist.as_slice())).unwrap() {
            Value::Dictionary(dict) => dict,
            value => panic!("expected dictionary, got {value:?}"),
        };
        assert_eq!(
            dict.get("ThrottleInterval"),
            Some(&Value::Integer(10.into()))
        );
        assert_eq!(
            dict.get("QueueDirectories"),
            Some(&Value::Array(vec![
                Value::String(
                    mise_util::dirs::HOME
                        .join("Library")
                        .join("Queues")
                        .join("sync")
                        .to_string_lossy()
                        .to_string()
                ),
                Value::String("/var/spool/sync".to_string()),
            ]))
        );
        assert!(plist_matches(&plist, &request));
    }

    #[test]
    fn launch_events_preserve_typed_properties_and_detect_changes() {
        let config: LaunchdTomlConfig = toml::from_str(
            r#"
            program = "/usr/local/bin/device-handler"

            [launch_events."com.apple.iokit.matching".usb]
            IOProviderClass = "IOUSBHostDevice"
            idVendor = 1452
            IOMatchLaunchStream = true
            Nested = { Names = ["one", "two"], Ratio = 1.5 }

            [launch_events."com.apple.notifyd.matching".notification]
            Notification = "com.example.changed"
            "#,
        )
        .unwrap();
        let mut request = LaunchdRequest::from_toml("events".into(), config).unwrap();
        let plist = render_plist(&request).unwrap();
        let value = Value::from_reader_xml(Cursor::new(&plist)).unwrap();
        let events = value
            .as_dictionary()
            .unwrap()
            .get("LaunchEvents")
            .unwrap()
            .as_dictionary()
            .unwrap();
        let usb = events["com.apple.iokit.matching"].as_dictionary().unwrap()["usb"]
            .as_dictionary()
            .unwrap();
        assert_eq!(
            usb["IOProviderClass"],
            Value::String("IOUSBHostDevice".into())
        );
        assert_eq!(usb["idVendor"], Value::Integer(1452.into()));
        assert_eq!(usb["IOMatchLaunchStream"], Value::Boolean(true));
        let nested = usb["Nested"].as_dictionary().unwrap();
        assert_eq!(
            nested["Names"],
            Value::Array(vec![
                Value::String("one".into()),
                Value::String("two".into())
            ])
        );
        assert_eq!(nested["Ratio"], Value::Real(1.5));
        let notification = events["com.apple.notifyd.matching"]
            .as_dictionary()
            .unwrap()["notification"]
            .as_dictionary()
            .unwrap();
        assert_eq!(
            notification["Notification"],
            Value::String("com.example.changed".into())
        );
        assert!(plist_matches(&plist, &request));
        request.launch_events.remove("com.apple.notifyd.matching");
        assert!(!plist_matches(&plist, &request));
        request.launch_events.clear();
        assert!(
            !plist_value(&request)
                .as_dictionary()
                .unwrap()
                .contains_key("LaunchEvents")
        );
    }

    #[test]
    fn launch_events_reject_invalid_shapes_and_datetime_values() {
        for events in [
            r#"launch_events = "invalid""#,
            r#"launch_events = { stream = { event = true } }"#,
        ] {
            let config = format!("program = '/bin/echo'\n{events}");
            assert!(toml::from_str::<LaunchdTomlConfig>(&config).is_err());
        }
        let config = toml::from_str(
            r#"
            program = "/bin/echo"
            [launch_events.stream.event]
            Nested = { Date = 2026-10-26 }
            "#,
        )
        .unwrap();
        let error = LaunchdRequest::from_toml("events".into(), config)
            .unwrap_err()
            .to_string();
        assert!(error.contains("launch_events.stream.event"), "{error}");
        assert!(error.contains("datetime"), "{error}");
    }

    #[test]
    fn test_launchd_queue_directories_validation() {
        for queue_directories in [
            vec!["".to_string()],
            vec!["   ".to_string()],
            vec!["/var/spool/sync".to_string(), "\t".to_string()],
            vec!["queues/sync".to_string()],
            vec!["./queues".to_string()],
            vec!["../queues".to_string()],
            // `~user` is not expanded by `file::replace_path`
            vec!["~user/queues".to_string()],
            vec!["/var/spool/sync".to_string(), "queues/sync".to_string()],
        ] {
            assert!(
                LaunchdRequest::from_toml(
                    "my-agent".to_string(),
                    LaunchdTomlConfig {
                        program: Some("/bin/echo".to_string()),
                        queue_directories,
                        ..Default::default()
                    },
                )
                .is_err()
            );
        }
        // `/` and `~`-rooted entries are accepted on every platform: the plist is
        // consumed by macOS launchd, not by the host parsing the config
        assert!(
            LaunchdRequest::from_toml(
                "my-agent".to_string(),
                LaunchdTomlConfig {
                    program: Some("/bin/echo".to_string()),
                    queue_directories: vec![
                        "/var/spool/sync".to_string(),
                        "~/Library/Queues/sync".to_string(),
                        "~".to_string(),
                    ],
                    ..Default::default()
                },
            )
            .is_ok()
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_current_uid_prefers_sudo_uid_for_root() {
        assert_eq!(current_uid_from(0, Some("501")), 501);
        assert_eq!(current_uid_from(0, Some("0")), 0);
        assert_eq!(current_uid_from(0, Some("not-a-uid")), 0);
        assert_eq!(current_uid_from(1000, Some("501")), 1000);
    }

    #[test]
    fn a_user_without_a_desktop_login_gets_the_background_domain() {
        let login =
            "gui/501 = {\n\ttype = login\n\tcreator = loginwindow[623]\n\tsession = Aqua\n}";
        assert_eq!(Session::from_gui_print(Some(login)), Session::Gui);
        // `launchctl print` failed: no such domain
        assert_eq!(Session::from_gui_print(None), Session::Background);
        // a domain that resolves but is not a desktop login
        let user = "user/450 = {\n\ttype = user\n\tsession = Background\n}";
        assert_eq!(Session::from_gui_print(Some(user)), Session::Background);
        assert_eq!(Session::Gui.domain(501), "gui/501");
        assert_eq!(Session::Background.domain(450), "user/450");
    }

    #[test]
    fn only_a_background_agent_asks_for_the_background_session() {
        let request = request_with_process_type("Background").unwrap();
        let gui = plist_value_in(&request, Session::Gui);
        assert!(
            !gui.as_dictionary()
                .unwrap()
                .contains_key("LimitLoadToSessionType")
        );
        let background = plist_value_in(&request, Session::Background);
        assert_eq!(
            background.as_dictionary().unwrap()["LimitLoadToSessionType"],
            Value::String("Background".into())
        );
        // a plist written for one session is rewritten for the other
        assert_ne!(gui, background);
    }

    #[test]
    fn a_gui_apply_clears_an_agent_left_in_the_background_domain() {
        assert_eq!(stale_domains(Session::Gui, 501), vec!["user/501"]);
        assert!(stale_domains(Session::Background, 450).is_empty());
    }

    #[test]
    fn test_bootout_missing_errors() {
        assert!(bootout_missing_error(
            "`launchctl bootout gui/501 foo` failed: No such process"
        ));
        assert!(bootout_missing_error(
            "`launchctl bootout gui/501 foo` failed: Could not find specified service"
        ));
        assert!(bootout_missing_error(
            "`launchctl bootout gui/501 foo` failed: Boot-out failed: 5: Input/output error"
        ));
        assert!(!bootout_missing_error(
            "`launchctl bootout gui/501 foo` failed: Boot-out failed: 1: Operation not permitted"
        ));
        assert!(!bootout_missing_error(
            "`launchctl bootout gui/501 foo` failed: Boot-out failed: 50: Network is down"
        ));
        assert!(bootout_missing_error(
            "`launchctl bootout gui/450 foo` failed: Could not find domain for user gui: 450"
        ));
        assert!(bootout_missing_error(
            "`launchctl bootout gui/450 foo` failed: Boot-out failed: 112: Could not find domain"
        ));
        // 125 is what a bootout into a domain that exists but refuses agents
        // returns; mise no longer targets one, and it is not "not loaded"
        assert!(!bootout_missing_error(
            "`launchctl bootout gui/450 foo` failed: Boot-out failed: 125: Domain does not support specified action"
        ));
    }
}
