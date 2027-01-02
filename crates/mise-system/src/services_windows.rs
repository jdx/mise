//! `[bootstrap.services]` for existing Windows services, through the Service Control Manager.
//!
//! The keys mean what they mean for a systemd unit. A unit that is not enabled can still be
//! started, as a service with the startup type "Manual" can, and a masked one cannot, as with
//! "Disabled".

use std::collections::HashMap;
use std::sync::Arc;

use jdx_err::{Context, Result, bail, err};
use windows_sys::Win32::System::Services::{
    SERVICE_CHANGE_CONFIG, SERVICE_PAUSE_CONTINUE, SERVICE_START, SERVICE_STOP,
};

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourceOrigin, ResourcePlan};
use crate::restart_gate::RestartWhen;
use crate::service_apply;
use crate::windows_service_manager::{
    LOOK, Manager, RunState, Snapshot, StartType, is_denied, is_missing,
};

pub use super::services_common::*;

/// The `restart_when` checks that the config declares, by the service's name in lower case, each
/// with the name of its entry. Entries that differ in case name one service.
type Checks = HashMap<String, Vec<(String, RestartWhen)>>;

const USER_UNIT: &str = "managing an existing systemd user unit is only supported on Linux; set `command` to define a user service";

#[derive(Clone, Debug)]
pub struct ServiceRequest {
    pub name: String,
    state: ServiceState,
    start_type: StartType,
    on_change: ServiceChangeAction,
    /// A `scope = "user"` entry with no definition of its own, which names a systemd user unit
    /// and cannot be applied here.
    existing_user_unit: bool,
    origin: Option<ResourceOrigin>,
    restart_when: Option<RestartWhen>,
    /// The checks of every entry, also those that are not applied: a restart of this service can
    /// restart theirs too.
    declared_checks: Arc<Checks>,
    inspection: Option<Inspection>,
}

#[derive(Clone, Debug)]
enum Inspection {
    /// With the name to use instead, when this one is what Windows shows for a service.
    Missing(Option<String>),
    Unavailable(String),
    Present {
        service: Snapshot,
        /// Whether this process lacks the rights for what is to be done, without and with a
        /// notification.
        denied: [bool; 2],
    },
}

/// What is to be done with a service besides setting its startup type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Operation {
    Start,
    Resume,
    Stop,
    Reload,
    Restart,
}

impl Operation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Resume => "resume",
            Self::Stop => "stop",
            Self::Reload => "reload",
            Self::Restart => "restart",
        }
    }

    fn rights(self) -> u32 {
        match self {
            Self::Start => SERVICE_START,
            Self::Resume | Self::Reload => SERVICE_PAUSE_CONTINUE,
            Self::Stop => SERVICE_STOP,
            Self::Restart => SERVICE_STOP | SERVICE_START,
        }
    }
}

struct ServiceAction {
    request: ServiceRequest,
    /// The name in one spelling, since Windows ignores its case.
    unit: String,
    notified: bool,
    /// The checks that pass before it is applied.
    checks: Vec<RestartWhen>,
}

impl service_apply::Action for ServiceAction {
    fn name(&self) -> &str {
        &self.request.name
    }

    fn unit(&self) -> &str {
        &self.unit
    }

    fn user(&self) -> bool {
        false
    }

    fn notified(&self) -> bool {
        self.notified
    }

    fn dependency_changed(&self) -> bool {
        self.notified
    }
}

pub fn prepare_requests_from_config(config: &Config) -> Result<Vec<ServiceRequest>> {
    if !compose_existing_user_unit_declarations(config)?.is_empty() {
        bail!(USER_UNIT);
    }
    declared_requests_from_config(config)
}

pub fn requests_from_config(config: &Config) -> Result<Vec<ServiceRequest>> {
    let mut requests = prepare_requests_from_config(config)?;
    inspect_requests(&mut requests);
    Ok(requests)
}

pub fn status_requests_from_config(config: &Config) -> Result<Vec<ServiceRequest>> {
    requests_from_config(config)
}

