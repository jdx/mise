//! systemd user services and timers for `[bootstrap.linux.systemd.units]`.
//!
//! Entries are rendered to `~/.config/systemd/user/dev.mise.<name>.<service|timer>`
//! and managed with `systemctl --user` when explicitly applied.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use jdx_err::{Result, bail, err};
pub use mise_config::systemd::{SystemdTomlConfig, SystemdUnitState};

const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemdUnitKind {
    Service,
    Timer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdRequest {
    pub name: String,
    pub unit: String,
    pub kind: SystemdUnitKind,
    pub description: Option<String>,
    pub after: Vec<String>,
    pub wants: Vec<String>,
    pub requires: Vec<String>,
    pub before: Vec<String>,
    pub binds_to: Vec<String>,
    pub part_of: Vec<String>,
    pub conflicts: Vec<String>,
    /// Internal restart budget for mise-owned builtins; ordinary declarations
    /// retain the service manager's defaults.
    pub start_limit: Option<(u32, u32)>,
    pub exec_start_pre: Vec<String>,
    pub exec_start: Option<String>,
    pub exec_start_post: Vec<String>,
    pub service_type: Option<String>,
    pub remain_after_exit: Option<bool>,
    pub exec_stop: Option<String>,
    pub exec_stop_post: Vec<String>,
    pub timeout_start_sec: Option<String>,
    pub timeout_stop_sec: Option<String>,
    pub no_new_privileges: Option<bool>,
    pub private_tmp: Option<bool>,
    pub environment: IndexMap<String, String>,
    pub environment_file: Vec<String>,
    pub nice: Option<i8>,
    pub umask: Option<String>,
    pub working_directory: Option<String>,
    pub restart: Option<String>,
    pub restart_sec: Option<String>,
    pub standard_output: Option<String>,
    pub standard_error: Option<String>,
    pub on_boot_sec: Option<String>,
    pub on_unit_active_sec: Option<String>,
    pub on_unit_inactive_sec: Option<String>,
    pub on_calendar: Option<String>,
    pub randomized_delay_sec: Option<String>,
    pub accuracy_sec: Option<String>,
    pub persistent: Option<bool>,
    pub timer_unit: Option<String>,
    pub start: bool,
    pub requires_paths: Vec<String>,
    pub wanted_by: Vec<String>,
    pub state: SystemdUnitState,
    /// Holds a restart or stop of the active unit until this check passes.
    pub restart_when: Option<crate::restart_gate::RestartWhen>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemdState {
    Active,
    Inactive,
    Differs,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdStatus {
    pub request: SystemdRequest,
    pub path: PathBuf,
    pub active: bool,
    pub enabled: bool,
    pub state: SystemdState,
}

impl SystemdStatus {
    pub fn is_desired(&self) -> bool {
        if self.request.is_absent() {
            return self.state == SystemdState::Missing;
        }
        match self.state {
            SystemdState::Active => self.request.start,
            SystemdState::Inactive => !self.request.start,
            SystemdState::Differs | SystemdState::Missing => false,
        }
    }

    /// The state shown by `status`. A unit declared absent is `absent` once
    /// nothing is installed for it and `present` until then.
    pub fn label(&self) -> &'static str {
        if self.request.is_absent() {
            return if self.state == SystemdState::Missing {
                "absent"
            } else {
                "present"
            };
        }
        match self.state {
            SystemdState::Active => "active",
            SystemdState::Inactive => "inactive",
            SystemdState::Differs => "differs",
            SystemdState::Missing => "missing",
        }
    }
}

/// Any timer key makes an entry a timer.
pub(crate) fn declared_kind(config: &SystemdTomlConfig) -> SystemdUnitKind {
    let is_timer = config.on_boot_sec.is_some()
        || config.on_unit_active_sec.is_some()
        || config.on_unit_inactive_sec.is_some()
        || config.on_calendar.is_some()
        || config.randomized_delay_sec.is_some()
        || config.accuracy_sec.is_some()
        || config.persistent.is_some()
        || config.unit.is_some();
    if is_timer {
        SystemdUnitKind::Timer
    } else {
        SystemdUnitKind::Service
    }
}

pub(crate) fn validate_required_paths(name: &str, paths: &[String]) -> Result<()> {
    for path in paths {
        if !path.starts_with('/') || path.contains('\0') {
            bail!("service '{name}' `requires_paths` entry '{path}' must be an absolute path");
        }
    }
    Ok(())
}

pub(crate) fn missing_path(paths: &[String]) -> Result<Option<&str>> {
    missing_path_for_manager(paths, false)
}

pub(crate) fn missing_path_for_manager(paths: &[String], system: bool) -> Result<Option<&str>> {
    for path in paths {
        let exists = match Path::new(path).try_exists() {
            Ok(exists) => exists,
            Err(e) if system && e.kind() == std::io::ErrorKind::PermissionDenied => {
                // Status and dry runs must not prompt for authentication.
                let output =
                    crate::sudo::output_quietly("test", &["-e".into(), path.clone()], &[])?;
                match output.status.code() {
                    Some(0) => true,
                    Some(1) if output.stderr.is_empty() => false,
                    _ => bail!(
                        "could not check required path '{path}': {}",
                        String::from_utf8_lossy(&output.stderr)
                    ),
                }
            }
            Err(e) => return Err(err!("checking required path '{path}': {e}")),
        };
        if !exists {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

impl SystemdRequest {
    #[cfg(target_os = "linux")]
    pub(crate) fn activation_targets(&self) -> impl Iterator<Item = String> + '_ {
        let timer = (self.kind == SystemdUnitKind::Timer).then(|| {
            self.timer_unit
                .as_deref()
                .map(resolve_timer_unit)
                .unwrap_or_else(|| sibling_unit(self))
        });
        self.wants
            .iter()
            .chain(&self.requires)
            .chain(&self.binds_to)
            .flat_map(|s| s.split_whitespace())
            .map(str::to_owned)
            .chain(timer)
    }

    pub(crate) fn stage_if_waiting(&self, dry_run: bool, user_service: bool) -> Result<bool> {
        if self.is_absent() || (!self.start && self.wanted_by.is_empty()) {
            return Ok(false);
        }
        if let Some(path) = missing_path(&self.requires_paths)? {
            // Create a new definition, but never replace or disable an existing
            // unit while its next start would be unsafe.
            let file = unit_path(self);
            if !entry_exists(&file) && !sibling_unit_path(self).exists() {
                if dry_run {
                    miseprintln!("write {}", shell_words::join([file.display().to_string()]));
                } else {
                    std::fs::create_dir_all(user_units_dir())?;
                    use std::io::Write;
                    std::fs::File::create_new(file)?.write_all(render_unit(self).as_bytes())?;
                }
            }
            let identity = if user_service {
                format!("user services: {}", self.name)
            } else {
                format!("systemd: {self}")
            };
            crate::restart_gate::wait_for_path(identity, path, dry_run)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn is_absent(&self) -> bool {
        self.state == SystemdUnitState::Absent
    }

    pub(crate) fn from_toml(name: String, config: SystemdTomlConfig) -> Result<Self> {
        if !valid_name(&name) {
            bail!("unit name '{name}' must contain only letters, numbers, '.', '_', '-', or '@'");
        }
        let kind = declared_kind(&config);
        let absent = config.state == SystemdUnitState::Absent;
        let exec_start = config.exec_start.map(|s| s.trim().to_string());
        // An absent entry only names the units to remove: neither the keys a
        // unit file needs nor the split between service and timer keys apply.
        if kind == SystemdUnitKind::Service
            && !absent
            && exec_start.as_deref().is_none_or(str::is_empty)
        {
            bail!("service unit '{name}' must set a non-empty `exec_start`");
        }
        for (field, commands) in [
            ("exec_start_pre", &config.exec_start_pre),
            ("exec_start_post", &config.exec_start_post),
            ("exec_stop_post", &config.exec_stop_post),
        ] {
            if commands.iter().any(|command| command.trim().is_empty()) {
                bail!("unit '{name}' has an empty `{field}` entry");
            }
        }
        if kind == SystemdUnitKind::Timer && !absent {
            let service_only_fields = [
                (!config.exec_start_pre.is_empty(), "exec_start_pre"),
                (exec_start.is_some(), "exec_start"),
                (!config.exec_start_post.is_empty(), "exec_start_post"),
                (config.service_type.is_some(), "type"),
                (config.remain_after_exit.is_some(), "remain_after_exit"),
                (config.exec_stop.is_some(), "exec_stop"),
                (!config.exec_stop_post.is_empty(), "exec_stop_post"),
                (config.timeout_start_sec.is_some(), "timeout_start_sec"),
                (config.timeout_stop_sec.is_some(), "timeout_stop_sec"),
                (config.no_new_privileges.is_some(), "no_new_privileges"),
                (config.private_tmp.is_some(), "private_tmp"),
                (!config.environment.is_empty(), "environment"),
                (!config.environment_file.is_empty(), "environment_file"),
                (config.nice.is_some(), "nice"),
                (config.umask.is_some(), "umask"),
                (config.working_directory.is_some(), "working_directory"),
                (config.restart.is_some(), "restart"),
                (config.restart_sec.is_some(), "restart_sec"),
                (config.restart_when.is_some(), "restart_when"),
                (!config.requires_paths.is_empty(), "requires_paths"),
                (config.standard_output.is_some(), "standard_output"),
                (config.standard_error.is_some(), "standard_error"),
            ]
            .into_iter()
            .filter_map(|(is_set, field)| is_set.then_some(field))
            .collect::<Vec<_>>();
            if !service_only_fields.is_empty() {
                bail!(
                    "timer unit '{name}' cannot set service-only directive(s): {}",
                    service_only_fields.join(", ")
                );
            }
            if config.on_boot_sec.is_none()
                && config.on_unit_active_sec.is_none()
                && config.on_unit_inactive_sec.is_none()
                && config.on_calendar.is_none()
            {
                bail!(
                    "timer unit '{name}' must set at least one of `on_boot_sec`, \
                     `on_unit_active_sec`, `on_unit_inactive_sec`, or `on_calendar`"
                );
            }
        }
        if let Some(nice) = config.nice
            && !(-20..=19).contains(&nice)
        {
            bail!("service unit '{name}' has invalid `nice` value {nice}; expected -20 through 19");
        }
        if let Some(umask) = &config.umask
            && !valid_umask(umask)
        {
            bail!(
                "service unit '{name}' has invalid `umask` value '{umask}'; expected an octal access mask from 0000 through 0777"
            );
        }
        validate_required_paths(&name, &config.requires_paths)?;
        let restart_when = crate::restart_gate::RestartWhen::from_toml(
            &format!("unit '{name}'"),
            config.restart_when,
        )?;
        let wanted_by = config.wanted_by.unwrap_or_else(|| match kind {
            SystemdUnitKind::Service => vec!["default.target".to_string()],
            SystemdUnitKind::Timer => vec!["timers.target".to_string()],
        });
        Ok(Self {
            unit: format!(
                "dev.mise.{name}.{}",
                match kind {
                    SystemdUnitKind::Service => "service",
                    SystemdUnitKind::Timer => "timer",
                }
            ),
            name,
            kind,
            description: config.description,
            after: config.after,
            wants: config.wants,
            requires: config.requires,
            before: config.before,
            binds_to: config.binds_to,
            part_of: config.part_of,
            conflicts: config.conflicts,
            start_limit: None,
            exec_start_pre: trim_all(config.exec_start_pre),
            exec_start,
            exec_start_post: trim_all(config.exec_start_post),
            service_type: config.service_type,
            remain_after_exit: config.remain_after_exit,
            exec_stop: config.exec_stop,
            exec_stop_post: trim_all(config.exec_stop_post),
            timeout_start_sec: config.timeout_start_sec,
            timeout_stop_sec: config.timeout_stop_sec,
            no_new_privileges: config.no_new_privileges,
            private_tmp: config.private_tmp,
            environment: config.environment,
            environment_file: config.environment_file,
            nice: config.nice,
            umask: config.umask,
            working_directory: config.working_directory,
            restart: config.restart,
            restart_sec: config.restart_sec,
            standard_output: config.standard_output,
            standard_error: config.standard_error,
            on_boot_sec: config.on_boot_sec,
            on_unit_active_sec: config.on_unit_active_sec,
            on_unit_inactive_sec: config.on_unit_inactive_sec,
            on_calendar: config.on_calendar,
            randomized_delay_sec: config.randomized_delay_sec,
            accuracy_sec: config.accuracy_sec,
            persistent: config.persistent,
            timer_unit: config.unit,
            start: config.start,
            requires_paths: config.requires_paths,
            wanted_by,
            state: config.state,
            restart_when,
        })
    }
}

impl std::fmt::Display for SystemdRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_absent() {
            return write!(f, "{} ({}, absent)", self.name, self.unit);
        }
        write!(f, "{} ({})", self.name, self.unit)
    }
}

pub fn is_available() -> bool {
    cfg!(target_os = "linux")
        && mise_util::file::which("systemctl").is_some()
        && sudo_invoking_user().is_none()
        && user_manager_available()
}

pub fn unavailable_reason() -> String {
    if !cfg!(target_os = "linux") {
        "only available on linux".to_string()
    } else if mise_util::file::which("systemctl").is_none() {
        "`systemctl` not found".to_string()
    } else if sudo_invoking_user().is_some() {
        "`systemctl --user` cannot target SUDO_USER; run mise as the target user".to_string()
    } else if !user_manager_available() {
        "systemd user manager not available".to_string()
    } else {
        "systemd unavailable".to_string()
    }
}

/// Why the systemd user manager of `user`, an account a root bootstrap acts
/// for, cannot be used, or `None` when it can.
pub(crate) fn unavailable_reason_for(
    user: &crate::bootstrap_user::BootstrapUser,
) -> Option<String> {
    if !cfg!(target_os = "linux") {
        Some("only available on linux".to_string())
    } else if mise_util::file::which("systemctl").is_none() {
        Some("`systemctl` not found".to_string())
    } else if !user
        .runtime_dir()
        .is_some_and(|dir| user_manager_listens(&dir))
    {
        let name = &user.name;
        Some(format!(
            "no systemd user manager runs for {name}; `linger = true` in [bootstrap.users.{name}] keeps one running"
        ))
    } else {
        None
    }
}

/// The units these declarations stand for. A unit declared absent need not
/// say whether it was a service or a timer, so it becomes one request per
/// installed `dev.mise.<name>.timer` and `dev.mise.<name>.service`, timer
/// first, each naming that unit. With neither installed it stays as declared.
pub fn resolve_absent(requests: &[SystemdRequest]) -> Vec<SystemdRequest> {
    requests
        .iter()
        .flat_map(|req| {
            if !req.is_absent() {
                return vec![req.clone()];
            }
            let installed = [
                (SystemdUnitKind::Timer, "timer"),
                (SystemdUnitKind::Service, "service"),
            ]
            .into_iter()
            .map(|(kind, suffix)| (kind, format!("dev.mise.{}.{suffix}", req.name)))
            .filter(|(_, unit)| entry_exists(&user_units_dir().join(unit)))
            .map(|(kind, unit)| SystemdRequest {
                kind,
                unit,
                ..req.clone()
            })
            .collect::<Vec<_>>();
            if installed.is_empty() {
                vec![req.clone()]
            } else {
                installed
            }
        })
        .collect()
}

pub async fn status(requests: &[SystemdRequest]) -> Result<Vec<SystemdStatus>> {
    let mut out = vec![];
    for req in &resolve_absent(requests) {
        let path = unit_path(req);
        if req.is_absent() {
            let (active, enabled, state) = if entry_exists(&path) {
                let active = is_active(&req.unit).await?;
                let state = if active {
                    SystemdState::Active
                } else {
                    SystemdState::Inactive
                };
                (active, is_enabled(&req.unit).await?, state)
            } else {
                (false, false, SystemdState::Missing)
            };
            out.push(SystemdStatus {
                request: req.clone(),
                path,
                active,
                enabled,
                state,
            });
            continue;
        }
        let current = match std::fs::read_to_string(&path) {
            Ok(current) => current,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let sibling = sibling_unit(req);
                if sibling_unit_path(req).exists() {
                    out.push(SystemdStatus {
                        request: req.clone(),
                        path,
                        active: is_active(&sibling).await?,
                        enabled: is_enabled(&sibling).await?,
                        state: SystemdState::Differs,
                    });
                    continue;
                }
                out.push(SystemdStatus {
                    request: req.clone(),
                    path,
                    active: false,
                    enabled: false,
                    state: SystemdState::Missing,
                });
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        let active = is_active(&req.unit).await?;
        let enabled = is_enabled(&req.unit).await?;
        let desired_enabled = !req.wanted_by.is_empty();
        let state = if sibling_unit_path(req).exists()
            || normalize(&current) != normalize(&render_unit(req))
            || enabled != desired_enabled
        {
            SystemdState::Differs
        } else if active {
            SystemdState::Active
        } else {
            SystemdState::Inactive
        };
        out.push(SystemdStatus {
            request: req.clone(),
            path,
            active,
            enabled,
            state,
        });
    }
    Ok(out)
}

/// Follow only dependencies that can activate another unit. Ordering alone
/// (After/Before) must not defer an unrelated service. Do this before status
/// filtering, while the target of an already-installed timer is still known.
#[cfg(target_os = "linux")]
pub(crate) fn inherit_required_paths<'a>(
    paths: &mut IndexMap<String, IndexSet<String>>,
    units: &mut [SystemdRequest],
    defined: impl Iterator<Item = &'a str>,
) {
    let mut dependents: IndexMap<String, Vec<String>> = IndexMap::new();
    for name in defined {
        let service = format!("dev.mise.{name}.service");
        let timer = format!("dev.mise.{name}.timer");
        dependents
            .entry(service.clone())
            .or_default()
            .push(timer.clone());
        dependents.entry(timer).or_default().push(service);
    }
    for req in units.iter().filter(|req| !req.is_absent()) {
        if !req.requires_paths.is_empty() {
            paths
                .entry(req.unit.clone())
                .or_default()
                .extend(req.requires_paths.iter().cloned());
        }
        for target in req.activation_targets() {
            dependents.entry(target).or_default().push(req.unit.clone());
        }
    }
    // Each path is added once per unit, even for cycles.
    let mut queue = paths.keys().cloned().collect::<Vec<_>>();
    while let Some(unit) = queue.pop() {
        if let Some(dependents) = dependents.get(&unit) {
            let required = paths[&unit].clone();
            for dependent in dependents {
                let entry = paths.entry(dependent.clone()).or_default();
                let before = entry.len();
                entry.extend(required.iter().cloned());
                if entry.len() > before {
                    queue.push(dependent.clone());
                }
            }
        }
    }
    for req in units {
        if let Some(required) = paths.get(&req.unit) {
            req.requires_paths = required.iter().cloned().collect();
        }
    }
}

pub(crate) async fn stop_only(unit: &str, dry_run: bool) -> Result<()> {
    if dry_run {
        miseprintln!("systemctl --user stop {unit}");
        Ok(())
    } else {
        stop_unit(unit).await
    }
}

/// Write, enable, and restart or stop each unit, or remove it. A unit with
/// `restart_when` that is active is changed only once its check passes; the result names
/// the units a timed-out check left as they were.
pub async fn apply(
    requests: &[SystemdRequest],
    dry_run: bool,
) -> Result<crate::restart_gate::Outcome> {
    let mut waiting = vec![];
    let mut now = vec![];
    let mut gated = vec![];
    for req in requests {
        if req.stage_if_waiting(dry_run, false)? {
            waiting.push(req.to_string());
            if !req.start && is_active(&req.unit).await? {
                // An explicit stop must preserve both the installed definition
                // and its enablement while registration is outstanding.
                if let Some(check) = &req.restart_when {
                    gated.push(crate::restart_gate::Gated {
                        name: req.to_string(),
                        check: check.clone(),
                        item: (req.clone(), true),
                    });
                } else {
                    stop_only(&req.unit, dry_run).await?;
                }
            }
            continue;
        }
        let Some(check) = &req.restart_when else {
            now.push(req.clone());
            continue;
        };
        // A removal stops the unit, so it waits the same as a restart. It
        // removes the timer and the service of a name together, so it waits
        // while the service runs. A timer is active while it only waits to
        // fire, which interrupts nothing.
        let active = if req.is_absent() {
            is_active(&format!("dev.mise.{}.service", req.name)).await?
        } else {
            is_active(&req.unit).await?
        };
        if active {
            gated.push(crate::restart_gate::Gated {
                name: req.to_string(),
                check: check.clone(),
                item: (req.clone(), false),
            });
        } else {
            now.push(req.clone());
        }
    }
    apply_now(&now, dry_run).await?;
    let mut outcome =
        crate::restart_gate::apply_when_ready("systemd", gated, dry_run, async |(req, stop)| {
            if stop {
                stop_only(&req.unit, dry_run).await
            } else if req.stage_if_waiting(dry_run, false)? {
                waiting.push(req.to_string());
                if !req.start {
                    stop_only(&req.unit, dry_run).await?;
                }
                Ok(())
            } else {
                apply_now(&[req], dry_run).await
            }
        })
        .await?;
    outcome.held.extend(waiting);
    Ok(outcome)
}

async fn apply_now(requests: &[SystemdRequest], dry_run: bool) -> Result<()> {
    let (absent, present): (Vec<_>, Vec<_>) = requests
        .iter()
        .cloned()
        .partition(SystemdRequest::is_absent);
    remove(&absent, dry_run).await?;
    let requests = present.as_slice();
    if requests.is_empty() {
        return Ok(());
    }
    if dry_run {
        for req in requests {
            miseprintln!(
                "{}",
                shell_words::join([
                    "mkdir".to_string(),
                    "-p".to_string(),
                    user_units_dir().display().to_string(),
                ])
            );
            let path = unit_path(req);
            miseprintln!("write {}", shell_words::join([path.display().to_string()]));
        }
        for req in requests {
            let sibling = sibling_unit(req);
            let sibling_path = sibling_unit_path(req);
            if sibling_path.exists() {
                miseprintln!(
                    "{}",
                    shell_words::join([
                        "systemctl".to_string(),
                        "--user".to_string(),
                        "stop".to_string(),
                        sibling.clone(),
                    ])
                );
                miseprintln!(
                    "{}",
                    shell_words::join([
                        "systemctl".to_string(),
                        "--user".to_string(),
                        "disable".to_string(),
                        sibling,
                    ])
                );
                miseprintln!(
                    "{}",
                    shell_words::join(["rm".to_string(), sibling_path.display().to_string()])
                );
            }
            miseprintln!(
                "{}",
                shell_words::join([
                    "systemctl".to_string(),
                    "--user".to_string(),
                    "disable".to_string(),
                    req.unit.clone(),
                ])
            );
        }
        miseprintln!(
            "{}",
            shell_words::join([
                "systemctl".to_string(),
                "--user".to_string(),
                "daemon-reload".to_string(),
            ])
        );
        for req in requests {
            if !req.wanted_by.is_empty() {
                miseprintln!(
                    "{}",
                    shell_words::join([
                        "systemctl".to_string(),
                        "--user".to_string(),
                        "enable".to_string(),
                        req.unit.clone(),
                    ])
                );
            }
            for args in activation_commands(req) {
                miseprintln!(
                    "{}",
                    shell_words::join(
                        ["systemctl".to_string(), "--user".to_string()]
                            .into_iter()
                            .chain(args)
                    )
                );
            }
        }
        return Ok(());
    }

    std::fs::create_dir_all(user_units_dir())?;
    for req in requests {
        let path = unit_path(req);
        let unit = render_unit(req);
        std::fs::write(&path, unit)?;
    }
    for req in requests {
        let sibling = sibling_unit(req);
        let sibling_path = sibling_unit_path(req);
        if sibling_path.exists() {
            stop_unit(&sibling).await?;
            disable_unit(&sibling).await?;
            std::fs::remove_file(sibling_path)?;
        }
        disable_unit(&req.unit).await?;
    }
    systemctl(&["daemon-reload".to_string()]).await?;
    for req in requests {
        if !req.wanted_by.is_empty() {
            systemctl(&["enable".to_string(), req.unit.clone()]).await?;
        }
        for args in activation_commands(req) {
            systemctl(&args).await?;
        }
    }
    Ok(())
}

fn activation_commands(request: &SystemdRequest) -> Vec<Vec<String>> {
    let mut commands = vec![];
    // An explicit bootstrap retry starts a new budget after the user fixes
    // the failure. Automatic manager retries remain bounded.
    if request.start && request.start_limit.is_some() {
        commands.push(vec!["reset-failed".into(), request.unit.clone()]);
    }
    commands.push(vec![
        if request.start { "restart" } else { "stop" }.into(),
        request.unit.clone(),
    ]);
    commands
}

/// Stop, disable, and delete the service unit mise wrote for `name`
/// (`dev.mise.<name>.service`), then reload the user manager. Returns whether
/// a unit file existed.
pub(crate) async fn remove_service(name: &str, dry_run: bool) -> Result<bool> {
    remove_units(&[format!("dev.mise.{name}.service")], dry_run).await
}

/// Stop, disable, and delete the units mise wrote for these entries, both the
/// `.timer` and the `.service` of each name, then reload the user manager.
/// Timers go first so none of them fires a service that is being removed.
/// A name listed more than once, as `status` lists an absent name with both
/// units installed, is removed once. Returns whether any unit file existed.
pub(crate) async fn remove(requests: &[SystemdRequest], dry_run: bool) -> Result<bool> {
    let units = ["timer", "service"]
        .into_iter()
        .flat_map(|suffix| {
            requests
                .iter()
                .map(move |req| format!("dev.mise.{}.{suffix}", req.name))
        })
        .collect::<IndexSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    remove_units(&units, dry_run).await
}

async fn remove_units(units: &[String], dry_run: bool) -> Result<bool> {
    let installed = units
        .iter()
        .map(|unit| (unit, user_units_dir().join(unit)))
        .filter(|(_, path)| entry_exists(path))
        .collect::<Vec<_>>();
    if installed.is_empty() {
        return Ok(false);
    }
    if dry_run {
        for (unit, path) in &installed {
            for verb in ["stop", "disable"] {
                miseprintln!(
                    "{}",
                    shell_words::join([
                        "systemctl".to_string(),
                        "--user".to_string(),
                        verb.to_string(),
                        unit.to_string(),
                    ])
                );
            }
            miseprintln!(
                "{}",
                shell_words::join(["rm".to_string(), path.display().to_string()])
            );
        }
        miseprintln!(
            "{}",
            shell_words::join([
                "systemctl".to_string(),
                "--user".to_string(),
                "daemon-reload".to_string(),
            ])
        );
        return Ok(true);
    }
    for (unit, path) in &installed {
        stop_unit(unit).await?;
        disable_unit(unit).await?;
        std::fs::remove_file(path)?;
    }
    systemctl(&["daemon-reload".to_string()]).await?;
    Ok(true)
}

/// The unit file path mise uses for a service named `name`.
pub(crate) fn service_unit_path(name: &str) -> PathBuf {
    user_units_dir().join(format!("dev.mise.{name}.service"))
}

pub(crate) fn render_unit(request: &SystemdRequest) -> String {
    let mut out = String::new();
    out.push_str("[Unit]\n");
    if let Some(description) = &request.description {
        out.push_str(&format!("Description={description}\n"));
    }
    for (key, units) in [
        ("After", &request.after),
        ("Before", &request.before),
        ("Wants", &request.wants),
        ("Requires", &request.requires),
        ("BindsTo", &request.binds_to),
        ("PartOf", &request.part_of),
        ("Conflicts", &request.conflicts),
    ] {
        if !units.is_empty() {
            out.push_str(&format!("{key}={}\n", units.join(" ")));
        }
    }
    if let Some((seconds, burst)) = request.start_limit {
        out.push_str(&format!(
            "StartLimitIntervalSec={seconds}\nStartLimitBurst={burst}\n"
        ));
    }
    match request.kind {
        SystemdUnitKind::Service => render_service(request, &mut out),
        SystemdUnitKind::Timer => render_timer(request, &mut out),
    }
    if !request.wanted_by.is_empty() {
        out.push_str("\n[Install]\n");
        out.push_str(&format!("WantedBy={}\n", request.wanted_by.join(" ")));
    }
    out
}

fn render_service(request: &SystemdRequest, out: &mut String) {
    out.push_str("\n[Service]\n");
    if let Some(service_type) = &request.service_type {
        out.push_str(&format!("Type={service_type}\n"));
    }
    for exec_start_pre in &request.exec_start_pre {
        out.push_str(&format!(
            "ExecStartPre={}\n",
            expand_exec_string(exec_start_pre)
        ));
    }
    if let Some(exec_start) = &request.exec_start {
        out.push_str(&format!("ExecStart={}\n", expand_exec_string(exec_start)));
    }
    for exec_start_post in &request.exec_start_post {
        out.push_str(&format!(
            "ExecStartPost={}\n",
            expand_exec_string(exec_start_post)
        ));
    }
    if let Some(remain_after_exit) = request.remain_after_exit {
        out.push_str(&format!("RemainAfterExit={}\n", yes_no(remain_after_exit)));
    }
    if let Some(exec_stop) = &request.exec_stop {
        out.push_str(&format!("ExecStop={}\n", expand_exec_string(exec_stop)));
    }
    for exec_stop_post in &request.exec_stop_post {
        out.push_str(&format!(
            "ExecStopPost={}\n",
            expand_exec_string(exec_stop_post)
        ));
    }
    if let Some(timeout_start_sec) = &request.timeout_start_sec {
        out.push_str(&format!("TimeoutStartSec={timeout_start_sec}\n"));
    }
    if let Some(timeout_stop_sec) = &request.timeout_stop_sec {
        out.push_str(&format!("TimeoutStopSec={timeout_stop_sec}\n"));
    }
    if let Some(no_new_privileges) = request.no_new_privileges {
        out.push_str(&format!("NoNewPrivileges={}\n", yes_no(no_new_privileges)));
    }
    if let Some(private_tmp) = request.private_tmp {
        out.push_str(&format!("PrivateTmp={}\n", yes_no(private_tmp)));
    }
    if let Some(path) = &request.working_directory {
        out.push_str(&format!("WorkingDirectory={}\n", expand_path_string(path)));
    }
    for (key, value) in &request.environment {
        out.push_str(&format!(
            "Environment={}\n",
            quote_environment(&format!("{key}={value}"))
        ));
    }
    for environment_file in &request.environment_file {
        // EnvironmentFile treats the entire value as a path, including spaces.
        // Quotes are literal here and make an absolute path invalid.
        out.push_str(&format!("EnvironmentFile={environment_file}\n"));
    }
    if let Some(nice) = request.nice {
        out.push_str(&format!("Nice={nice}\n"));
    }
    if let Some(umask) = &request.umask {
        out.push_str(&format!("UMask={umask}\n"));
    }
    if let Some(restart) = &request.restart {
        out.push_str(&format!("Restart={restart}\n"));
    }
    if let Some(restart_sec) = &request.restart_sec {
        out.push_str(&format!("RestartSec={restart_sec}\n"));
    }
    if let Some(standard_output) = &request.standard_output {
        out.push_str(&format!("StandardOutput={standard_output}\n"));
    }
    if let Some(standard_error) = &request.standard_error {
        out.push_str(&format!("StandardError={standard_error}\n"));
    }
}

fn valid_umask(umask: &str) -> bool {
    let valid_width = (1..=3).contains(&umask.len()) || umask.len() == 4 && umask.starts_with('0');
    valid_width
        && umask.chars().all(|c| matches!(c, '0'..='7'))
        && u16::from_str_radix(umask, 8).is_ok_and(|value| value <= 0o777)
}

fn render_timer(request: &SystemdRequest, out: &mut String) {
    out.push_str("\n[Timer]\n");
    for (key, value) in [
        ("OnBootSec", &request.on_boot_sec),
        ("OnUnitActiveSec", &request.on_unit_active_sec),
        ("OnUnitInactiveSec", &request.on_unit_inactive_sec),
        ("OnCalendar", &request.on_calendar),
        ("RandomizedDelaySec", &request.randomized_delay_sec),
        ("AccuracySec", &request.accuracy_sec),
    ] {
        if let Some(value) = value {
            out.push_str(&format!("{key}={value}\n"));
        }
    }
    if let Some(persistent) = request.persistent {
        out.push_str(&format!("Persistent={}\n", yes_no(persistent)));
    }
    if let Some(unit) = &request.timer_unit {
        out.push_str(&format!("Unit={}\n", resolve_timer_unit(unit)));
    }
}

/// systemd unit-type suffixes. A `unit` value ending in one of these is treated
/// as a fully-qualified unit name and written verbatim (e.g. pointing a timer at
/// a foreign unit). A bare name is resolved to the `dev.mise.<name>.service` unit
/// mise writes for the same-named service entry.
pub(crate) const UNIT_SUFFIXES: &[&str] = &[
    ".service",
    ".socket",
    ".device",
    ".mount",
    ".automount",
    ".swap",
    ".target",
    ".path",
    ".timer",
    ".slice",
    ".scope",
];

pub(crate) fn resolve_timer_unit(unit: &str) -> String {
    if UNIT_SUFFIXES.iter().any(|suffix| unit.ends_with(suffix)) {
        unit.to_string()
    } else {
        format!("dev.mise.{unit}.service")
    }
}

fn trim_all(values: Vec<String>) -> Vec<String> {
    values.into_iter().map(|v| v.trim().to_string()).collect()
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' || c == '@')
}

fn user_units_dir() -> PathBuf {
    mise_util::dirs::HOME
        .join(".config")
        .join("systemd")
        .join("user")
}

/// Whether a directory entry exists at `path`, counting a symlink whose target
/// is gone, so removal does not leave a dangling unit link behind.
fn entry_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn unit_path(request: &SystemdRequest) -> PathBuf {
    user_units_dir().join(&request.unit)
}

fn sibling_unit(request: &SystemdRequest) -> String {
    format!(
        "dev.mise.{}.{}",
        request.name,
        match request.kind {
            SystemdUnitKind::Service => "timer",
            SystemdUnitKind::Timer => "service",
        }
    )
}

fn sibling_unit_path(request: &SystemdRequest) -> PathBuf {
    user_units_dir().join(sibling_unit(request))
}

/// Characters systemd accepts before an `Exec*=` executable path, such as the
/// `-` that ignores a failing exit status. They may be combined (`-+`, `!!`).
const EXEC_PREFIXES: &[char] = &['@', '-', ':', '+', '!'];

/// Expand the home prefix of a quoted executable without re-tokenizing
/// systemd's command syntax or changing the arguments that follow it.
fn expand_exec_string(command: &str) -> String {
    let executable = command.trim_start_matches(EXEC_PREFIXES);
    let prefixes = &command[..command.len() - executable.len()];
    format!("{prefixes}{}", expand_executable(executable))
}

fn expand_executable(command: &str) -> String {
    for quote in ['\'', '"'] {
        if let Some(rest) = command.strip_prefix(quote)
            && let Some(rest) = rest.strip_prefix("~/")
        {
            // Replace only the home prefix. The executable's existing escapes,
            // closing quote and all arguments retain systemd's original syntax.
            let home = mise_util::dirs::HOME
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace(quote, &format!("\\{quote}"));
            return format!("{quote}{home}/{rest}");
        }
    }
    expand_path_string(command)
}

fn expand_path_string(path: &str) -> String {
    if path == "~" {
        return mise_util::dirs::HOME.to_string_lossy().to_string();
    }
    mise_util::file::replace_path(Path::new(path))
        .to_string_lossy()
        .to_string()
}

fn quote_environment(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn normalize(value: &str) -> String {
    value.replace("\r\n", "\n").trim_end().to_string()
}

fn user_manager_available() -> bool {
    if mise_util::env::var("DBUS_SESSION_BUS_ADDRESS").is_ok_and(|v| !v.is_empty()) {
        return true;
    }
    mise_util::env::var("XDG_RUNTIME_DIR")
        .map(|dir| user_manager_socket_available(Path::new(&dir)))
        .unwrap_or(false)
}

fn user_manager_socket_available(runtime_dir: &Path) -> bool {
    runtime_dir.join("systemd/private").exists() || runtime_dir.join("bus").exists()
}

/// Whether something accepts connections on a socket of the user manager. One
/// that did not exit cleanly leaves its socket behind. The socket is the
/// account's, so the check must not wait on it: a nonblocking connect fails
/// at once when a manager that hangs has a full queue.
#[cfg(target_os = "linux")]
fn user_manager_listens(runtime_dir: &Path) -> bool {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, UnixAddr, connect, socket};
    use std::os::fd::AsRawFd;

    ["systemd/private", "bus"].iter().any(|name| {
        let connected = || -> nix::Result<()> {
            let address = UnixAddr::new(&runtime_dir.join(name))?;
            let flags = SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC;
            let socket = socket(AddressFamily::Unix, SockType::Stream, flags, None)?;
            connect(socket.as_raw_fd(), &address)
        };
        connected().is_ok()
    })
}

#[cfg(not(target_os = "linux"))]
fn user_manager_listens(_runtime_dir: &Path) -> bool {
    false
}

fn sudo_invoking_user() -> Option<String> {
    if crate::sudo::is_root()
        && let Ok(sudo_user) = mise_util::env::var("SUDO_USER")
        && !sudo_user.is_empty()
        && sudo_user != "root"
    {
        Some(sudo_user)
    } else {
        None
    }
}

pub(crate) async fn is_active(unit: &str) -> Result<bool> {
    systemctl_status(&[
        "is-active".to_string(),
        "--quiet".to_string(),
        unit.to_string(),
    ])
    .await
}

async fn is_enabled(unit: &str) -> Result<bool> {
    let args = ["is-enabled".to_string(), unit.to_string()];
    debug!("$ systemctl --user {}", shell_words::join(&args));
    let mut cmd = tokio::process::Command::new("systemctl");
    cmd.arg("--user")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(SYSTEMCTL_TIMEOUT, cmd.output())
        .await
        .map_err(|_| err!("`systemctl --user {}` timed out", shell_words::join(&args)))??;
    let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
    debug!(
        "`systemctl --user {}` state: {}",
        shell_words::join(&args),
        state
    );
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if !stderr.is_empty() {
            debug!(
                "`systemctl --user {}` exited non-zero: {}",
                shell_words::join(&args),
                stderr
            );
        }
    }
    Ok(unit_file_state_is_enabled(&state))
}

fn unit_file_state_is_enabled(state: &str) -> bool {
    matches!(state, "enabled" | "enabled-runtime")
}

async fn systemctl_status(args: &[String]) -> Result<bool> {
    debug!("$ systemctl --user {}", shell_words::join(args));
    let mut cmd = tokio::process::Command::new("systemctl");
    cmd.arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(SYSTEMCTL_TIMEOUT, cmd.output())
        .await
        .map_err(|_| err!("`systemctl --user {}` timed out", shell_words::join(args)))??;
    if output.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !stderr.is_empty() {
        debug!(
            "`systemctl --user {}` exited non-zero: {}",
            shell_words::join(args),
            stderr
        );
    }
    Ok(false)
}

async fn systemctl(args: &[String]) -> Result<()> {
    debug!("$ systemctl --user {}", shell_words::join(args));
    let mut cmd = tokio::process::Command::new("systemctl");
    cmd.arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(SYSTEMCTL_TIMEOUT, cmd.output())
        .await
        .map_err(|_| err!("`systemctl --user {}` timed out", shell_words::join(args)))??;
    if !output.status.success() {
        bail!(
            "`systemctl --user {}` failed: {}",
            shell_words::join(args),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

async fn disable_unit(unit: &str) -> Result<()> {
    match systemctl(&["disable".to_string(), unit.to_string()]).await {
        Ok(()) => Ok(()),
        Err(err) if disable_unit_error_is_noop(&err.to_string()) => {
            debug!("systemd: ignoring disable for {unit}: {err}");
            Ok(())
        }
        Err(err) => Err(err),
    }
}

async fn stop_unit(unit: &str) -> Result<()> {
    match systemctl(&["stop".to_string(), unit.to_string()]).await {
        Ok(()) => Ok(()),
        Err(err) if unit_operation_error_is_noop(&err.to_string()) => {
            debug!("systemd: ignoring stop for {unit}: {err}");
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn disable_unit_error_is_noop(error: &str) -> bool {
    unit_operation_error_is_noop(error)
        || error.contains("no [Install] section")
        || error.contains("has no installation config")
        || error.contains("is a static unit")
}

fn unit_operation_error_is_noop(error: &str) -> bool {
    error.contains("does not exist") || error.contains("not loaded")
}

#[cfg(test)]
mod tests {
    #[test]
    fn explicit_builtin_start_resets_its_budget_before_restart() {
        let mut request = super::SystemdRequest::from_toml(
            "watch".into(),
            super::SystemdTomlConfig {
                exec_start: Some("/bin/true".into()),
                start: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            super::activation_commands(&request),
            vec![vec![
                "restart".to_string(),
                "dev.mise.watch.service".to_string()
            ]]
        );
        request.start_limit = Some((300, 3));
        assert_eq!(
            super::activation_commands(&request),
            vec![
                vec![
                    "reset-failed".to_string(),
                    "dev.mise.watch.service".to_string()
                ],
                vec!["restart".to_string(), "dev.mise.watch.service".to_string()],
            ]
        );
        request.start = false;
        assert_eq!(
            super::activation_commands(&request),
            vec![vec![
                "stop".to_string(),
                "dev.mise.watch.service".to_string()
            ]]
        );
    }

    #[test]
    fn quoted_executable_home_expands_without_changing_arguments() {
        for quote in ['\'', '"'] {
            let command = format!("{quote}~/.local/my agent{quote} --serve '$VALUE' %i");
            // This is systemd syntax even when the test runs on Windows:
            // escape the home prefix, but preserve the command's literal '/'.
            let home = mise_util::dirs::HOME
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace(quote, &format!("\\{quote}"));
            assert_eq!(
                super::expand_exec_string(&command),
                format!("{quote}{home}/.local/my agent{quote} --serve '$VALUE' %i")
            );
            let rest = format!(".local/agent\\{quote}name\\x20bin{quote} --serve %i");
            assert_eq!(
                super::expand_exec_string(&format!("{quote}~/{rest}")),
                format!("{quote}{home}/{rest}")
            );
        }
        assert_eq!(
            super::expand_exec_string("/bin/echo '~/literal'"),
            "/bin/echo '~/literal'"
        );
    }

    #[test]
    fn exec_prefixes_are_kept_ahead_of_the_expanded_home() {
        let home = mise_util::dirs::HOME.to_string_lossy().to_string();
        for prefix in ["-", "@", ":", "+", "!", "!!", "-+", "-@"] {
            assert_eq!(
                super::expand_exec_string(&format!("{prefix}~/bin/check --quiet")),
                format!("{prefix}{}", expand_path_string("~/bin/check --quiet"))
            );
            assert_eq!(
                super::expand_exec_string(&format!("{prefix}'~/my bin/check'")),
                format!("{prefix}'{}/my bin/check'", home.replace('\\', "\\\\"))
            );
        }
        assert_eq!(
            super::expand_exec_string("-/usr/bin/check"),
            "-/usr/bin/check"
        );
    }

    use super::*;

    #[test]
    fn test_systemd_request_validation() {
        let request = SystemdRequest::from_toml(
            "my-service".to_string(),
            SystemdTomlConfig {
                exec_start: Some("~/.local/bin/my-service".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(request.unit, "dev.mise.my-service.service");
        assert_eq!(request.wanted_by, vec!["default.target"]);
        assert!(SystemdRequest::from_toml("bad/name".to_string(), Default::default()).is_err());

        let err = SystemdRequest::from_toml(
            "modifier-only-timer".to_string(),
            SystemdTomlConfig {
                persistent: Some(true),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("must set at least one"));

        let err = SystemdRequest::from_toml(
            "invalid-timer".to_string(),
            SystemdTomlConfig {
                on_boot_sec: Some("1min".to_string()),
                restart: Some("on-failure".to_string()),
                environment: IndexMap::from([("KEY".to_string(), "value".to_string())]),
                environment_file: vec!["%h/.config/service.env".to_string()],
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("restart"));
        assert!(err.to_string().contains("environment"));
        assert!(err.to_string().contains("environment_file"));

        let err = SystemdRequest::from_toml(
            "invalid-nice".to_string(),
            SystemdTomlConfig {
                exec_start: Some("/bin/true".to_string()),
                nice: Some(20),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("-20 through 19"));

        let err = SystemdRequest::from_toml(
            "invalid-umask".to_string(),
            SystemdTomlConfig {
                exec_start: Some("/bin/true".to_string()),
                umask: Some("0888".to_string()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("octal access mask"));
    }

    #[test]
    fn test_render_unit() {
        let mut environment = IndexMap::new();
        environment.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
        environment.insert("QUOTED".to_string(), "hello \"there\"".to_string());
        let request = SystemdRequest::from_toml(
            "sync".to_string(),
            SystemdTomlConfig {
                description: Some("sync files".to_string()),
                after: vec!["network-online.target".to_string()],
                wants: vec!["network-online.target".to_string()],
                requires: vec!["credentials.service".to_string()],
                exec_start: Some("~/.local/bin/sync --watch".to_string()),
                service_type: Some("oneshot".to_string()),
                remain_after_exit: Some(true),
                exec_stop: Some("~/.local/bin/sync --stop".to_string()),
                timeout_start_sec: Some("120".to_string()),
                timeout_stop_sec: Some("30".to_string()),
                no_new_privileges: Some(true),
                private_tmp: Some(true),
                environment,
                environment_file: vec![
                    "-%h/.config/sync.env".to_string(),
                    "%h/.config/sync config.env".to_string(),
                ],
                nice: Some(10),
                umask: Some("0007".to_string()),
                working_directory: Some("~".to_string()),
                restart: Some("on-failure".to_string()),
                restart_sec: Some("5s".to_string()),
                standard_output: Some("append:%h/.local/state/sync.log".to_string()),
                standard_error: Some("journal".to_string()),
                start: true,
                wanted_by: Some(vec!["default.target".to_string()]),
                ..Default::default()
            },
        )
        .unwrap();
        let unit = render_unit(&request);
        assert!(unit.contains("[Unit]\n"));
        assert!(unit.contains("Description=sync files\n"));
        assert!(unit.contains("After=network-online.target\n"));
        assert!(unit.contains("Wants=network-online.target\n"));
        assert!(unit.contains("Requires=credentials.service\n"));
        assert!(unit.contains(&format!(
            "ExecStart={}\n",
            expand_path_string("~/.local/bin/sync --watch")
        )));
        assert!(unit.contains("Type=oneshot\n"));
        assert!(unit.contains("RemainAfterExit=yes\n"));
        assert!(unit.contains(&format!(
            "ExecStop={}\n",
            expand_path_string("~/.local/bin/sync --stop")
        )));
        assert!(unit.contains("TimeoutStartSec=120\n"));
        assert!(unit.contains("TimeoutStopSec=30\n"));
        assert!(unit.contains("NoNewPrivileges=yes\n"));
        assert!(unit.contains("PrivateTmp=yes\n"));
        assert!(unit.contains(&format!("WorkingDirectory={}\n", expand_path_string("~"))));
        assert!(unit.contains("Environment=\"PATH=/usr/bin:/bin\"\n"));
        assert!(unit.contains("Environment=\"QUOTED=hello \\\"there\\\"\"\n"));
        assert!(unit.contains("EnvironmentFile=-%h/.config/sync.env\n"));
        assert!(unit.contains("EnvironmentFile=%h/.config/sync config.env\n"));
        assert!(unit.contains("Nice=10\n"));
        assert!(unit.contains("UMask=0007\n"));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("RestartSec=5s\n"));
        assert!(unit.contains("StandardOutput=append:%h/.local/state/sync.log\n"));
        assert!(unit.contains("StandardError=journal\n"));
        assert!(unit.contains("[Install]\nWantedBy=default.target\n"));
    }

    #[test]
    fn test_render_session_unit_directives() {
        let request = SystemdRequest::from_toml(
            "panel".to_string(),
            SystemdTomlConfig {
                after: vec!["graphical-session.target".to_string()],
                before: vec!["xdg-desktop-autostart.target".to_string()],
                binds_to: vec!["wayland-session.target".to_string()],
                part_of: vec!["graphical-session.target".to_string()],
                conflicts: vec!["other-panel.service".to_string()],
                exec_start_pre: vec![
                    " /usr/bin/check-display ".to_string(),
                    "-~/bin/optional-check".to_string(),
                ],
                exec_start: Some("/usr/bin/panel".to_string()),
                exec_start_post: vec!["/usr/bin/notify ready".to_string()],
                exec_stop: Some("/usr/bin/panel --quit".to_string()),
                exec_stop_post: vec!["-/usr/bin/cleanup".to_string()],
                start: true,
                wanted_by: Some(vec!["graphical-session.target".to_string()]),
                ..Default::default()
            },
        )
        .unwrap();
        let unit = render_unit(&request);
        let expected = format!(
            "[Unit]\n\
             After=graphical-session.target\n\
             Before=xdg-desktop-autostart.target\n\
             BindsTo=wayland-session.target\n\
             PartOf=graphical-session.target\n\
             Conflicts=other-panel.service\n\
             \n\
             [Service]\n\
             ExecStartPre=/usr/bin/check-display\n\
             ExecStartPre=-{}\n\
             ExecStart=/usr/bin/panel\n\
             ExecStartPost=/usr/bin/notify ready\n\
             ExecStop=/usr/bin/panel --quit\n\
             ExecStopPost=-/usr/bin/cleanup\n\
             \n\
             [Install]\n\
             WantedBy=graphical-session.target\n",
            expand_path_string("~/bin/optional-check")
        );
        assert_eq!(unit, expected);
    }

    #[test]
    fn test_timer_rejects_service_lifecycle_commands() {
        for (field, config) in [
            (
                "exec_start_pre",
                SystemdTomlConfig {
                    exec_start_pre: vec!["/bin/true".to_string()],
                    ..Default::default()
                },
            ),
            (
                "exec_start_post",
                SystemdTomlConfig {
                    exec_start_post: vec!["/bin/true".to_string()],
                    ..Default::default()
                },
            ),
            (
                "exec_stop_post",
                SystemdTomlConfig {
                    exec_stop_post: vec!["/bin/true".to_string()],
                    ..Default::default()
                },
            ),
        ] {
            let err = SystemdRequest::from_toml(
                "tick".to_string(),
                SystemdTomlConfig {
                    on_calendar: Some("hourly".to_string()),
                    part_of: vec!["graphical-session.target".to_string()],
                    ..config
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("service-only"), "{err}");
            assert!(err.to_string().contains(field), "{err}");
        }
        let timer = SystemdRequest::from_toml(
            "tick".to_string(),
            SystemdTomlConfig {
                on_calendar: Some("hourly".to_string()),
                part_of: vec!["graphical-session.target".to_string()],
                ..Default::default()
            },
        )
        .unwrap();
        assert!(render_unit(&timer).contains("PartOf=graphical-session.target\n"));
    }

    #[test]
    fn test_empty_lifecycle_command_is_rejected() {
        let err = SystemdRequest::from_toml(
            "svc".to_string(),
            SystemdTomlConfig {
                exec_start: Some("/bin/true".to_string()),
                exec_start_pre: vec!["  ".to_string()],
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("empty `exec_start_pre`"), "{err}");
    }

    #[test]
    fn test_render_timer_unit() {
        let request = SystemdRequest::from_toml(
            "healthcheck".to_string(),
            SystemdTomlConfig {
                requires: vec!["network-online.target".to_string()],
                on_boot_sec: Some("2min".to_string()),
                on_unit_inactive_sec: Some("5min".to_string()),
                randomized_delay_sec: Some("30s".to_string()),
                accuracy_sec: Some("1s".to_string()),
                persistent: Some(true),
                unit: Some("dev.mise.healthcheck.service".to_string()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(request.unit, "dev.mise.healthcheck.timer");
        assert_eq!(sibling_unit(&request), "dev.mise.healthcheck.service");
        assert_eq!(request.wanted_by, vec!["timers.target"]);
        assert_eq!(
            render_unit(&request),
            "[Unit]\nRequires=network-online.target\n\n[Timer]\nOnBootSec=2min\nOnUnitInactiveSec=5min\nRandomizedDelaySec=30s\nAccuracySec=1s\nPersistent=yes\nUnit=dev.mise.healthcheck.service\n\n[Install]\nWantedBy=timers.target\n"
        );
    }

    #[test]
    fn test_resolve_timer_unit() {
        // bare name resolves to the mise-owned service unit
        assert_eq!(
            resolve_timer_unit("dotfiles-maintain"),
            "dev.mise.dotfiles-maintain.service"
        );
        // already-qualified names are written verbatim
        assert_eq!(
            resolve_timer_unit("dev.mise.dotfiles-maintain.service"),
            "dev.mise.dotfiles-maintain.service"
        );
        assert_eq!(resolve_timer_unit("nginx.service"), "nginx.service");
        assert_eq!(resolve_timer_unit("foo.target"), "foo.target");
    }

    #[test]
    fn test_render_timer_bare_unit() {
        let request = SystemdRequest::from_toml(
            "dotfiles-maintain-timer".to_string(),
            SystemdTomlConfig {
                on_calendar: Some("daily".to_string()),
                unit: Some("dotfiles-maintain".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(render_unit(&request).contains("Unit=dev.mise.dotfiles-maintain.service\n"));
    }

    #[test]
    fn test_systemd_status_desired_state() {
        let request = SystemdRequest::from_toml(
            "sync".to_string(),
            SystemdTomlConfig {
                exec_start: Some("true".to_string()),
                start: true,
                ..Default::default()
            },
        )
        .unwrap();
        let active = SystemdStatus {
            request: request.clone(),
            path: PathBuf::new(),
            active: true,
            enabled: true,
            state: SystemdState::Active,
        };
        assert!(active.is_desired());

        let mut stopped_request = request.clone();
        stopped_request.start = false;
        let active_stopped = SystemdStatus {
            request: stopped_request.clone(),
            path: PathBuf::new(),
            active: true,
            enabled: true,
            state: SystemdState::Active,
        };
        assert!(!active_stopped.is_desired());

        let inactive_stopped = SystemdStatus {
            request: stopped_request,
            path: PathBuf::new(),
            active: false,
            enabled: true,
            state: SystemdState::Inactive,
        };
        assert!(inactive_stopped.is_desired());
    }

    #[test]
    fn test_absent_unit_needs_no_unit_keys() {
        let request = SystemdRequest::from_toml(
            "sync".to_string(),
            SystemdTomlConfig {
                state: SystemdUnitState::Absent,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(request.is_absent());

        // Flipping an existing declaration to absent keeps its other keys,
        // including ones that would conflict in a unit that is written.
        let request = SystemdRequest::from_toml(
            "sync".to_string(),
            SystemdTomlConfig {
                exec_start: Some("true".to_string()),
                on_boot_sec: Some("1min".to_string()),
                state: SystemdUnitState::Absent,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(request.is_absent());

        let config: SystemdTomlConfig = toml::from_str("state = \"absent\"").unwrap();
        assert_eq!(config.state, SystemdUnitState::Absent);
        assert!(toml::from_str::<SystemdTomlConfig>("state = \"removed\"").is_err());
    }

    #[test]
    fn test_absent_unit_is_desired_only_when_nothing_is_installed() {
        let request = SystemdRequest::from_toml(
            "sync".to_string(),
            SystemdTomlConfig {
                state: SystemdUnitState::Absent,
                ..Default::default()
            },
        )
        .unwrap();
        let status = |state| SystemdStatus {
            request: request.clone(),
            path: PathBuf::new(),
            active: false,
            enabled: false,
            state,
        };
        assert!(status(SystemdState::Missing).is_desired());
        assert_eq!(status(SystemdState::Missing).label(), "absent");
        for state in [
            SystemdState::Active,
            SystemdState::Inactive,
            SystemdState::Differs,
        ] {
            assert!(!status(state.clone()).is_desired(), "{state:?}");
            assert_eq!(status(state).label(), "present");
        }
    }

    #[test]
    fn test_unit_file_state_is_enabled() {
        for state in ["enabled", "enabled-runtime"] {
            assert!(unit_file_state_is_enabled(state), "{state}");
        }
        for state in [
            "static",
            "disabled",
            "linked",
            "linked-runtime",
            "alias",
            "masked",
            "masked-runtime",
            "indirect",
            "generated",
            "transient",
            "not-found",
            "bad",
        ] {
            assert!(!unit_file_state_is_enabled(state), "{state}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_socket_left_behind_is_no_user_manager() {
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        assert!(!user_manager_listens(dir.path()));
        std::fs::create_dir(dir.path().join("systemd")).unwrap();
        drop(UnixListener::bind(dir.path().join("systemd/private")).unwrap());
        assert!(dir.path().join("systemd/private").exists());
        assert!(!user_manager_listens(dir.path()));
        let _bus = UnixListener::bind(dir.path().join("bus")).unwrap();
        assert!(user_manager_listens(dir.path()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_user_manager_with_a_full_queue_is_not_waited_for() {
        use nix::sys::socket::{Backlog, listen};
        use std::os::unix::net::{UnixListener, UnixStream};

        let dir = tempfile::tempdir().unwrap();
        let bus = UnixListener::bind(dir.path().join("bus")).unwrap();
        // a queue of one, which the first connection fills
        listen(&bus, Backlog::new(0).unwrap()).unwrap();
        let _waiting = UnixStream::connect(dir.path().join("bus")).unwrap();
        assert!(!user_manager_listens(dir.path()));
    }

    #[test]
    fn test_user_manager_socket_available() {
        let runtime_dir = tempfile::tempdir().unwrap();
        assert!(!user_manager_socket_available(runtime_dir.path()));

        mise_util::file::create_dir_all(runtime_dir.path().join("systemd/private")).unwrap();
        assert!(user_manager_socket_available(runtime_dir.path()));

        std::fs::remove_dir(runtime_dir.path().join("systemd/private")).unwrap();
        std::fs::write(runtime_dir.path().join("bus"), "").unwrap();
        assert!(user_manager_socket_available(runtime_dir.path()));
    }
}
