use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use indexmap::IndexMap;
use jdx_err::{Result, bail, err};
use serde::{Deserialize, Serialize};

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourceOrigin, ResourcePlan};

pub use super::services_common::*;

#[derive(Clone, Debug)]
pub struct ServiceRequest {
    pub name: String,
    pub unit: String,
    pub state: ServiceState,
    pub enabled: bool,
    pub masked: bool,
    pub on_change: ServiceChangeAction,
    /// Whether the unit lives in the systemd user manager (`systemctl --user`) rather than the
    /// system manager.
    pub user: bool,
    pub origin: Option<ResourceOrigin>,
    /// Holds a reload, restart, or stop of the active unit until this check passes.
    pub restart_when: Option<crate::restart_gate::RestartWhen>,
    requires_paths: Vec<String>,
    inspection: Option<ServiceInspection>,
}

impl ServiceNotifications {
    fn change_for(&self, request: &ServiceRequest) -> ServiceChange {
        let Some(sources) = self.sources.get(&request.name) else {
            return ServiceChange::default();
        };
        ServiceChange {
            notified: true,
            provides_unit: sources
                .iter()
                .any(|source| request.is_managed_unit_file(source)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ServiceChange {
    notified: bool,
    provides_unit: bool,
}

#[derive(Clone, Debug)]
enum ServiceInspection {
    Missing,
    Unavailable(String),
    Present {
        active_state: String,
        unit_file_state: String,
        need_daemon_reload: bool,
        /// Why the unit's last start skipped it, when its own condition did:
        /// see [`skipped_by_condition`].
        skipped: Option<&'static str>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ServiceAction {
    #[serde(default)]
    stop_only: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    requires_paths: Vec<String>,
    /// the `[bootstrap.services]` entry it applies; not sent to the helper
    #[serde(skip)]
    name: String,
    unit: String,
    state: ServiceState,
    enabled: bool,
    masked: bool,
    on_change: ServiceChangeAction,
    #[serde(default)]
    user: bool,
    dependency_changed: bool,
    notified: bool,
    active: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ServicePlan {
    actions: Vec<ServiceAction>,
}

pub fn prepare_requests_from_config(config: &Config) -> Result<Vec<ServiceRequest>> {
    let system = compose_system_declarations(config)?
        .into_iter()
        .map(|(name, (config, origin))| (name, config, origin, false));
    let user = compose_existing_user_unit_declarations(config)?
        .into_iter()
        .map(|(name, (config, origin))| (name, config, origin, true));
    system
        .chain(user)
        .map(|(name, config, origin, user)| {
            ServiceRequest::from_toml_with_origin(name, config, Some(origin), user)
        })
        .collect()
}

pub fn requests_from_config(config: &Config) -> Result<Vec<ServiceRequest>> {
    let mut requests = prepare_requests_from_config(config)?;
    inspect_requests(&mut requests);
    Ok(requests)
}

pub fn status_requests_from_config(config: &Config) -> Result<Vec<ServiceRequest>> {
    requests_from_config(config)
}

/// Every entry of `[bootstrap.services]` that names a unit of the system or
/// user manager, uninspected, for [`select_requests`] to narrow by name.
pub fn declared_requests_from_config(config: &Config) -> Result<Vec<ServiceRequest>> {
    prepare_requests_from_config(config)
}

/// The requests in `declared` that `names` selects, inspected. Two entries
/// can name one unit (`docker` and `docker.service`), so selecting one of
/// them without the other is refused: applying it would change the unit the
/// other one declares. The same holds for an entry that names a unit of one
/// of the user services mise defines, which are `defined` (see
/// [`owns_unit`]).
pub fn select_requests(
    declared: Vec<ServiceRequest>,
    names: &[String],
    defined: &[crate::user_services::UserServiceRequest],
) -> Result<Vec<ServiceRequest>> {
    for request in declared.iter().filter(|request| request.user) {
        let unit = effective_unit(&request.unit);
        let owner = defined
            .iter()
            .find(|service| owns_unit(&service.name, service.state == ServiceState::Absent, &unit));
        if let Some(owner) = owner
            && names.contains(&owner.name) != names.contains(&request.name)
        {
            bail!(
                "bootstrap services '{}' and '{}' both manage {unit}; name both to apply it",
                owner.name,
                request.name
            );
        }
    }
    let (mut selected, rest): (Vec<_>, Vec<_>) = declared
        .into_iter()
        .partition(|request| names.contains(&request.name));
    for request in &selected {
        let unit = effective_unit(&request.unit);
        let shared = rest
            .iter()
            .find(|other| effective_unit(&other.unit) == unit && other.user == request.user);
        if let Some(other) = shared {
            bail!(
                "bootstrap services '{}' and '{}' both manage {unit}; name both to apply it",
                request.name,
                other.name
            );
        }
    }
    inspect_requests(&mut selected);
    Ok(selected)
}

/// The requests in `declared` that a reload recorded for one of `pending`
/// applies to: those services, and every other entry that names the same
/// unit, so the unit is applied as a whole, as a full apply would.
/// Uninspected.
pub fn select_pending(
    declared: Vec<ServiceRequest>,
    pending: &std::collections::BTreeSet<String>,
) -> Vec<ServiceRequest> {
    let units = declared
        .iter()
        .filter(|request| pending.contains(&request.name))
        .map(|request| (request.user, effective_unit(&request.unit).into_owned()))
        .collect::<std::collections::HashSet<_>>();
    declared
        .into_iter()
        .filter(|request| {
            units.contains(&(request.user, effective_unit(&request.unit).into_owned()))
        })
        .collect()
}

fn user_unit_name(name: &str, service: &ServiceTomlConfig) -> String {
    if service.adopts_existing_unit() {
        effective_unit(name).into_owned()
    } else {
        format!("dev.mise.{name}.service")
    }
}

/// A systemd-only command should validate conflicts only for declarations
/// affecting its units. A managed user service owns its sibling timer too.
pub(crate) fn prerequisite_sources(
    declarations: &[Declaration],
    units: &[crate::systemd::SystemdRequest],
) -> indexmap::IndexSet<String> {
    let mut targets = units
        .iter()
        .filter(|unit| !unit.is_absent())
        .flat_map(|unit| std::iter::once(unit.unit.clone()).chain(unit.activation_targets()))
        .collect::<std::collections::HashSet<_>>();
    for (name, (service, _)) in declarations {
        if defines_user_service(service) {
            let unit = user_unit_name(name, service);
            let timer = format!("dev.mise.{name}.timer");
            if targets.contains(&unit) || targets.contains(&timer) {
                targets.insert(unit);
                targets.insert(timer);
            }
        }
    }
    declarations
        .iter()
        .filter(|(name, (service, _))| {
            service.scope() == ServiceScope::User
                && targets.contains(&user_unit_name(name, service))
        })
        .map(|(name, _)| name.clone())
        .collect()
}

fn defines_user_service(service: &ServiceTomlConfig) -> bool {
    service.scope() == ServiceScope::User
        && !service.adopts_existing_unit()
        && service.state != ServiceState::Absent
}

/// A second declaration for the same unit must not start it before the
/// first declaration's prerequisites exist. Include user units defined by
/// mise before splitting them off from adopted user units.
pub(crate) fn share_required_paths(
    declarations: &mut IndexMap<String, (ServiceTomlConfig, ResourceOrigin)>,
    units: &mut [crate::systemd::SystemdRequest],
) {
    if units.iter().all(|unit| unit.requires_paths.is_empty())
        && declarations
            .values()
            .all(|(service, _)| service.requires_paths.is_empty())
    {
        return;
    }
    let defined = declarations
        .iter()
        .filter(|(_, (service, _))| defines_user_service(service))
        .map(|(name, _)| name.as_str());
    let key = |name: &str, service: &ServiceTomlConfig| {
        let user = service.scope() == ServiceScope::User;
        let unit = if user {
            user_unit_name(name, service)
        } else {
            effective_unit(name).into_owned()
        };
        (user, unit)
    };

    let mut system_paths = IndexMap::new();
    let mut user_paths = IndexMap::new();
    for (name, (service, _)) in declarations.iter() {
        if service.plugin_service(name).is_some() {
            continue;
        }
        if !service.requires_paths.is_empty() {
            let (user, unit) = key(name, service);
            let paths = if user {
                &mut user_paths
            } else {
                &mut system_paths
            };
            paths
                .entry(unit)
                .or_insert_with(indexmap::IndexSet::new)
                .extend(service.requires_paths.iter().cloned());
        }
    }
    crate::systemd::inherit_required_paths(&mut user_paths, units, defined);
    for (name, (service, _)) in declarations {
        if service.plugin_service(name).is_some() {
            continue;
        }
        let (user, unit) = key(name, service);
        let paths = if user { &user_paths } else { &system_paths };
        if let Some(required) = paths.get(&unit) {
            service.requires_paths = required.iter().cloned().collect();
        }
    }
}

/// The unit `systemctl` acts on when given `unit`: a name with no unit type
/// is a service, so `dev.mise.agent` is `dev.mise.agent.service`.
fn effective_unit(unit: &str) -> std::borrow::Cow<'_, str> {
    if crate::systemd::UNIT_SUFFIXES
        .iter()
        .any(|suffix| unit.ends_with(suffix))
    {
        unit.into()
    } else {
        format!("{unit}.service").into()
    }
}

/// Whether applying the user service `name` changes `unit` in the systemd
/// user manager (`crate::systemd` names its units `dev.mise.<name>`): the
/// service it runs as, and its timer, since an apply writes one of the two
/// and removes the other. Removing an `absent` service leaves the timer.
fn owns_unit(name: &str, absent: bool, unit: &str) -> bool {
    unit.strip_prefix("dev.mise.")
        .and_then(|unit| unit.strip_prefix(name))
        .is_some_and(|kind| kind == ".service" || (kind == ".timer" && !absent))
}

pub fn inspect_requests(requests: &mut [ServiceRequest]) {
    if requests.is_empty() {
        return;
    }
    let Some(systemctl) = systemctl_path() else {
        for request in requests {
            request.inspection = Some(ServiceInspection::Unavailable(
                "required command 'systemctl' was not found".to_string(),
            ));
        }
        return;
    };
    inspect_requests_with(&systemctl, requests);
}

fn inspect_requests_with(systemctl: &Path, requests: &mut [ServiceRequest]) {
    // A package upgrade can return while systemd is still re-executing.
    // Bound the wait per manager even when many units share an outage.
    let mut system = [100, 200, 400].into_iter();
    let mut user = system.clone();
    for request in requests {
        let delays = if request.user { &mut user } else { &mut system };
        request.inspection = Some(inspect_service(
            systemctl,
            &request.unit,
            request.user,
            delays,
        ));
    }
}

impl ServiceRequest {
    /// Whether it names a unit of the systemd user manager.
    pub fn is_user_unit(&self) -> bool {
        self.user
    }

    #[cfg(test)]
    fn from_toml(name: String, config: ServiceTomlConfig) -> Result<Self> {
        Self::from_toml_with_origin(name, config, None, false)
    }

    fn from_toml_with_origin(
        name: String,
        config: ServiceTomlConfig,
        origin: Option<ResourceOrigin>,
        user: bool,
    ) -> Result<Self> {
        let unit = normalize_unit_name(&name)?;
        validate_masked(&name, &config)?;
        crate::systemd::validate_required_paths(&name, &config.requires_paths)?;
        let enabled = config.enabled();
        let restart_when = crate::restart_gate::RestartWhen::from_toml(
            &format!("bootstrap service '{name}'"),
            config.restart_when,
        )?;
        Ok(Self {
            name,
            unit,
            state: config.state,
            enabled,
            masked: config.masked,
            on_change: config.on_change,
            user,
            origin,
            restart_when,
            requires_paths: config.requires_paths,
            inspection: None,
        })
    }

    pub(crate) fn plan(&self) -> ResourcePlan {
        let id = ResourceId::new("service", &self.name);
        let desired = self.desired();
        let Some(inspection) = &self.inspection else {
            return self.with_origin(ResourcePlan::new(
                id,
                "not inspected",
                desired,
                ResourceAction::Unknown,
            ));
        };
        let plan = match inspection {
            ServiceInspection::Missing => {
                ResourcePlan::new(id, "unit not found", desired, ResourceAction::Unknown)
            }
            ServiceInspection::Unavailable(reason) => ResourcePlan::new(
                id,
                format!("unavailable: {reason}"),
                desired,
                ResourceAction::Unknown,
            ),
            ServiceInspection::Present {
                active_state,
                unit_file_state,
                need_daemon_reload,
                skipped,
            } => {
                // starting a unit that skips itself again would skip it again
                let state_matches = active_state_matches(self.state, active_state)
                    || (self.state == ServiceState::Running && skipped.is_some());
                let enabled = unit_file_state_is_enabled(unit_file_state);
                let masked = unit_file_state_is_masked(unit_file_state);
                let enabled_matches = enabled == self.enabled;
                let masked_matches = masked == self.masked;
                let cannot_enable = self.enabled
                    && !enabled
                    && !masked
                    && !unit_file_state_is_enableable(unit_file_state);
                ResourcePlan::new(
                    id,
                    describe_current(active_state, unit_file_state, *need_daemon_reload, *skipped),
                    desired,
                    if cannot_enable {
                        ResourceAction::Unknown
                    } else if state_matches
                        && enabled_matches
                        && masked_matches
                        && !need_daemon_reload
                    {
                        ResourceAction::Noop
                    } else {
                        ResourceAction::Update
                    },
                )
            }
        };
        self.with_origin(plan)
    }

    fn with_origin(&self, plan: ResourcePlan) -> ResourcePlan {
        match &self.origin {
            Some(origin) => plan.with_origin(origin.clone()),
            None => plan,
        }
    }

    fn waiting_for(&self) -> Result<Option<&str>> {
        if self.state != ServiceState::Running && !self.enabled {
            return Ok(None);
        }
        crate::systemd::missing_path_for_manager(&self.requires_paths, !self.user)
    }

    // A missing prerequisite must not prevent an explicit stop. Preserve
    // current enablement while stopping, so we never enable a new unit.
    fn stop_while_waiting(&self) -> Option<Self> {
        if self.state != ServiceState::Stopped || !self.is_active() {
            return None;
        }
        let mut stop = self.clone();
        stop.enabled = matches!(&self.inspection, Some(ServiceInspection::Present { unit_file_state, .. }) if unit_file_state_is_enabled(unit_file_state));
        Some(stop)
    }

    fn plan_with_change(&self, change: ServiceChange) -> ResourcePlan {
        let mut plan = self.ready_plan(change, self.plan());
        match self.waiting_for() {
            Ok(Some(path)) if plan.action != ResourceAction::Noop => {
                // Keep the actual drift so status --missing still fails.
                plan.current = format!("waiting for {path}");
            }
            Err(error) => {
                plan.current = error.to_string();
                plan.action = ResourceAction::Unknown;
            }
            Ok(_) => {}
        }
        plan
    }

    fn ready_plan(&self, change: ServiceChange, mut plan: ResourcePlan) -> ResourcePlan {
        if change.provides_unit && matches!(self.inspection, Some(ServiceInspection::Missing)) {
            plan.current = "unit not found; pending managed unit-file change".to_string();
            plan.action = ResourceAction::Update;
            return plan;
        }
        if change.notified
            && self.state == ServiceState::Running
            && self.on_change != ServiceChangeAction::None
            && plan.action == ResourceAction::Noop
        {
            plan.action = ResourceAction::Update;
        }
        // only an action that interrupts the active unit waits, not one that
        // only enables or disables it
        if let Some(check) = &self.restart_when
            && plan.action == ResourceAction::Update
            && self
                .action(change)
                .ok()
                .flatten()
                .is_some_and(|action| action.interrupts())
        {
            plan.desired
                .push_str(&format!("; a restart waits {}", check.describe()));
        }
        plan
    }

    fn desired(&self) -> String {
        format!(
            "{}; {}; {}; on change {}",
            self.state.as_str(),
            if self.enabled { "enabled" } else { "disabled" },
            if self.masked { "masked" } else { "unmasked" },
            self.on_change.as_str(),
        )
    }

    fn action(&self, change: ServiceChange) -> Result<Option<ServiceAction>> {
        let changed_dependency = change.notified;
        let missing = matches!(self.inspection, Some(ServiceInspection::Missing));
        let notified = self.state == ServiceState::Running
            && changed_dependency
            && self.on_change != ServiceChangeAction::None;
        let dependency_changed =
            changed_dependency && (notified || missing || self.needs_daemon_reload());
        let plan = self.plan();
        match plan.action {
            ResourceAction::Noop if !notified || self.on_change == ServiceChangeAction::None => {
                Ok(None)
            }
            ResourceAction::Noop | ResourceAction::Update => Ok(Some(ServiceAction {
                stop_only: false,
                requires_paths: self.requires_paths.clone(),
                name: self.name.clone(),
                unit: self.unit.clone(),
                state: self.state,
                enabled: self.enabled,
                masked: self.masked,
                on_change: self.on_change,
                user: self.user,
                dependency_changed,
                notified,
                active: self.is_active(),
            })),
            ResourceAction::Unknown if change.provides_unit && missing => Ok(Some(ServiceAction {
                stop_only: false,
                requires_paths: self.requires_paths.clone(),
                name: self.name.clone(),
                unit: self.unit.clone(),
                state: self.state,
                enabled: self.enabled,
                masked: self.masked,
                on_change: self.on_change,
                user: self.user,
                dependency_changed,
                notified,
                active: false,
            })),
            ResourceAction::Unknown => bail!(
                "refusing unsafe change to bootstrap service '{}' ({}); inspect `mise bootstrap plan`",
                self.name,
                plan.current
            ),
            ResourceAction::Create | ResourceAction::Remove => {
                unreachable!("service lifecycle requests do not create or remove units")
            }
            ResourceAction::Run => unreachable!("services are never `run` resources"),
        }
    }

    fn from_action(action: &ServiceAction) -> Self {
        Self {
            name: action.unit.clone(),
            unit: action.unit.clone(),
            state: action.state,
            enabled: action.enabled,
            masked: action.masked,
            on_change: action.on_change,
            user: action.user,
            origin: None,
            restart_when: None,
            requires_paths: vec![],
            inspection: None,
        }
    }

    fn is_active(&self) -> bool {
        matches!(
            &self.inspection,
            Some(ServiceInspection::Present { active_state, .. })
                if matches!(active_state.as_str(), "active" | "reloading")
        )
    }

    fn needs_daemon_reload(&self) -> bool {
        matches!(
            self.inspection,
            Some(ServiceInspection::Present {
                need_daemon_reload: true,
                ..
            })
        )
    }

    fn is_managed_unit_file(&self, source: &ResourceId) -> bool {
        if source.kind != "file" {
            return false;
        }
        let path = Path::new(&source.name);
        let Some(parent) = path.parent() else {
            return false;
        };
        if !SYSTEM_UNIT_PATHS
            .iter()
            .any(|candidate| parent == *candidate)
        {
            return false;
        }
        path.file_name().is_some_and(|name| {
            name == self.unit.as_str()
                || instantiated_unit_template(&self.unit)
                    .is_some_and(|template| name == template.as_str())
        })
    }

    fn commands_after_reload(&self, notified: bool) -> Result<Vec<Vec<String>>> {
        Ok(self
            .action_after_reload(notified)?
            .map(|action| action.commands())
            .unwrap_or_default())
    }

    /// The action for this unit as `daemon-reload` left it.
    fn action_after_reload(&self, notified: bool) -> Result<Option<ServiceAction>> {
        let plan = self.plan();
        if plan.action == ResourceAction::Unknown {
            bail!(
                "refusing unsafe change to bootstrap service '{}'; current state remains unknown after systemctl daemon-reload: {}",
                self.name,
                plan.current
            );
        }
        self.action(ServiceChange {
            notified,
            provides_unit: false,
        })
    }
}

const SYSTEM_UNIT_PATHS: &[&str] = &[
    "/etc/systemd/system.control",
    "/run/systemd/system.control",
    "/run/systemd/transient",
    "/run/systemd/generator.early",
    "/etc/systemd/system",
    "/etc/systemd/system.attached",
    "/run/systemd/system",
    "/run/systemd/system.attached",
    "/run/systemd/generator",
    "/usr/local/lib/systemd/system",
    "/usr/local/share/systemd/system",
    "/usr/lib/systemd/system",
    "/usr/share/systemd/system",
    "/lib/systemd/system",
    "/run/systemd/generator.late",
];

fn instantiated_unit_template(unit: &str) -> Option<String> {
    let (prefix, instance) = unit.split_once('@')?;
    let suffix = instance.find('.').map(|index| &instance[index..])?;
    (!instance.starts_with('.')).then(|| format!("{prefix}@{suffix}"))
}

/// The services an earlier apply left a reload for, which a managed file's
/// `notify` asked for and the next services apply makes.
pub fn pending_reload_services() -> std::collections::BTreeSet<String> {
    crate::pending_reloads::recorded_services(&crate::pending_reloads::default_path())
}

pub fn plans_with_notifications(
    requests: &[ServiceRequest],
    notifications: &ServiceNotifications,
) -> Vec<ResourcePlan> {
    // a reload an earlier apply did not make is still pending
    let notifications = &crate::pending_reloads::with_recorded(
        &crate::pending_reloads::default_path(),
        notifications,
    );
    requests
        .iter()
        .map(|request| request.plan_with_change(notifications.change_for(request)))
        .collect()
}

pub fn apply(requests: &[ServiceRequest], dry_run: bool, yes: bool) -> Result<GatedServices> {
    apply_with_notifications(requests, &ServiceNotifications::default(), dry_run, yes)
}

pub fn apply_with_notifications(
    requests: &[ServiceRequest],
    notifications: &ServiceNotifications,
    dry_run: bool,
    yes: bool,
) -> Result<GatedServices> {
    // a reload an earlier apply did not make is asked for again: the file
    // that notified it already matches, so it notifies nothing now. A files
    // apply still writing what it recorded is waited for, except by a dry
    // run, which changes nothing.
    let pending_path = crate::pending_reloads::default_path();
    let recorded = if dry_run {
        crate::pending_reloads::Recorded::read(&pending_path)
    } else {
        crate::pending_reloads::Recorded::read_after_writes(&pending_path)
    };
    let own_notifications = notifications;
    let notifications = &recorded.with(own_notifications);
    let mut actions = vec![];
    let mut configured = vec![];
    let mut unknown = vec![];
    let mut gates = crate::service_apply::Gates::new();
    for request in requests {
        let stop;
        let waiting = request.waiting_for()?;
        let request = if let Some(path) = waiting {
            // Keep pending file notifications for the first apply after registration.
            crate::restart_gate::wait_for_path(
                format!("services: {}", request.unit),
                path,
                dry_run,
            )?;
            let Some(pending_stop) = request.stop_while_waiting() else {
                continue;
            };
            stop = pending_stop;
            &stop
        } else {
            configured.push(request.name.clone());
            request
        };
        let change = notifications.change_for(request);
        let plan = request.ready_plan(change, request.plan());
        if dry_run && plan.action == ResourceAction::Unknown {
            unknown.push(plan);
            continue;
        }
        if let Some(mut action) = request.action(change)? {
            action.stop_only = waiting.is_some();
            if let Some(check) = &request.restart_when
                && action.interrupts()
            {
                crate::service_apply::add_gate(&mut gates, &action, &request.name, check)?;
            }
            actions.push(action);
        }
    }
    if configured.is_empty() && actions.is_empty() && !requests.is_empty() {
        return Ok(GatedServices::default());
    }
    if dry_run {
        let has_unknown = !unknown.is_empty();
        for user in [false, true] {
            if actions.iter().any(|action| action.user == user) {
                miseprintln!(
                    "would run systemctl {}",
                    shell_words::join(scoped(user, vec!["daemon-reload".to_string()]))
                );
            }
        }
        for action in &actions {
            if let Some((_, check)) = gates.get(&(action.user, action.unit.clone())) {
                miseprintln!(
                    "wait {} before restarting {}",
                    check.describe(),
                    action.unit
                );
            }
            for command in action.commands() {
                miseprintln!(
                    "would run systemctl {}",
                    shell_words::join(scoped(action.user, command))
                );
            }
        }
        for resource in unknown {
            warn!(
                "would not change {}: current {}, desired {} (manual action required)",
                resource.id, resource.current, resource.desired
            );
        }
        if actions.is_empty() && !has_unknown {
            info!("services: already converged");
        }
        return Ok(GatedServices::default());
    }
    crate::service_apply::run(
        crate::service_apply::Changes {
            actions,
            gates,
            recorded,
            configured,
        },
        own_notifications,
        yes,
        apply_now,
    )
}

/// Apply `actions`: user units from this process, system units through the
/// privileged helper.
fn apply_now(actions: Vec<ServiceAction>) -> Result<bool> {
    // A user manager needs no privileges, so those units are driven from this process.
    let (user_actions, actions): (Vec<_>, Vec<_>) =
        actions.into_iter().partition(|action| action.user);
    let mut waiting = apply_actions(&user_actions)?;
    if !actions.is_empty() {
        let input = serde_json::to_vec(&ServicePlan { actions })?;
        let executable = std::env::current_exe()?.to_string_lossy().to_string();
        let output = crate::sudo::run_with_input_output(
            &executable,
            &[
                "--no-config".to_string(),
                "--no-env".to_string(),
                "--no-hooks".to_string(),
                "bootstrap".to_string(),
                "__apply-service-plan".to_string(),
            ],
            &input,
        )?;
        waiting.extend(serde_json::from_slice::<Waiting>(&output)?);
    }
    let complete = waiting.is_empty();
    for (unit, path) in waiting {
        crate::restart_gate::wait_for_path(format!("services: {unit}"), &path, false)?;
    }
    Ok(complete)
}

/// Unit and missing prerequisite, returned to the process that owns the
/// pending notification and pull report.
type Waiting = Vec<(String, String)>;

pub fn apply_privileged_plan_from_stdin() -> Result<()> {
    let plan: ServicePlan = serde_json::from_reader(std::io::stdin().lock())?;
    // The privileged plan never carries a user unit: `systemctl --user` would address root's
    // manager, not the caller's.
    if plan.actions.iter().any(|action| action.user) {
        bail!("refusing to apply a user service plan with elevated privileges");
    }
    let waiting = apply_actions(&plan.actions)?;
    serde_json::to_writer(std::io::stdout().lock(), &waiting)?;
    Ok(())
}

/// Run the planned changes against one manager; every action targets the same one.
fn apply_actions(actions: &[ServiceAction]) -> Result<Waiting> {
    let Some(first) = actions.first() else {
        return Ok(vec![]);
    };
    let systemctl =
        systemctl_path().ok_or_else(|| err!("required command 'systemctl' was not found"))?;
    apply_actions_with(&systemctl, actions, first.user)
}

fn apply_actions_with(
    systemctl: &std::path::Path,
    actions: &[ServiceAction],
    user: bool,
) -> Result<Waiting> {
    run_systemctl(systemctl, &["daemon-reload".to_string()], user)?;
    let mut commands = vec![];
    for action in actions {
        if action.stop_only {
            commands.push(action.commands());
            continue;
        }
        let mut request = ServiceRequest::from_action(action);
        // daemon-reload already reached the manager. Fail closed here without
        // extending the interval after the interruption checks.
        request.inspection = Some(inspect_service(
            systemctl,
            &request.unit,
            user,
            std::iter::empty(),
        ));
        commands.push(request.commands_after_reload(action.notified)?);
    }
    let mut waiting = vec![];
    for (action, service_commands) in actions.iter().zip(commands) {
        // Authentication and daemon-reload may have taken long enough for
        // registration to disappear. Check as the manager's own user.
        if !action.stop_only
            && (action.enabled || action.state == ServiceState::Running)
            && let Some(path) = crate::systemd::missing_path(&action.requires_paths)?
        {
            waiting.push((action.unit.clone(), path.to_owned()));
            if action.state == ServiceState::Stopped
                && service_commands.iter().any(|cmd| cmd[0] == "stop")
            {
                run_systemctl(systemctl, &["stop".to_string(), action.unit.clone()], user)?;
            }
            continue;
        }
        for command in service_commands {
            run_systemctl(systemctl, &command, user)?;
        }
    }
    Ok(waiting)
}

/// `args` for `systemctl`, addressed to the user manager when `user` is set.
fn scoped(user: bool, args: Vec<String>) -> Vec<String> {
    if user {
        std::iter::once("--user".to_string()).chain(args).collect()
    } else {
        args
    }
}

impl crate::service_apply::Action for ServiceAction {
    fn ready(&mut self) -> Result<bool> {
        if (self.state == ServiceState::Running || self.enabled)
            && let Some(path) =
                crate::systemd::missing_path_for_manager(&self.requires_paths, !self.user)?
        {
            crate::restart_gate::wait_for_path(format!("services: {}", self.unit), path, false)?;
            self.stop_only = self.state == ServiceState::Stopped;
            return Ok(self.stop_only);
        }
        Ok(true)
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn unit(&self) -> &str {
        &self.unit
    }

    fn user(&self) -> bool {
        self.user
    }

    fn notified(&self) -> bool {
        self.notified
    }

    fn dependency_changed(&self) -> bool {
        self.dependency_changed
    }
}

impl ServiceAction {
    /// Whether applying this action reloads, restarts, or stops the unit
    /// while it is active, which a `restart_when` check holds back.
    fn interrupts(&self) -> bool {
        self.active
            && (self.masked
                || matches!(
                    self.state_command(),
                    Some("stop" | "restart" | "reload" | "reload-or-restart")
                ))
    }

    fn commands(&self) -> Vec<Vec<String>> {
        let unit = self.unit.clone();
        if self.stop_only {
            return vec![vec!["stop".to_string(), unit]];
        }
        if self.masked {
            return vec![
                vec!["stop".to_string(), unit.clone()],
                vec!["disable".to_string(), unit.clone()],
                vec!["mask".to_string(), unit],
            ];
        }
        let mut commands = vec![
            vec!["unmask".to_string(), unit.clone()],
            vec![
                if self.enabled { "enable" } else { "disable" }.to_string(),
                unit.clone(),
            ],
        ];
        if let Some(command) = self.state_command() {
            commands.push(vec![command.to_string(), unit]);
        }
        commands
    }

    fn state_command(&self) -> Option<&'static str> {
        match self.state {
            ServiceState::Stopped => Some("stop"),
            ServiceState::Running if self.notified && self.active => match self.on_change {
                ServiceChangeAction::Reload => Some("reload"),
                ServiceChangeAction::Restart => Some("restart"),
                ServiceChangeAction::ReloadOrRestart => Some("reload-or-restart"),
                ServiceChangeAction::None => None,
            },
            ServiceState::Running => Some("start"),
            // rejected for system services by `compose_system_declarations`
            ServiceState::Absent => Some("stop"),
            ServiceState::Unchanged => None,
        }
    }
}

fn inspect_service(
    systemctl: &Path,
    unit: &str,
    user: bool,
    mut delays: impl Iterator<Item = u64>,
) -> ServiceInspection {
    let args = scoped(
        user,
        vec![
            "show".to_string(),
            "--no-pager".to_string(),
            "--property=LoadState".to_string(),
            "--property=ActiveState".to_string(),
            "--property=UnitFileState".to_string(),
            "--property=NeedDaemonReload".to_string(),
            "--property=ConditionResult".to_string(),
            "--property=ConditionTimestampMonotonic".to_string(),
            "--property=AssertResult".to_string(),
            "--property=Result".to_string(),
            "--".to_string(),
            unit.to_string(),
        ],
    );
    loop {
        let output = match systemctl_output(systemctl, &args) {
            Ok(output) => output,
            Err(error) => {
                return ServiceInspection::Unavailable(format!("systemctl show: {error}"));
            }
        };
        if output.status.success() {
            return parse_inspection(&String::from_utf8_lossy(&output.stdout));
        }
        let error = output_error(&output);
        if transient_bus_error(&error)
            && let Some(ms) = delays.next()
        {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            continue;
        }
        return ServiceInspection::Unavailable(format!("systemctl show: {error}"));
    }
}

// systemctl_output sets LC_ALL=C. The bus may refuse a new connection
// or disconnect a query it already accepted.
fn transient_bus_error(error: &str) -> bool {
    [
        "Broken pipe",
        "Connection refused",
        "Connection reset by peer",
        "Connection terminated",
        "Remote peer disconnected",
        "Transport endpoint is not connected",
        "Message recipient disconnected from message bus without replying",
    ]
    .iter()
    .any(|reason| error.contains(reason))
}

fn parse_inspection(output: &str) -> ServiceInspection {
    let properties = output
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect::<IndexMap<_, _>>();
    let load_state = properties.get("LoadState").copied().unwrap_or("not-found");
    if load_state == "not-found" {
        return ServiceInspection::Missing;
    }
    let active_state = properties.get("ActiveState").copied().unwrap_or("unknown");
    ServiceInspection::Present {
        active_state: active_state.to_string(),
        unit_file_state: properties
            .get("UnitFileState")
            .copied()
            .unwrap_or("unknown")
            .to_string(),
        need_daemon_reload: properties.get("NeedDaemonReload") == Some(&"yes"),
        skipped: skipped_by_condition(&properties, active_state),
    }
}

/// Why the unit's last start skipped it, if its own condition did. systemd
/// leaves a unit inactive, not failed, when a `Condition*=` setting is unmet,
/// such as `ConditionVirtualization=` on a VM (`ConditionResult=no`), or an
/// `ExecCondition=` command exits 1 to 254 (`Result=exec-condition`).
/// Starting it again would skip it again, so it is not drift. An unmet
/// `Assert*=` or a crash fails the start instead, and stays drift.
fn skipped_by_condition(
    properties: &IndexMap<&str, &str>,
    active_state: &str,
) -> Option<&'static str> {
    // `ConditionResult` is also `no` for a unit whose conditions were never
    // checked, which has no timestamp
    let checked = properties
        .get("ConditionTimestampMonotonic")
        .is_some_and(|timestamp| !matches!(*timestamp, "" | "0"));
    if active_state != "inactive" || !checked {
        return None;
    }
    let exec_condition = properties.get("Result") == Some(&"exec-condition");
    // every start checks the conditions again, so `ConditionResult=no`
    // describes the last start. An `ExecCondition=` skip sets it too from
    // systemd 248, but before that leaves it `yes`. `Result` alone is not
    // enough: a later start that fails an `Assert*=` never resets it, but
    // sets `AssertResult=no`, which an `ExecCondition=` skip passed.
    if properties.get("ConditionResult") == Some(&"no") {
        // a later start that an unmet `Condition*=` skipped keeps the
        // `Result` of an earlier `ExecCondition=` skip, so this pair does not
        // say which one skipped it
        return Some(if exec_condition {
            "Condition*= or ExecCondition= unmet"
        } else {
            "start condition unmet"
        });
    }
    (exec_condition && properties.get("AssertResult") == Some(&"yes"))
        .then_some("ExecCondition= command exited 1 to 254")
}

fn run_systemctl(systemctl: &std::path::Path, args: &[String], user: bool) -> Result<()> {
    let args = &scoped(user, args.to_vec());
    info!("$ {} {}", systemctl.display(), shell_words::join(args));
    let output = systemctl_output(systemctl, args)?;
    if !output.status.success() {
        bail!(
            "systemctl {} failed: {}",
            shell_words::join(args),
            output_error(&output)
        );
    }
    Ok(())
}

fn systemctl_output(systemctl: &std::path::Path, args: &[String]) -> Result<Output> {
    Ok(Command::new(systemctl)
        .args(args)
        .env("LC_ALL", "C")
        .env("SYSTEMD_PAGER", "")
        .output()?)
}

fn output_error(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.is_empty() {
        format!("systemctl exited with {}", output.status)
    } else {
        stderr
    }
}

fn systemctl_path() -> Option<PathBuf> {
    [
        "/usr/bin/systemctl",
        "/bin/systemctl",
        "/run/current-system/sw/bin/systemctl",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
}

fn normalize_unit_name(name: &str) -> Result<String> {
    if name.is_empty()
        || name.len() > 255
        || name.starts_with('-')
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_.@:-".contains(character))
    {
        bail!(
            "invalid bootstrap service name '{name}': use at most 255 ASCII letters, digits, '.', '_', '@', ':', or '-'"
        );
    }
    if name.contains('.') {
        Ok(name.to_string())
    } else {
        Ok(format!("{name}.service"))
    }
}

fn describe_current(
    active_state: &str,
    unit_file_state: &str,
    need_daemon_reload: bool,
    skipped: Option<&str>,
) -> String {
    let mut current = format!("{active_state}; {unit_file_state}");
    if let Some(reason) = skipped {
        current.push_str(&format!("; skipped by its own condition ({reason})"));
    }
    if need_daemon_reload {
        current.push_str("; daemon reload needed");
    }
    current
}

fn active_state_matches(desired: ServiceState, current: &str) -> bool {
    match desired {
        ServiceState::Running => matches!(current, "active" | "reloading"),
        ServiceState::Stopped | ServiceState::Absent => current == "inactive",
        ServiceState::Unchanged => true,
    }
}

fn unit_file_state_is_enabled(state: &str) -> bool {
    matches!(state, "enabled" | "enabled-runtime")
}

fn unit_file_state_is_masked(state: &str) -> bool {
    matches!(state, "masked" | "masked-runtime")
}

fn unit_file_state_is_enableable(state: &str) -> bool {
    matches!(
        state,
        "disabled" | "enabled" | "enabled-runtime" | "linked" | "linked-runtime" | "indirect"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notifications(path: &str) -> ServiceNotifications {
        let mut notifications = ServiceNotifications::default();
        notifications.notify_file(Path::new(path), &["example".to_string()]);
        notifications
    }

    #[test]
    fn scopes_commands_to_the_user_manager() {
        let args = vec![
            "enable".to_string(),
            "gnome-keyring-daemon.service".to_string(),
        ];
        assert_eq!(scoped(false, args.clone()), args);
        assert_eq!(
            scoped(true, args),
            ["--user", "enable", "gnome-keyring-daemon.service"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn applies_a_user_unit_through_the_user_manager() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls");
        let systemctl = dir.path().join("systemctl");
        std::fs::write(
            &systemctl,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$2\" = show ]; then\n  printf 'LoadState=loaded\\nActiveState=inactive\\nUnitFileState=disabled\\nNeedDaemonReload=no\\n'\nfi\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let action = ServiceAction {
            stop_only: false,
            requires_paths: vec![],
            name: String::new(),
            unit: "gnome-keyring-daemon.service".to_string(),
            state: ServiceState::Running,
            enabled: true,
            masked: false,
            on_change: ServiceChangeAction::default(),
            user: true,
            dependency_changed: false,
            notified: false,
            active: false,
        };
        // Simulate the privileged plan round trip, losing registration
        // after confirmation but before the helper runs.
        let mut deferred = action.clone();
        let missing = dir.path().join("registration").display().to_string();
        deferred.requires_paths = vec![missing.clone()];
        let wire = serde_json::to_vec(&ServicePlan {
            actions: vec![deferred],
        })
        .unwrap();
        let plan: ServicePlan = serde_json::from_slice(&wire).unwrap();
        assert_eq!(
            apply_actions_with(&systemctl, &plan.actions, true).unwrap(),
            vec![(action.unit.clone(), missing)]
        );
        let before = std::fs::read_to_string(&log).unwrap();
        assert!(!before.contains("enable ") && !before.contains("start "));
        std::fs::write(&log, "").unwrap();
        apply_actions_with(&systemctl, &[action], true).unwrap();
        let calls = std::fs::read_to_string(&log).unwrap();
        let calls = calls.lines().collect::<Vec<_>>();
        assert_eq!(calls.len(), 5, "{calls:?}");
        assert!(
            calls.iter().all(|call| call.starts_with("--user ")),
            "{calls:?}"
        );
        assert_eq!(calls[0], "--user daemon-reload");
        assert!(calls[1].starts_with("--user show "), "{calls:?}");
        assert_eq!(
            calls[2..],
            [
                "--user unmask gnome-keyring-daemon.service",
                "--user enable gnome-keyring-daemon.service",
                "--user start gnome-keyring-daemon.service",
            ]
        );
    }

    #[test]
    fn validates_and_normalizes_service_names() {
        assert_eq!(normalize_unit_name("docker").unwrap(), "docker.service");
        assert_eq!(
            normalize_unit_name("postgresql@16-main.service").unwrap(),
            "postgresql@16-main.service"
        );
        assert!(normalize_unit_name("../docker").is_err());
        assert!(normalize_unit_name("--help").is_err());
    }

    #[test]
    fn a_pending_reload_selects_every_entry_for_its_unit() {
        let declared = ["docker", "docker.service", "nginx", "redis"]
            .into_iter()
            .map(|name| ServiceRequest::from_toml(name.to_string(), Default::default()).unwrap())
            .collect::<Vec<_>>();
        let pending = [
            "docker".to_string(),
            "redis".to_string(),
            "gone".to_string(),
        ]
        .into();
        let selected = select_pending(declared, &pending)
            .into_iter()
            .map(|request| request.name)
            .collect::<Vec<_>>();
        assert_eq!(selected, ["docker", "docker.service", "redis"]);
    }

    #[test]
    fn selecting_one_of_two_entries_for_a_unit_is_refused() {
        let declared = |names: &[&str]| {
            names
                .iter()
                .map(|name| {
                    let mut request =
                        ServiceRequest::from_toml(name.to_string(), Default::default()).unwrap();
                    // inspected already, so the test starts no systemctl
                    request.inspection = Some(ServiceInspection::Unavailable(String::new()));
                    request.user = name.starts_with("dev.mise.");
                    request
                })
                .collect::<Vec<_>>()
        };
        let agent = |state| {
            let config = ServiceTomlConfig {
                command: Some("/bin/true".into()),
                state,
                ..Default::default()
            };
            crate::user_services::UserServiceRequest::from_toml("agent".into(), config, None)
                .unwrap()
        };
        let select = |declared: Vec<ServiceRequest>, state, names: &[&str]| {
            let names: Vec<_> = names.iter().map(|name| name.to_string()).collect();
            select_requests(declared, &names, &[agent(state)])
                .map(|selected| {
                    selected
                        .into_iter()
                        .map(|request| request.name)
                        .collect::<Vec<_>>()
                })
                .map_err(|err| err.to_string())
        };
        let running = ServiceState::default();
        let both = |a: &str, b: &str, unit: &str| {
            format!("bootstrap services '{a}' and '{b}' both manage {unit}; name both to apply it")
        };

        let system = || declared(&["docker", "docker.service", "nginx", "a.b", "a.b.service"]);
        assert_eq!(
            select(system(), running, &["docker"]).unwrap_err(),
            both("docker", "docker.service", "docker.service")
        );
        assert_eq!(
            select(system(), running, &["docker", "docker.service"]).unwrap(),
            ["docker", "docker.service"]
        );
        assert_eq!(select(system(), running, &["nginx"]).unwrap(), ["nginx"]);
        // a name with a dot and no unit type is a service too
        assert_eq!(
            select(system(), running, &["a.b"]).unwrap_err(),
            both("a.b", "a.b.service", "a.b.service")
        );
        // the same unit name in the user manager is another unit
        let mut split = system();
        split[1].user = true;
        assert_eq!(select(split, running, &["docker"]).unwrap(), ["docker"]);

        // `agent` is a user service mise defines: it owns the timer another
        // entry manages, whichever of the two is named
        let timer = || declared(&["dev.mise.agent.timer"]);
        let shared = both("agent", "dev.mise.agent.timer", "dev.mise.agent.timer");
        assert_eq!(select(timer(), running, &["agent"]).unwrap_err(), shared);
        assert_eq!(
            select(timer(), running, &["dev.mise.agent.timer"]).unwrap_err(),
            shared
        );
        assert_eq!(
            select(timer(), running, &["agent", "dev.mise.agent.timer"]).unwrap(),
            ["dev.mise.agent.timer"]
        );
        // removing an absent service leaves its timer alone
        assert_eq!(
            select(timer(), ServiceState::Absent, &["agent"]).unwrap(),
            Vec::<String>::new()
        );
        // its service unit, under either name, is the one it removes
        for name in ["dev.mise.agent", "dev.mise.agent.service"] {
            assert_eq!(
                select(declared(&[name]), ServiceState::Absent, &["agent"]).unwrap_err(),
                both("agent", name, "dev.mise.agent.service")
            );
        }
    }

    #[test]
    fn owns_the_service_and_the_timer_of_a_user_service() {
        assert!(owns_unit("agent", false, "dev.mise.agent.service"));
        assert!(owns_unit("agent", false, "dev.mise.agent.timer"));
        assert!(owns_unit("agent", true, "dev.mise.agent.service"));
        assert!(!owns_unit("agent", true, "dev.mise.agent.timer"));
        assert!(!owns_unit("agent", false, "dev.mise.agent.socket"));
        assert!(!owns_unit("agent", false, "dev.mise.agent2.timer"));
        assert!(!owns_unit("agent", false, "agent.service"));
        assert!(owns_unit("a.b", false, "dev.mise.a.b.timer"));
        assert_eq!(effective_unit("dev.mise.agent"), "dev.mise.agent.service");
        assert_eq!(
            effective_unit("dev.mise.agent.timer"),
            "dev.mise.agent.timer"
        );
        assert_eq!(effective_unit("docker"), "docker.service");
    }

    #[test]
    fn rejects_contradictory_masking() {
        assert!(
            ServiceRequest::from_toml(
                "example".to_string(),
                ServiceTomlConfig {
                    masked: true,
                    ..Default::default()
                },
            )
            .is_err()
        );
        assert!(
            ServiceRequest::from_toml(
                "example".to_string(),
                ServiceTomlConfig {
                    state: ServiceState::Stopped,
                    enabled: Some(false),
                    masked: true,
                    ..Default::default()
                },
            )
            .is_ok()
        );
    }

    #[cfg(unix)]
    fn inspect_with_stub(
        failures: usize,
        message: &str,
        scopes: &[bool],
    ) -> (Vec<ServiceRequest>, usize) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let systemctl = dir.path().join("systemctl");
        std::fs::write(
            &systemctl,
            format!(
                r#"#!/bin/sh
[ "$1" = --user ] && shift
[ "$1" = show ] || exit 2
echo show >> "$0.calls"
if [ "$(wc -l < "$0.calls")" -le {failures} ]; then
    echo '{message}' >&2
    exit 1
fi
printf 'LoadState=loaded\nActiveState=active\nUnitFileState=enabled\n'
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut requests = scopes
            .iter()
            .map(|&user| {
                let mut request =
                    ServiceRequest::from_toml("chrony".to_string(), Default::default()).unwrap();
                request.user = user;
                request
            })
            .collect::<Vec<_>>();
        inspect_requests_with(&systemctl, &mut requests);
        let calls = std::fs::read_to_string(dir.path().join("systemctl.calls")).unwrap();
        (requests, calls.lines().count())
    }

    #[cfg(unix)]
    const REFUSED: &str =
        "Failed to connect to system scope bus via local transport: Connection refused";

    #[cfg(unix)]
    #[test]
    fn retries_inspection_while_systemd_reexecutes() {
        for error in [
            REFUSED,
            "Failed to get properties: Connection reset by peer",
            "Failed to get properties: Broken pipe",
            "Failed to get properties: Remote peer disconnected",
        ] {
            let (requests, calls) = inspect_with_stub(2, error, &[false]);
            assert_eq!(calls, 3);
            assert!(
                requests[0]
                    .action(ServiceChange::default())
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn shares_retries_only_within_the_same_manager() {
        let (requests, calls) = inspect_with_stub(6, REFUSED, &[false, false, true]);
        assert_eq!(calls, 7);
        assert_eq!(requests[0].plan().action, ResourceAction::Unknown);
        assert_eq!(requests[1].plan().action, ResourceAction::Unknown);
        assert_eq!(requests[2].plan().action, ResourceAction::Noop);
    }

    #[cfg(unix)]
    #[test]
    fn reports_inspection_errors_and_limits_retries() {
        for (message, expected) in [(REFUSED, 4), ("Access denied", 1)] {
            let (requests, calls) = inspect_with_stub(5, message, &[false]);
            let request = &requests[0];
            assert_eq!(calls, expected);
            for result in [
                request.action(ServiceChange::default()),
                request.action_after_reload(false),
            ] {
                let error = result.unwrap_err().to_string();
                assert!(
                    error.contains("chrony")
                        && error.contains("systemctl show")
                        && error.contains(message),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn parses_systemctl_properties() {
        assert!(matches!(
            parse_inspection("LoadState=not-found\nActiveState=inactive\nUnitFileState=\n"),
            ServiceInspection::Missing
        ));
        let ServiceInspection::Present {
            active_state,
            unit_file_state,
            ..
        } = parse_inspection("LoadState=loaded\nActiveState=active\nUnitFileState=enabled\n")
        else {
            panic!("expected present service")
        };
        assert_eq!(active_state, "active");
        assert_eq!(unit_file_state, "enabled");
    }

    #[test]
    fn plans_service_convergence_and_static_failures() {
        let mut request =
            ServiceRequest::from_toml("docker".to_string(), Default::default()).unwrap();
        request.inspection = Some(ServiceInspection::Present {
            active_state: "active".to_string(),
            unit_file_state: "enabled".to_string(),
            need_daemon_reload: false,
            skipped: None,
        });
        assert_eq!(request.plan().action, ResourceAction::Noop);
        request.inspection = Some(ServiceInspection::Present {
            active_state: "active".to_string(),
            unit_file_state: "enabled".to_string(),
            need_daemon_reload: true,
            skipped: None,
        });
        assert_eq!(request.plan().action, ResourceAction::Update);
        request.inspection = Some(ServiceInspection::Present {
            active_state: "inactive".to_string(),
            unit_file_state: "disabled".to_string(),
            need_daemon_reload: false,
            skipped: None,
        });
        assert_eq!(request.plan().action, ResourceAction::Update);
        request.inspection = Some(ServiceInspection::Present {
            active_state: "active".to_string(),
            unit_file_state: "static".to_string(),
            need_daemon_reload: false,
            skipped: None,
        });
        assert_eq!(request.plan().action, ResourceAction::Unknown);
    }

    #[test]
    fn orders_mask_and_unmask_actions_safely() {
        let masked = ServiceAction {
            stop_only: false,
            requires_paths: vec![],
            name: String::new(),
            unit: "example.service".to_string(),
            state: ServiceState::Stopped,
            enabled: false,
            masked: true,
            on_change: ServiceChangeAction::default(),
            user: false,
            dependency_changed: false,
            notified: false,
            active: false,
        };
        assert_eq!(
            masked.commands(),
            vec![
                vec!["stop", "example.service"],
                vec!["disable", "example.service"],
                vec!["mask", "example.service"],
            ]
        );
        let running = ServiceAction {
            stop_only: false,
            requires_paths: vec![],
            name: String::new(),
            unit: "example.service".to_string(),
            state: ServiceState::Running,
            enabled: true,
            masked: false,
            on_change: ServiceChangeAction::default(),
            user: false,
            dependency_changed: false,
            notified: false,
            active: false,
        };
        assert_eq!(
            running.commands(),
            vec![
                vec!["unmask", "example.service"],
                vec!["enable", "example.service"],
                vec!["start", "example.service"],
            ]
        );

        let notified = ServiceAction {
            name: String::new(),
            dependency_changed: true,
            notified: true,
            active: true,
            ..running
        };
        assert_eq!(
            notified.commands(),
            vec![
                vec!["unmask", "example.service"],
                vec!["enable", "example.service"],
                vec!["reload-or-restart", "example.service"],
            ]
        );
    }

    #[test]
    fn notifications_do_not_act_on_stopped_services() {
        let mut request = ServiceRequest::from_toml(
            "example".to_string(),
            ServiceTomlConfig {
                state: ServiceState::Stopped,
                enabled: Some(false),
                on_change: ServiceChangeAction::Restart,
                ..Default::default()
            },
        )
        .unwrap();
        request.inspection = Some(ServiceInspection::Present {
            active_state: "inactive".to_string(),
            unit_file_state: "disabled".to_string(),
            need_daemon_reload: false,
            skipped: None,
        });
        let change = notifications("/etc/example.conf").change_for(&request);
        assert!(request.action(change).unwrap().is_none());
        assert_eq!(
            request.plan_with_change(change).action,
            ResourceAction::Noop
        );
    }

    #[test]
    fn status_plans_include_pending_notifications() {
        let mut request =
            ServiceRequest::from_toml("example".to_string(), Default::default()).unwrap();
        request.inspection = Some(ServiceInspection::Present {
            active_state: "active".to_string(),
            unit_file_state: "enabled".to_string(),
            need_daemon_reload: false,
            skipped: None,
        });

        assert_eq!(request.plan().action, ResourceAction::Noop);
        assert_eq!(
            plans_with_notifications(&[request], &notifications("/etc/example.conf"))[0].action,
            ResourceAction::Update
        );
    }

    #[test]
    fn registration_does_not_block_a_stop_or_enable_a_disabled_unit() {
        let mut request = running_example(
            "LoadState=loaded\nActiveState=active\nUnitFileState=disabled\nNeedDaemonReload=no\n",
        );
        request.state = ServiceState::Stopped;
        let stop = request.stop_while_waiting().unwrap();
        assert!(!stop.enabled);
        assert_eq!(stop.plan().action, ResourceAction::Update);
    }

    #[test]
    fn registration_lost_during_confirmation_defers_a_notified_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registered");
        std::fs::write(&path, "").unwrap();
        let mut request = running_example(
            "LoadState=loaded\nActiveState=inactive\nUnitFileState=disabled\nNeedDaemonReload=no\n",
        );
        request.requires_paths = vec![path.display().to_string()];
        let change = notifications("/etc/example.conf").change_for(&request);
        let action = request.action(change).unwrap().unwrap();
        assert!(action.notified);
        std::fs::remove_file(path).unwrap();
        assert!(
            crate::service_apply::ready_actions(vec![action])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn registration_lost_during_restart_check_leaves_only_the_stop() {
        use crate::service_apply::Action;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registered");
        std::fs::write(&path, "").unwrap();
        let mut request = running_example(
            "LoadState=loaded\nActiveState=active\nUnitFileState=disabled\nNeedDaemonReload=no\n",
        );
        request.requires_paths = vec![path.display().to_string()];
        request.state = ServiceState::Stopped;
        let mut action = request.action(ServiceChange::default()).unwrap().unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(action.ready().unwrap());
        assert_eq!(action.commands(), vec![vec!["stop", "example.service"]]);
    }

    #[test]
    fn managed_unit_waits_for_registration_before_activation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registered");
        let mut request = ServiceRequest::from_toml(
            "example".into(),
            ServiceTomlConfig {
                requires_paths: vec![path.display().to_string()],
                ..Default::default()
            },
        )
        .unwrap();
        request.inspection = Some(ServiceInspection::Missing);
        let change = notifications("/etc/systemd/system/example.service").change_for(&request);
        let plan = request.plan_with_change(change);
        assert_eq!(plan.action, ResourceAction::Update);
        assert_eq!(plan.current, format!("waiting for {}", path.display()));
        std::fs::write(path, "").unwrap();
        assert_eq!(
            request.plan_with_change(change).action,
            ResourceAction::Update
        );
    }

    #[test]
    fn missing_services_are_only_retried_after_their_unit_file_changes() {
        let mut request =
            ServiceRequest::from_toml("example".to_string(), Default::default()).unwrap();
        request.inspection = Some(ServiceInspection::Missing);
        let unrelated = notifications("/etc/example.conf").change_for(&request);
        let unit_file = notifications("/etc/systemd/system/example.service").change_for(&request);
        assert_eq!(request.plan().action, ResourceAction::Unknown);
        assert_eq!(
            request.plan_with_change(unrelated).action,
            ResourceAction::Unknown
        );
        assert!(request.action(unrelated).is_err());
        assert_eq!(
            request.plan_with_change(unit_file).action,
            ResourceAction::Update
        );
        let action = request.action(unit_file).unwrap().unwrap();
        assert!(action.dependency_changed);
        assert!(action.notified);
    }

    #[test]
    fn instantiated_services_accept_managed_template_units() {
        let request =
            ServiceRequest::from_toml("worker@blue".to_string(), Default::default()).unwrap();
        let mut notifications = ServiceNotifications::default();
        notifications.notify_file(
            Path::new("/etc/systemd/system/worker@.service"),
            &["worker@blue".to_string()],
        );
        let change = notifications.change_for(&request);
        assert!(change.provides_unit);
    }

    #[test]
    fn daemon_reload_does_not_imply_a_service_notification() {
        let mut request =
            ServiceRequest::from_toml("example".to_string(), Default::default()).unwrap();
        request.inspection = Some(ServiceInspection::Present {
            active_state: "active".to_string(),
            unit_file_state: "enabled".to_string(),
            need_daemon_reload: true,
            skipped: None,
        });
        let action = request.action(ServiceChange::default()).unwrap().unwrap();
        assert!(!action.dependency_changed);
        assert!(!action.notified);

        request.inspection = Some(ServiceInspection::Present {
            active_state: "active".to_string(),
            unit_file_state: "enabled".to_string(),
            need_daemon_reload: false,
            skipped: None,
        });
        assert!(
            request
                .commands_after_reload(action.notified)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn unchanged_state_enables_or_disables_without_starting_or_stopping() {
        let request = |enabled: bool, active_state: &str, unit_file_state: &str| {
            let mut request = ServiceRequest::from_toml(
                "example".to_string(),
                ServiceTomlConfig {
                    state: ServiceState::Unchanged,
                    enabled: Some(enabled),
                    on_change: ServiceChangeAction::Restart,
                    ..Default::default()
                },
            )
            .unwrap();
            request.inspection = Some(ServiceInspection::Present {
                active_state: active_state.to_string(),
                unit_file_state: unit_file_state.to_string(),
                need_daemon_reload: false,
                skipped: None,
            });
            request
        };
        for (enabled, matching, other, command) in [
            (true, "enabled", "disabled", "enable"),
            (false, "disabled", "enabled", "disable"),
        ] {
            // a unit already enabled or disabled as declared is converged whether or not it
            // is running
            for active_state in ["active", "inactive", "failed"] {
                let request = request(enabled, active_state, matching);
                assert_eq!(request.plan().action, ResourceAction::Noop);
                // and a changed dependency neither reloads nor restarts it
                let change = notifications("/etc/example.conf").change_for(&request);
                assert!(request.action(change).unwrap().is_none());
                assert_eq!(
                    request.plan_with_change(change).action,
                    ResourceAction::Noop
                );
            }
            // otherwise only the unit-file state changes
            for active_state in ["active", "inactive"] {
                let request = request(enabled, active_state, other);
                assert_eq!(request.plan().action, ResourceAction::Update);
                let action = request.action(ServiceChange::default()).unwrap().unwrap();
                assert_eq!(
                    action.commands(),
                    [
                        vec!["unmask".to_string(), "example.service".to_string()],
                        vec![command.to_string(), "example.service".to_string()],
                    ]
                );
            }
        }
        assert!(
            ServiceRequest::from_toml(
                "example".to_string(),
                ServiceTomlConfig {
                    state: ServiceState::Unchanged,
                    enabled: Some(false),
                    masked: true,
                    ..Default::default()
                },
            )
            .is_err()
        );
    }

    #[test]
    fn stopped_service_drift_remains_independently_confirmable() {
        let mut request = ServiceRequest::from_toml(
            "example".to_string(),
            ServiceTomlConfig {
                state: ServiceState::Stopped,
                enabled: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        request.inspection = Some(ServiceInspection::Present {
            active_state: "active".to_string(),
            unit_file_state: "enabled".to_string(),
            need_daemon_reload: false,
            skipped: None,
        });
        let action = request
            .action(notifications("/etc/example.conf").change_for(&request))
            .unwrap()
            .unwrap();
        assert!(!action.dependency_changed);
        assert!(!action.notified);
    }

    /// `example.service`, declared `state = "running"` and enabled, as
    /// `systemctl show` describes it in `output`.
    fn running_example(output: &str) -> ServiceRequest {
        let mut request =
            ServiceRequest::from_toml("example".to_string(), Default::default()).unwrap();
        request.inspection = Some(parse_inspection(output));
        request
    }

    #[test]
    fn a_unit_its_own_condition_skipped_is_not_drift() {
        // smartmontools on a VM: `ConditionVirtualization=no` is unmet
        let request = running_example(
            "Result=success\nNeedDaemonReload=no\nConditionResult=no\n\
             ConditionTimestampMonotonic=4826512\nLoadState=loaded\n\
             ActiveState=inactive\nUnitFileState=enabled\n",
        );
        let plan = request.plan();
        assert_eq!(plan.action, ResourceAction::Noop);
        assert_eq!(
            plan.current,
            "inactive; enabled; skipped by its own condition (start condition unmet)"
        );
        assert!(request.action(ServiceChange::default()).unwrap().is_none());
    }

    #[test]
    fn a_unit_its_exec_condition_skipped_is_not_drift() {
        let request = running_example(
            "Result=exec-condition\nNeedDaemonReload=no\nConditionResult=no\n\
             ConditionTimestampMonotonic=4826512\nLoadState=loaded\n\
             ActiveState=inactive\nUnitFileState=enabled\n",
        );
        let plan = request.plan();
        assert_eq!(plan.action, ResourceAction::Noop);
        assert_eq!(
            plan.current,
            "inactive; enabled; skipped by its own condition (Condition*= or ExecCondition= unmet)"
        );
    }

    #[test]
    fn an_exec_condition_skip_on_systemd_before_248_is_not_drift() {
        // systemd 245 leaves `ConditionResult=yes` after the skip
        let request = running_example(
            "Result=exec-condition\nNeedDaemonReload=no\nConditionResult=yes\n\
             AssertResult=yes\nConditionTimestampMonotonic=4826512\n\
             LoadState=loaded\nActiveState=inactive\nUnitFileState=enabled\n",
        );
        let plan = request.plan();
        assert_eq!(plan.action, ResourceAction::Noop);
        assert_eq!(
            plan.current,
            "inactive; enabled; skipped by its own condition (ExecCondition= command exited 1 to 254)"
        );
    }

    #[test]
    fn a_unit_that_failed_or_was_never_started_is_still_drift() {
        for output in [
            // never started: `ConditionResult` is `no` but was never checked
            "Result=success\nConditionResult=no\nConditionTimestampMonotonic=0\n\
             LoadState=loaded\nActiveState=inactive\nUnitFileState=enabled\n",
            // no timestamp property at all
            "Result=success\nConditionResult=no\nLoadState=loaded\n\
             ActiveState=inactive\nUnitFileState=enabled\n",
            // an unmet `Assert*=` fails the start after the conditions passed
            "Result=success\nConditionResult=yes\nConditionTimestampMonotonic=4826512\n\
             LoadState=loaded\nActiveState=inactive\nUnitFileState=enabled\n",
            // a crash
            "Result=exit-code\nConditionResult=yes\nConditionTimestampMonotonic=4826512\n\
             LoadState=loaded\nActiveState=failed\nUnitFileState=enabled\n",
            // an `ExecCondition=` skip, then a start that failed an `Assert*=`
            // (systemd 245 and 259 keep the earlier `Result`)
            "Result=exec-condition\nConditionResult=yes\nAssertResult=no\n\
             ConditionTimestampMonotonic=4826512\nLoadState=loaded\n\
             ActiveState=inactive\nUnitFileState=enabled\n",
            // only an inactive unit counts as skipped
            "Result=exec-condition\nConditionResult=no\nConditionTimestampMonotonic=4826512\n\
             LoadState=loaded\nActiveState=failed\nUnitFileState=enabled\n",
        ] {
            let request = running_example(output);
            let plan = request.plan();
            assert_eq!(plan.action, ResourceAction::Update, "{output}");
            assert!(!plan.current.contains("skipped"), "{output}");
            let action = request.action(ServiceChange::default()).unwrap().unwrap();
            assert_eq!(
                action.commands().last().unwrap(),
                &vec!["start".to_string(), "example.service".to_string()],
                "{output}"
            );
        }
    }

    #[test]
    fn a_skipped_unit_still_converges_what_it_can() {
        // the unit file state is still drift, though the skip is not
        let request = running_example(
            "Result=success\nConditionResult=no\nConditionTimestampMonotonic=4826512\n\
             LoadState=loaded\nActiveState=inactive\nUnitFileState=disabled\n\
             NeedDaemonReload=no\n",
        );
        assert_eq!(request.plan().action, ResourceAction::Update);
        // and enabling it starts it too: the `daemon-reload` that enabling
        // runs loads a unit nothing referenced afresh and forgets the skip, so
        // only starting it again (and skipping it again) lets it settle
        let action = request.action(ServiceChange::default()).unwrap().unwrap();
        assert_eq!(
            action.commands(),
            vec![
                vec!["unmask".to_string(), "example.service".to_string()],
                vec!["enable".to_string(), "example.service".to_string()],
                vec!["start".to_string(), "example.service".to_string()],
            ]
        );

        // a changed file the unit's condition may check gets it started again
        let request = running_example(
            "Result=success\nConditionResult=no\nConditionTimestampMonotonic=4826512\n\
             LoadState=loaded\nActiveState=inactive\nUnitFileState=enabled\n",
        );
        let change = notifications("/etc/example.conf").change_for(&request);
        assert_eq!(
            request.plan_with_change(change).action,
            ResourceAction::Update
        );
        let action = request.action(change).unwrap().unwrap();
        assert_eq!(
            action.commands().last().unwrap(),
            &vec!["start".to_string(), "example.service".to_string()]
        );
    }
}