/// Every entry of `[bootstrap.services]` that names an existing service, uninspected, for
/// [`select_requests`] to narrow by name. This includes systemd user units, so that an apply that
/// names other services leaves them out.
pub fn declared_requests_from_config(config: &Config) -> Result<Vec<ServiceRequest>> {
    let system = compose_system_declarations(config)?;
    let user = compose_existing_user_unit_declarations(config)?;
    let mut requests = system
        .into_iter()
        .map(|entry| (entry, false))
        .chain(user.into_iter().map(|entry| (entry, true)))
        .map(|((name, (config, origin)), user)| {
            ServiceRequest::from_toml(name, config, Some(origin), user)
        })
        .collect::<Result<Vec<_>>>()?;
    know_each_other(&mut requests);
    Ok(requests)
}

fn know_each_other(requests: &mut [ServiceRequest]) {
    let mut checks = Checks::new();
    for request in requests
        .iter()
        .filter(|request| !request.existing_user_unit)
    {
        if let Some(check) = &request.restart_when {
            let of_service = checks.entry(request.unit()).or_default();
            of_service.push((request.name.clone(), check.clone()));
        }
    }
    let checks = Arc::new(checks);
    for request in requests {
        request.declared_checks = checks.clone();
    }
}

/// The requests in `declared` that `names` selects, inspected. Two entries can name one service
/// in different case, so selecting only one of them is refused.
pub fn select_requests(
    declared: Vec<ServiceRequest>,
    names: &[String],
    _defined: &[crate::user_services::UserServiceRequest],
) -> Result<Vec<ServiceRequest>> {
    let (mut selected, rest): (Vec<_>, Vec<_>) = declared
        .into_iter()
        .partition(|request| names.contains(&request.name));
    for request in &selected {
        if request.existing_user_unit {
            bail!("bootstrap service '{}': {USER_UNIT}", request.name);
        }
        if let Some(other) = rest
            .iter()
            .find(|other| !other.existing_user_unit && other.unit() == request.unit())
        {
            bail!(
                "bootstrap services '{}' and '{}' both manage the same service; name both to apply it",
                request.name,
                other.name
            );
        }
    }
    inspect_requests(&mut selected);
    Ok(selected)
}

/// The requests in `declared` that a reload recorded for one of `pending` applies to, with every
/// other entry for the same service. Uninspected.
pub fn select_pending(
    declared: Vec<ServiceRequest>,
    pending: &std::collections::BTreeSet<String>,
) -> Vec<ServiceRequest> {
    let units = declared
        .iter()
        .filter(|request| pending.contains(&request.name))
        .map(ServiceRequest::unit)
        .collect::<std::collections::HashSet<_>>();
    declared
        .into_iter()
        .filter(|request| !request.existing_user_unit && units.contains(&request.unit()))
        .collect()
}

pub fn inspect_requests(requests: &mut [ServiceRequest]) {
    if requests.is_empty() {
        return;
    }
    let manager = Manager::open();
    for request in requests {
        request.inspection = Some(match &manager {
            Ok(manager) => request.inspect(manager),
            Err(error) => Inspection::Unavailable(format!(
                "the Service Control Manager cannot be reached: {error}"
            )),
        });
    }
}

impl ServiceRequest {
    /// Whether it names a unit of the systemd user manager.
    pub fn is_user_unit(&self) -> bool {
        self.existing_user_unit
    }

    fn from_toml(
        name: String,
        config: ServiceTomlConfig,
        origin: Option<ResourceOrigin>,
        existing_user_unit: bool,
    ) -> Result<Self> {
        if name.is_empty() || name.contains(['\0', '/', '\\']) {
            bail!("invalid bootstrap service name '{name}'");
        }
        if !config.requires_paths.is_empty() {
            bail!("bootstrap service '{name}': `requires_paths` needs systemd");
        }
        validate_masked(&name, &config)?;
        let enabled = config.enabled();
        let restart_when =
            RestartWhen::from_toml(&format!("bootstrap service '{name}'"), config.restart_when)?;
        Ok(Self {
            name,
            state: config.state,
            start_type: match (config.masked, enabled) {
                (true, _) => StartType::Disabled,
                (false, true) => StartType::Automatic,
                (false, false) => StartType::Manual,
            },
            on_change: config.on_change,
            existing_user_unit,
            origin,
            restart_when,
            declared_checks: Arc::default(),
            inspection: None,
        })
    }

    fn unit(&self) -> String {
        self.name.to_lowercase()
    }

    fn inspect(&self, manager: &Manager) -> Inspection {
        let service = match manager.look(&self.name) {
            Ok(service) => service,
            Err(error) if is_missing(&error) => {
                return Inspection::Missing(manager.name_of(&self.name));
            }
            Err(error) if is_denied(&error) => {
                return Inspection::Unavailable(
                    "looking at it needs administrator rights".to_string(),
                );
            }
            Err(error) => return Inspection::Unavailable(error.to_string()),
        };
        let denied = [false, true].map(|notified| self.is_denied(manager, &service, notified));
        Inspection::Present { service, denied }
    }

    /// Whether this process may not make the change. One that cannot be checked is left to the
    /// apply.
    fn is_denied(&self, manager: &Manager, service: &Snapshot, notified: bool) -> bool {
        let operation = self.operation(service, notified);
        let mut rights = operation.map_or(0, Operation::rights);
        if service.start_type != self.start_type {
            rights |= SERVICE_CHANGE_CONFIG;
        }
        let denied = |name: &str, rights| matches!(manager.allows(name, rights), Ok(false));
        if rights != 0 && denied(&self.name, LOOK | rights) {
            return true;
        }
        match operation {
            Some(operation @ (Operation::Stop | Operation::Restart)) => service
                .dependents
                .iter()
                .any(|name| denied(name, LOOK | operation.rights())),
            _ => false,
        }
    }

    /// What brings the service to its declared state, and makes it notice a change.
    fn operation(&self, service: &Snapshot, notified: bool) -> Option<Operation> {
        let running = matches!(
            service.state,
            RunState::Running | RunState::Starting | RunState::Resuming
        );
        let stopped = matches!(service.state, RunState::Stopped | RunState::Stopping);
        match self.state {
            ServiceState::Unchanged => None,
            // `absent` is rejected for system services by `compose_system_declarations`
            ServiceState::Stopped | ServiceState::Absent => (!stopped).then_some(Operation::Stop),
            ServiceState::Running if stopped => Some(Operation::Start),
            ServiceState::Running if notified => match self.on_change {
                ServiceChangeAction::Reload => Some(Operation::Reload),
                ServiceChangeAction::ReloadOrRestart if service.reloads => Some(Operation::Reload),
                ServiceChangeAction::Restart | ServiceChangeAction::ReloadOrRestart => {
                    Some(Operation::Restart)
                }
                ServiceChangeAction::None => (!running).then_some(Operation::Resume),
            },
            ServiceState::Running => (!running).then_some(Operation::Resume),
        }
    }

    /// Whether the service has to be resumed before it is told to reload.
    fn resumes_to_reload(&self, service: &Snapshot, notified: bool) -> bool {
        self.operation(service, notified) == Some(Operation::Reload)
            && matches!(service.state, RunState::Paused | RunState::Pausing)
    }

    /// A service that would have to restart too and cannot, since it is disabled.
    fn blocked_by<'a>(&self, service: &'a Snapshot, notified: bool) -> Option<&'a str> {
        (self.operation(service, notified) == Some(Operation::Restart))
            .then(|| service.disabled_dependents.first().map(String::as_str))
            .flatten()
    }

    /// The different checks to wait for before the change, with the entry that sets each: those
    /// of this service, and of the services that stop with it.
    fn checks(&self, service: &Snapshot, notified: bool) -> Vec<(&str, &RestartWhen)> {
        if !self.interrupts(service, notified) {
            return vec![];
        }
        let own = self
            .restart_when
            .as_ref()
            .map(|check| (self.name.as_str(), check));
        let stops = matches!(
            self.operation(service, notified),
            Some(Operation::Stop | Operation::Restart)
        );
        let declared = service
            .dependents
            .iter()
            .filter(|_| stops)
            .chain([&self.name])
            .filter_map(|name| self.declared_checks.get(&name.to_lowercase()))
            .flatten()
            .map(|(name, check)| (name.as_str(), check));
        let mut checks: Vec<(&str, &RestartWhen)> = vec![];
        for (name, check) in own.into_iter().chain(declared) {
            if !checks.iter().any(|(_, other)| *other == check) {
                checks.push((name, check));
            }
        }
        checks
    }

    fn plan(&self, notified: bool) -> ResourcePlan {
        let (current, action, denied) = match &self.inspection {
            None => ("not inspected".to_string(), ResourceAction::Unknown, false),
            Some(Inspection::Missing(None)) => (
                "service not found".to_string(),
                ResourceAction::Unknown,
                false,
            ),
            Some(Inspection::Missing(Some(name))) => (
                format!("service not found; use its service name, '{name}'"),
                ResourceAction::Unknown,
                false,
            ),
            Some(Inspection::Unavailable(reason)) => (
                format!("unavailable: {reason}"),
                ResourceAction::Unknown,
                false,
            ),
            Some(Inspection::Present { service, .. }) if service.driver => (
                format!("{}; it is a driver", service.state.as_str()),
                ResourceAction::Unknown,
                false,
            ),
            Some(Inspection::Present { service, .. })
                if let Some(name) = self.blocked_by(service, notified) =>
            {
                (
                    format!(
                        "{}; {}; a restart would stop service {name}, which is disabled and could not start again",
                        service.state.as_str(),
                        service.start_type.as_str()
                    ),
                    ResourceAction::Unknown,
                    false,
                )
            }
            Some(Inspection::Present { service, denied }) => {
                let changes = service.start_type != self.start_type
                    || self.operation(service, notified).is_some();
                (
                    format!(
                        "{}; {}",
                        service.state.as_str(),
                        service.start_type.as_str()
                    ),
                    if changes {
                        ResourceAction::Update
                    } else {
                        ResourceAction::Noop
                    },
                    changes && denied[usize::from(notified)],
                )
            }
        };
        let mut desired = format!(
            "{}; {}; on change {}",
            self.state.as_str(),
            self.start_type.as_str(),
            self.on_change.as_str()
        );
        if let Some(Inspection::Present { service, .. }) = &self.inspection
            && action == ResourceAction::Update
        {
            let operation = self.operation(service, notified);
            if let Some(operation @ (Operation::Stop | Operation::Restart)) = operation
                && !service.dependents.is_empty()
            {
                desired.push_str(&format!(
                    "; {}s {} too",
                    operation.as_str(),
                    in_brief(&service.dependents)
                ));
            }
            for (_, check) in self.checks(service, notified) {
                desired.push_str(&format!("; a restart waits {}", check.describe()));
            }
        }
        let mut plan = ResourcePlan::new(
            ResourceId::new("service", &self.name),
            current,
            desired,
            action,
        );
        plan.needs_sudo = denied;
        match &self.origin {
            Some(origin) => plan.with_origin(origin.clone()),
            None => plan,
        }
    }

    /// Whether the change stops or reloads the running service, which a `restart_when` check
    /// holds back.
    fn interrupts(&self, service: &Snapshot, notified: bool) -> bool {
        matches!(
            self.operation(service, notified),
            Some(Operation::Stop | Operation::Reload | Operation::Restart)
        )
    }

    /// The changes in words, in the order in which they are made.
    fn steps(&self, service: &Snapshot, notified: bool) -> Vec<String> {
        let mut steps = vec![];
        if let Some(operation) = self.operation(service, notified) {
            if matches!(operation, Operation::Stop | Operation::Restart) {
                for name in &service.dependents {
                    steps.push(format!(
                        "{} service {name}, which needs {}",
                        operation.as_str(),
                        self.name
                    ));
                }
            }
            if self.resumes_to_reload(service, notified) {
                steps.push(format!("resume service {}", self.name));
            }
            steps.push(format!("{} service {}", operation.as_str(), self.name));
        }
        if service.start_type != self.start_type {
            let step = format!(
                "set the startup type of service {} to {}",
                self.name,
                self.start_type.as_str()
            );
            steps.insert(0, step);
        }
        steps
    }

    /// Why the change must not be made after all, now that the service is as it is. `passed` are
    /// the checks that it waited for.
    fn refusal(
        &self,
        now: &Snapshot,
        notified: bool,
        passed: &[RestartWhen],
        forced: bool,
    ) -> Option<String> {
        if now.driver {
            return Some(format!(
                "refusing to change '{}': it is a driver",
                self.name
            ));
        }
        if let Some(name) = self.blocked_by(now, notified) {
            return Some(format!(
                "cannot restart service {}: service {name} needs it, and is disabled, so it could not start again",
                self.name
            ));
        }
        // A service started after the plan was made, which now would be interrupted.
        self.checks(now, notified)
            .into_iter()
            .find(|(_, check)| !forced && !passed.contains(check))
            .map(|(name, _)| {
                format!(
                    "not changing service {}: it would now interrupt service {name}, whose \
                     restart_when check has not run; apply again",
                    self.name
                )
            })
    }

    /// Make the change, from the state that the service is in now.
    fn converge(&self, manager: &Manager, notified: bool, passed: &[RestartWhen]) -> Result<()> {
        let look = |rights| {
            manager
                .service(&self.name, LOOK | rights)
                .wrap_err_with(|| format!("failed to open service {}", self.name))
        };
        let now = manager
            .look(&self.name)
            .wrap_err_with(|| format!("failed to look at service {}", self.name))?;
        if let Some(reason) = self.refusal(&now, notified, passed, crate::restart_gate::forced()) {
            bail!(reason);
        }
        let operation = self.operation(&now, notified);
        let mut rights = operation.map_or(0, Operation::rights);
        let set_start_type = now.start_type != self.start_type;
        if set_start_type {
            rights |= SERVICE_CHANGE_CONFIG;
        }
        let service = look(rights)?;
        // First, since a disabled service cannot start, and one that is to be disabled should
        // not start again.
        if set_start_type {
            service.set_start_type(self.start_type)?;
        }
        match operation {
            None => Ok(()),
            Some(Operation::Start) => service.start(),
            Some(Operation::Resume) => service.resume(),
            Some(Operation::Reload) => {
                if self.resumes_to_reload(&now, notified) {
                    service.resume()?;
                }
                service.reload()
            }
            Some(Operation::Stop) => manager.stop(&service, &now.dependents).1,
            Some(Operation::Restart) => manager.restart(&service, &now.dependents),
        }
    }
}

/// The first few names. A dry run gives them all.
fn in_brief(names: &[String]) -> String {
    const SHOWN: usize = 3;
    match names.len().saturating_sub(SHOWN) {
        0 => names.join(", "),
        more => format!("{} and {more} more", names[..SHOWN].join(", ")),
    }
}

/// The services an earlier apply left a reload for, which a managed file's `notify` asked for
/// and the next services apply makes.
pub fn pending_reload_services() -> std::collections::BTreeSet<String> {
    crate::pending_reloads::recorded_services(&crate::pending_reloads::default_path())
}

pub fn plans_with_notifications(
    requests: &[ServiceRequest],
    notifications: &ServiceNotifications,
) -> Vec<ResourcePlan> {
    // a reload an earlier apply did not make is still pending
    let notifications = crate::pending_reloads::with_recorded(
        &crate::pending_reloads::default_path(),
        notifications,
    );
    requests
        .iter()
        .map(|request| request.plan(notifications.sources.contains_key(&request.name)))
        .collect()
}

pub fn apply(requests: &[ServiceRequest], dry_run: bool, yes: bool) -> Result<GatedServices> {
    apply_requests(
        requests,
        &ServiceNotifications::default(),
        dry_run,
        yes,
        false,
    )
}

/// Apply the services as part of a larger run. One that this computer does not have is left out
/// with a warning: a config shared with Linux declares units of its own.
pub fn apply_with_notifications(
    requests: &[ServiceRequest],
    notifications: &ServiceNotifications,
    dry_run: bool,
    yes: bool,
) -> Result<GatedServices> {
    apply_requests(requests, notifications, dry_run, yes, true)
}

fn apply_requests(
    requests: &[ServiceRequest],
    notifications: &ServiceNotifications,
    dry_run: bool,
    yes: bool,
    skip_missing: bool,
) -> Result<GatedServices> {
    let pending_path = crate::pending_reloads::default_path();
    let recorded = if dry_run {
        crate::pending_reloads::Recorded::read(&pending_path)
    } else {
        crate::pending_reloads::Recorded::read_after_writes(&pending_path)
    };
    let all = recorded.with(notifications);
    let mut actions = vec![];
    let mut gates = service_apply::Gates::new();
    let mut configured = vec![];
    let mut unknown = false;
    for request in requests {
        let notified = all.sources.contains_key(&request.name);
        let plan = request.plan(notified);
        let service = match &request.inspection {
            Some(Inspection::Missing(_)) if skip_missing => {
                warn!("services: skipping {}: {}", request.name, plan.current);
                unknown = true;
                continue;
            }
            Some(Inspection::Present { service, .. }) if plan.action != ResourceAction::Unknown => {
                service
            }
            _ if dry_run => {
                warn!(
                    "would not change {}: current {}, desired {} (manual action required)",
                    plan.id, plan.current, plan.desired
                );
                unknown = true;
                continue;
            }
            _ => bail!(
                "refusing unsafe change to bootstrap service '{}' ({}); inspect `mise bootstrap plan`",
                request.name,
                plan.current
            ),
        };
        configured.push(request.name.clone());
        if plan.action == ResourceAction::Noop {
            continue;
        }
        let checks = request.checks(service, notified);
        if let [(name, _), (other, _), ..] = checks.as_slice() {
            bail!(
                "services: changing '{}' interrupts '{name}' and '{other}', which have a different \
                 restart_when; give them the same check or remove one",
                request.name
            );
        }
        let action = ServiceAction {
            checks: checks.iter().map(|(_, check)| (*check).clone()).collect(),
            unit: request.unit(),
            request: request.clone(),
            // A service that the change starts anyway needs no second look at its files, but
            // the reload it was asked for is then made.
            notified: notified
                && request.state == ServiceState::Running
                && request.on_change != ServiceChangeAction::None,
        };
        for (_, check) in checks {
            service_apply::add_gate(&mut gates, &action, &request.name, check)?;
            if dry_run {
                miseprintln!(
                    "wait {} before restarting {}",
                    check.describe(),
                    request.name
                );
            }
        }
        if dry_run {
            for step in request.steps(service, notified) {
                miseprintln!("would {step}");
            }
        } else if plan.needs_sudo {
            // Nothing has changed yet.
            bail!(
                "cannot change service '{}': {}",
                request.name,
                crate::windows_security::ELEVATION_HINT
            );
        }
        actions.push(action);
    }
    if dry_run {
        if actions.is_empty() && !unknown {
            info!("services: already converged");
        }
        return Ok(GatedServices::default());
    }
    service_apply::run(
        service_apply::Changes {
            actions,
            gates,
            recorded,
            configured,
        },
        notifications,
        yes,
        |actions| apply_now(actions).map(|()| true),
    )
}

/// Make the changes, each as far as it is still needed. A failure does not hold up the others.
fn apply_now(actions: Vec<ServiceAction>) -> Result<()> {
    let manager = Manager::open()
        .map_err(|error| err!("the Service Control Manager cannot be reached: {error}"))?;
    let mut result = Ok(());
    for action in actions {
        if let Err(error) = action
            .request
            .converge(&manager, action.notified, &action.checks)
        {
            if result.is_ok() {
                result = Err(error);
            } else {
                warn!("services: {error:#}");
            }
        }
    }
    result
}

pub fn apply_privileged_plan_from_stdin() -> Result<()> {
    bail!("mise does not ask for administrator rights on Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(toml: &str) -> ServiceRequest {
        try_request("example", toml).unwrap()
    }

    fn try_request(name: &str, toml: &str) -> Result<ServiceRequest> {
        ServiceRequest::from_toml(name.to_string(), toml::from_str(toml).unwrap(), None, false)
    }

    fn service(state: RunState, start_type: StartType) -> Snapshot {
        Snapshot {
            state,
            start_type,
            reloads: false,
            driver: false,
            dependents: vec![],
            disabled_dependents: vec![],
        }
    }

    fn inspected(mut request: ServiceRequest, service: Snapshot) -> ServiceRequest {
        request.inspection = Some(Inspection::Present {
            service,
            denied: [false, true],
        });
        request
    }

    #[test]
    fn the_startup_type_follows_enabled_and_masked() {
        assert_eq!(request("").start_type, StartType::Automatic);
        assert_eq!(request("enabled = false").start_type, StartType::Manual);
        let masked = "state = \"stopped\"\nenabled = false\nmasked = true";
        assert_eq!(request(masked).start_type, StartType::Disabled);
        for contradiction in ["masked = true", "state = \"stopped\"\nmasked = true"] {
            assert!(try_request("example", contradiction).is_err());
        }
        for name in ["", r"a\b", "a/b"] {
            assert!(try_request(name, "").is_err());
        }
    }

    #[test]
    fn chooses_what_to_do_with_a_service() {
        use Operation::*;
        let automatic = |state| service(state, StartType::Automatic);
        let reloading = Snapshot {
            reloads: true,
            ..automatic(RunState::Running)
        };
        for (toml, now, notified, expected) in [
            ("", automatic(RunState::Running), false, None),
            ("", automatic(RunState::Starting), false, None),
            ("", automatic(RunState::Stopped), false, Some(Start)),
            ("", automatic(RunState::Stopped), true, Some(Start)),
            ("", automatic(RunState::Paused), false, Some(Resume)),
            ("", automatic(RunState::Running), true, Some(Restart)),
            ("", reloading.clone(), true, Some(Reload)),
            (
                "on_change = \"restart\"",
                reloading.clone(),
                true,
                Some(Restart),
            ),
            ("on_change = \"none\"", reloading.clone(), true, None),
            (
                "state = \"stopped\"",
                automatic(RunState::Running),
                true,
                Some(Stop),
            ),
            (
                "state = \"stopped\"",
                automatic(RunState::Paused),
                false,
                Some(Stop),
            ),
            (
                "state = \"stopped\"",
                automatic(RunState::Stopped),
                true,
                None,
            ),
            (
                "state = \"unchanged\"",
                automatic(RunState::Stopped),
                true,
                None,
            ),
            (
                "state = \"unchanged\"",
                automatic(RunState::Running),
                true,
                None,
            ),
        ] {
            assert_eq!(
                request(toml).operation(&now, notified),
                expected,
                "{toml} {now:?} {notified}"
            );
        }
    }

    #[test]
    fn plans_show_the_change_and_who_can_make_it() {
        let running = || service(RunState::Running, StartType::Automatic);
        let plan = inspected(request(""), running()).plan(false);
        assert_eq!(plan.action, ResourceAction::Noop);
        assert_eq!(plan.current, "running; automatic");
        assert!(!plan.needs_sudo);

        let needed = Snapshot {
            dependents: vec!["other".to_string()],
            ..running()
        };
        let request = inspected(request(""), needed.clone());
        let plan = request.plan(true);
        assert_eq!(plan.action, ResourceAction::Update);
        assert!(plan.needs_sudo);
        assert!(
            plan.desired.ends_with("; restarts other too"),
            "{}",
            plan.desired
        );
        assert_eq!(
            request.steps(&needed, true),
            [
                "restart service other, which needs example",
                "restart service example"
            ]
        );

        let disabled = service(RunState::Stopped, StartType::Disabled);
        assert_eq!(
            request.steps(&disabled, false),
            [
                "set the startup type of service example to automatic",
                "start service example"
            ]
        );
    }

    const CHECK: &str = "restart_when = { run = \"exit 1\", on_timeout = \"skip\" }";

    #[test]
    fn a_restart_waits_for_the_checks_of_what_stops_with_it() {
        let mut requests = [
            try_request("example", "").unwrap(),
            try_request("Worker", CHECK).unwrap(),
        ];
        know_each_other(&mut requests);
        let [request, _] = requests;
        let needed = Snapshot {
            dependents: vec!["other".to_string(), "worker".to_string()],
            ..service(RunState::Running, StartType::Automatic)
        };
        let checks = request.checks(&needed, true);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].0, "Worker");
        assert!(request.checks(&needed, false).is_empty());
        let desired = inspected(request.clone(), needed.clone())
            .plan(true)
            .desired;
        assert!(desired.contains("; a restart waits "), "{desired}");

        // Another entry for the same service, with a check of its own.
        let mut entries = [
            request.clone(),
            try_request("worker", CHECK).unwrap(),
            try_request("WORKER", "restart_when = { run = \"exit 2\" }").unwrap(),
        ];
        know_each_other(&mut entries);
        assert_eq!(entries[0].checks(&needed, true).len(), 2);
        let running = service(RunState::Running, StartType::Automatic);
        assert_eq!(entries[1].checks(&running, true).len(), 2);

        // A reload stops nothing.
        let reloading = Snapshot {
            reloads: true,
            ..needed.clone()
        };
        assert!(request.checks(&reloading, true).is_empty());

        // The worker started after the plan was made, so its check has not run.
        let passed = [checks[0].1.clone()];
        assert!(request.refusal(&needed, true, &[], false).is_some());
        assert_eq!(request.refusal(&needed, true, &[], true), None);
        assert_eq!(request.refusal(&needed, true, &passed, false), None);
    }

    #[test]
    fn a_service_that_started_after_the_plan_is_not_interrupted_unchecked() {
        let request = request(CHECK);
        let stopped = service(RunState::Stopped, StartType::Automatic);
        assert!(request.checks(&stopped, true).is_empty());
        assert_eq!(request.refusal(&stopped, true, &[], false), None);
        let running = service(RunState::Running, StartType::Automatic);
        let reason = request.refusal(&running, true, &[], false).unwrap();
        assert!(reason.contains("apply again"), "{reason}");
    }

    #[test]
    fn does_not_stop_what_could_not_start_again() {
        let needed = Snapshot {
            dependents: vec!["worker".to_string()],
            disabled_dependents: vec!["worker".to_string()],
            ..service(RunState::Running, StartType::Automatic)
        };
        let plan = inspected(request(""), needed.clone()).plan(true);
        assert_eq!(plan.action, ResourceAction::Unknown);
        assert!(plan.current.contains("worker"), "{}", plan.current);
        assert!(request("").refusal(&needed, true, &[], true).is_some());
        // Only a restart needs it to start again.
        assert_eq!(request("").refusal(&needed, false, &[], false), None);
        let stop = request("state = \"stopped\"");
        assert_eq!(stop.refusal(&needed, false, &[], false), None);
    }

    #[test]
    fn resumes_a_paused_service_before_a_reload() {
        let paused = Snapshot {
            reloads: true,
            ..service(RunState::Paused, StartType::Automatic)
        };
        assert_eq!(
            request("").steps(&paused, true),
            ["resume service example", "reload service example"]
        );
    }

    #[test]
    fn a_plan_names_only_a_few_services() {
        let names = ["a", "b", "c", "d", "e"].map(str::to_string);
        assert_eq!(in_brief(&names[..3]), "a, b, c");
        assert_eq!(in_brief(&names), "a, b, c and 2 more");
    }

    #[test]
    fn a_missing_service_or_a_driver_is_not_changed() {
        let mut missing = try_request("mise-no-such-service", "").unwrap();
        let mut driver = try_request("NTFS", "state = \"stopped\"").unwrap();
        inspect_requests(std::slice::from_mut(&mut missing));
        inspect_requests(std::slice::from_mut(&mut driver));
        assert_eq!(missing.plan(false).action, ResourceAction::Unknown);
        assert_eq!(driver.plan(false).action, ResourceAction::Unknown);
        let error = apply(std::slice::from_ref(&missing), false, true)
            .err()
            .unwrap();
        assert!(error.to_string().contains("refusing"), "{error}");
        // A full run leaves out what this computer does not have.
        let none = ServiceNotifications::default();
        assert!(apply_with_notifications(&[missing], &none, true, true).is_ok());

        let mut shown = try_request("Remote Procedure Call (RPC)", "").unwrap();
        inspect_requests(std::slice::from_mut(&mut shown));
        assert!(shown.plan(false).current.contains("'RpcSs'"));
    }

    #[test]
    fn rights_are_checked_before_a_change() {
        // Only looks: a dry run, and an apply that is refused.
        let mut stop = try_request("EventLog", "state = \"stopped\"").unwrap();
        inspect_requests(std::slice::from_mut(&mut stop));
        let elevated = crate::windows_security::is_elevated();
        assert_eq!(stop.plan(false).needs_sudo, !elevated);
        assert!(apply(std::slice::from_ref(&stop), true, true).is_ok());
        if !elevated {
            let error = apply(&[stop], false, true).err().unwrap().to_string();
            assert!(error.contains("Run as administrator"), "{error}");
        }
    }

    #[test]
    fn entries_that_differ_in_case_name_one_service() {
        let declared = || {
            ["sshd", "SSHD", "other"]
                .map(|name| try_request(name, "").unwrap())
                .to_vec()
        };
        let names = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert!(select_requests(declared(), &names(&["sshd"]), &[]).is_err());
        assert_eq!(
            select_requests(declared(), &names(&["sshd", "SSHD"]), &[])
                .unwrap()
                .len(),
            2
        );
        let pending = std::collections::BTreeSet::from(["sshd".to_string()]);
        assert_eq!(select_pending(declared(), &pending).len(), 2);
    }
}
