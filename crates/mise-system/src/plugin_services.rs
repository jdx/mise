//! `[bootstrap.services."plugin:service"]`: services whose manager is a plugin.
//!
//! A [`ServicePlugin`] only says what state its services are in, and starts or stops one. What
//! has to change, when, and whether to ask first is decided here and in `service_apply`, as for
//! systemd units and Windows services.
//!
//! A plugin may manage something that is switched off or out of reach. Its entries then have an
//! unknown state, which is never taken for stopped: they are left alone, the others are applied,
//! and the apply fails at the end.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Debug;
use std::sync::Arc;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use jdx_err::{Result, WrapErr, bail, err};

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourceOrigin, ResourcePlan};
use crate::restart_gate::RestartWhen;
use crate::service_apply;
use crate::services_common::{
    GatedServices, ServiceChangeAction, ServiceNotifications, ServiceState, ServiceTomlConfig,
    compose_declarations,
};

/// How long a service may take to be in its new state after the hook that started or stopped it
/// has returned.
const SETTLE: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_secs(10)
};
const SETTLE_POLL: Duration = if cfg!(test) {
    Duration::from_millis(1)
} else {
    Duration::from_millis(500)
};

/// What a plugin says about a service.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReportedState {
    Running,
    /// It runs, but not as it is installed now, with the reason if the plugin gives one.
    NeedsRestart(Option<String>),
    Stopped,
    Unknown(String),
}

/// The service manager of a plugin. Its calls block, and each ends within a time limit.
pub trait ServicePlugin: Debug + Send + Sync {
    /// The state of each of `services`. One that is left out has an unknown state.
    fn status(&self, services: &[String]) -> Result<HashMap<String, ReportedState>>;
    fn start(&self, service: &str) -> Result<()>;
    fn stop(&self, service: &str) -> Result<()>;
}

/// Why a plugin cannot be asked.
#[derive(Clone, Debug)]
pub struct Unavailable {
    pub reason: String,
    /// The plugin is for another OS. One config can hold the services of every platform, so this
    /// is not drift on this machine.
    pub other_platform: bool,
}

pub type LoadedPlugin = std::result::Result<Arc<dyn ServicePlugin>, Unavailable>;

#[derive(Clone, Debug)]
pub struct PluginServiceRequest {
    pub name: String,
    /// The plugin in its kebab-case spelling.
    plugin: String,
    service: String,
    state: ServiceState,
    /// Whether a change or a needed restart restarts it.
    restarts: bool,
    origin: Option<ResourceOrigin>,
    restart_when: Option<RestartWhen>,
    inspection: Option<Inspection>,
}

#[derive(Clone, Debug)]
enum Inspection {
    OtherPlatform(String),
    Unknown(String),
    Known {
        state: ReportedState,
        manager: Arc<dyn ServicePlugin>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Operation {
    Start,
    Stop,
    Restart,
}

impl Operation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }

    /// Whether it ends what the service does now, which a `restart_when` check holds back.
    fn interrupts(self) -> bool {
        matches!(self, Self::Stop | Self::Restart)
    }
}

/// The entries of `[bootstrap.services]` that name a plugin's service, validated but not
/// inspected.
pub fn requests_from_config(config: &Config) -> Result<Vec<PluginServiceRequest>> {
    let mut requests: Vec<PluginServiceRequest> = vec![];
    for (name, (config, origin)) in compose_declarations(config)? {
        if config.plugin_service(&name).is_none() {
            continue;
        }
        let request = PluginServiceRequest::from_toml(name, config, Some(origin))?;
        if let Some(other) = requests
            .iter()
            .find(|other| other.plugin == request.plugin && other.service == request.service)
        {
            bail!(
                "bootstrap services '{}' and '{}' both manage the same service; remove one",
                other.name,
                request.name
            );
        }
        requests.push(request);
    }
    Ok(requests)
}

/// Fails when `requests` holds anything and experimental features are off.
pub fn ensure_enabled(requests: &[PluginServiceRequest]) -> Result<()> {
    let Some(request) = requests.first() else {
        return Ok(());
    };
    mise_settings::Settings::get()
        .ensure_experimental(mise_config::experimental::SERVICE_PLUGINS.what)
        .wrap_err_with(|| {
            format!(
                "bootstrap service '{}' is service '{}' of plugin '{}'; for a service of this \
                 machine, set `scope = \"system\"`",
                request.name, request.service, request.plugin
            )
        })
}

/// The services that an earlier apply left a restart for.
pub fn pending_reload_services() -> BTreeSet<String> {
    crate::pending_reloads::recorded_services(&crate::pending_reloads::default_path())
}

/// Ask each plugin for the state of its services, all plugins at the same time, so that one that
/// waits for its device does not hold up the others.
pub async fn inspect_requests(requests: &mut [PluginServiceRequest]) {
    let mut by_plugin: IndexMap<String, Vec<String>> = IndexMap::new();
    for request in requests.iter() {
        by_plugin
            .entry(request.plugin.clone())
            .or_default()
            .push(request.service.clone());
    }
    if by_plugin.is_empty() {
        return;
    }
    let loaded = crate::host::service_plugins(by_plugin.keys().cloned().collect()).await;
    inspect_with(requests, &by_plugin, loaded);
}

fn inspect_with(
    requests: &mut [PluginServiceRequest],
    by_plugin: &IndexMap<String, Vec<String>>,
    loaded: Vec<LoadedPlugin>,
) {
    let found = std::thread::scope(|scope| {
        let asked = by_plugin
            .iter()
            .zip(loaded)
            .map(|((plugin, services), loaded)| {
                let asked = scope.spawn(move || match loaded {
                    Ok(manager) => look(&manager, services),
                    Err(unavailable) => {
                        let inspection = if unavailable.other_platform {
                            Inspection::OtherPlatform(unavailable.reason)
                        } else {
                            Inspection::Unknown(unavailable.reason)
                        };
                        services.iter().map(|_| inspection.clone()).collect()
                    }
                });
                (plugin, services, asked)
            })
            .collect::<Vec<_>>();
        let mut found = HashMap::new();
        for (plugin, services, asked) in asked {
            let inspections = asked
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            for (service, inspection) in services.iter().zip(inspections) {
                found.insert((plugin.clone(), service.clone()), inspection);
            }
        }
        found
    });
    for request in requests {
        request.inspection = found
            .get(&(request.plugin.clone(), request.service.clone()))
            .cloned();
    }
}

/// The state of each of `services`, in their order.
fn look(manager: &Arc<dyn ServicePlugin>, services: &[String]) -> Vec<Inspection> {
    let mut states = match manager.status(services) {
        Ok(states) => states,
        Err(err) => {
            let inspection = Inspection::Unknown(format!("{err:#}"));
            return services.iter().map(|_| inspection.clone()).collect();
        }
    };
    services
        .iter()
        .map(|service| match states.remove(service) {
            Some(ReportedState::Unknown(reason)) => Inspection::Unknown(reason),
            Some(state) => Inspection::Known {
                state,
                manager: manager.clone(),
            },
            None => Inspection::Unknown("the plugin did not report it".to_string()),
        })
        .collect()
}

/// The entries that `pending` holds a restart for, or that a change of the files notifies.
pub fn select_notified(
    mut requests: Vec<PluginServiceRequest>,
    notifications: &ServiceNotifications,
) -> Vec<PluginServiceRequest> {
    let pending = pending_reload_services();
    requests.retain(|request| {
        pending.contains(&request.name) || notifications.sources.contains_key(&request.name)
    });
    requests
}

impl PluginServiceRequest {
    fn from_toml(
        name: String,
        config: ServiceTomlConfig,
        origin: Option<ResourceOrigin>,
    ) -> Result<Self> {
        let Some(target) = config.plugin_service(&name) else {
            bail!("bootstrap service '{name}' does not name a plugin's service");
        };
        let (plugin, service) = (
            crate::plugin_identity(target.plugin),
            target.service.to_string(),
        );
        if service.chars().any(char::is_control) {
            bail!("invalid bootstrap service name {name:?}");
        }
        let mut unsupported = config.user_only_fields();
        unsupported.extend(
            [
                (config.enabled.is_some(), "enabled"),
                (config.masked, "masked"),
                (!config.requires_paths.is_empty(), "requires_paths"),
                (
                    config.state == ServiceState::Unchanged,
                    "state = \"unchanged\"",
                ),
                (
                    config.on_change == ServiceChangeAction::Reload,
                    "on_change = \"reload\"",
                ),
            ]
            .into_iter()
            .filter_map(|(is_set, field)| is_set.then_some(field)),
        );
        if !unsupported.is_empty() {
            bail!(
                "bootstrap service '{name}' sets {}, which a plugin's service does not support; \
                 it is service '{service}' of plugin '{plugin}' because of the colon in its name, \
                 so if it is a service of this machine instead, set `scope = \"system\"` or write \
                 a systemd unit's full name, such as '{name}.service'",
                unsupported.join(", ")
            );
        }
        let restart_when =
            RestartWhen::from_toml(&format!("bootstrap service '{name}'"), config.restart_when)?;
        Ok(Self {
            name,
            plugin,
            service,
            state: config.state,
            restarts: config.on_change != ServiceChangeAction::None,
            origin,
            restart_when,
            inspection: None,
        })
    }

    /// What brings the service from `state` to its declared state, and makes it notice a change.
    fn operation(&self, state: &ReportedState, notified: bool) -> Option<Operation> {
        let wants_running = self.state == ServiceState::Running;
        match state {
            ReportedState::Unknown(_) => None,
            ReportedState::Stopped => wants_running.then_some(Operation::Start),
            _ if !wants_running => Some(Operation::Stop),
            ReportedState::NeedsRestart(_) => self.restarts.then_some(Operation::Restart),
            ReportedState::Running => (notified && self.restarts).then_some(Operation::Restart),
        }
    }

    fn plan(&self, notified: bool) -> ResourcePlan {
        let (current, action) = match &self.inspection {
            None => ("not inspected".to_string(), ResourceAction::Unknown),
            Some(Inspection::OtherPlatform(reason)) => {
                (format!("skipped ({reason})"), ResourceAction::Noop)
            }
            Some(Inspection::Unknown(reason)) => {
                (format!("unknown: {reason}"), ResourceAction::Unknown)
            }
            Some(Inspection::Known { state, .. }) => (
                describe(state),
                if self.operation(state, notified).is_some() {
                    ResourceAction::Update
                } else {
                    ResourceAction::Noop
                },
            ),
        };
        let mut desired = format!(
            "{}; on change {}",
            self.state.as_str(),
            if self.restarts { "restart" } else { "none" }
        );
        if let Some(Inspection::Known { state, .. }) = &self.inspection
            && let Some(operation) = self.operation(state, notified)
            && operation.interrupts()
            && let Some(check) = &self.restart_when
        {
            desired.push_str(&format!("; a restart waits {}", check.describe()));
        }
        let plan = ResourcePlan::new(
            ResourceId::new("service", &self.name),
            current,
            desired,
            action,
        );
        match &self.origin {
            Some(origin) => plan.with_origin(origin.clone()),
            None => plan,
        }
    }
}

fn describe(state: &ReportedState) -> String {
    match state {
        ReportedState::Running => "running".to_string(),
        ReportedState::NeedsRestart(None) => "running; needs a restart".to_string(),
        ReportedState::NeedsRestart(Some(reason)) => {
            format!("running; needs a restart: {reason}")
        }
        ReportedState::Stopped => "stopped".to_string(),
        ReportedState::Unknown(reason) => format!("unknown: {reason}"),
    }
}

pub fn plans_with_notifications(
    requests: &[PluginServiceRequest],
    notifications: &ServiceNotifications,
) -> Vec<ResourcePlan> {
    if requests.is_empty() {
        return vec![];
    }
    let notifications = crate::pending_reloads::with_recorded(
        &crate::pending_reloads::default_path(),
        notifications,
    );
    requests
        .iter()
        .map(|request| request.plan(notifications.sources.contains_key(&request.name)))
        .collect()
}

struct ServiceAction {
    request: PluginServiceRequest,
    manager: Arc<dyn ServicePlugin>,
    unit: String,
    notified: bool,
    /// Whether it waits for the entry's `restart_when` check, or runs without one on purpose.
    may_interrupt: bool,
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

/// Apply the inspected `requests`. One whose state is unknown is left as it is, and makes the
/// result an error once the others are applied. Its pending restart is kept for a later run.
pub fn apply(
    requests: &[PluginServiceRequest],
    notifications: &ServiceNotifications,
    dry_run: bool,
    yes: bool,
) -> Result<GatedServices> {
    if requests.is_empty() {
        return Ok(GatedServices::default());
    }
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
    let mut unknown = vec![];
    for request in requests {
        let notified = all.sources.contains_key(&request.name);
        let (state, manager) = match &request.inspection {
            Some(Inspection::Known { state, manager }) => (state, manager),
            Some(Inspection::OtherPlatform(reason)) => {
                debug!("services: skipping {}: {reason}", request.name);
                configured.push(request.name.clone());
                continue;
            }
            Some(Inspection::Unknown(reason)) => {
                warn!(
                    "services: {}{}: its state is unknown: {reason}",
                    if dry_run { "would leave " } else { "leaving " },
                    request.name
                );
                unknown.push(request.name.as_str());
                continue;
            }
            None => bail!("bootstrap service '{}' was not inspected", request.name),
        };
        configured.push(request.name.clone());
        let Some(operation) = request.operation(state, notified) else {
            if let (ReportedState::NeedsRestart(_), false) = (state, request.restarts) {
                info!("services: {}: {}", request.name, describe(state));
            }
            continue;
        };
        let check = request
            .restart_when
            .as_ref()
            .filter(|_| operation.interrupts());
        let action = ServiceAction {
            unit: format!("{}:{}", request.plugin, request.service),
            manager: manager.clone(),
            // A service that the change starts anyway has noticed the files then.
            notified: notified && request.state == ServiceState::Running && request.restarts,
            may_interrupt: check.is_some() || request.restart_when.is_none(),
            request: request.clone(),
        };
        if let Some(check) = check {
            service_apply::add_gate(&mut gates, &action, &request.name, check)?;
        }
        if dry_run {
            if let Some(check) = check {
                miseprintln!(
                    "wait {} before restarting {}",
                    check.describe(),
                    request.name
                );
            }
            let why = match state {
                ReportedState::NeedsRestart(Some(reason)) => format!(" ({reason})"),
                _ => String::new(),
            };
            miseprintln!("would {} service {}{why}", operation.as_str(), request.name);
        }
        actions.push(action);
    }
    if dry_run {
        if actions.is_empty() && unknown.is_empty() {
            info!("services: already converged");
        }
        return Ok(GatedServices::default());
    }
    // `run` says that everything is converged when there is nothing to do
    let applied = if configured.is_empty() {
        Ok(GatedServices::default())
    } else {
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
    };
    if unknown.is_empty() {
        return applied;
    }
    let unknown = format!(
        "services: the state of {} is unknown, so {} not changed",
        unknown.join(", "),
        if unknown.len() == 1 {
            "it was"
        } else {
            "they were"
        }
    );
    // the services that wait for a check are still applied before this is reported
    match applied {
        Ok(gated) => Ok(GatedServices {
            wait: Some(Box::new(move || gated.wait_after(Err(err!(unknown))))),
        }),
        Err(err) => Err(err!("{err:#}\n{unknown}")),
    }
}

/// Make the changes, each as far as it is still needed. A failure does not hold up the others.
fn apply_now(actions: Vec<ServiceAction>) -> Result<()> {
    let mut result = Ok(());
    for action in actions {
        if let Err(error) = action.converge() {
            if result.is_ok() {
                result = Err(error);
            } else {
                warn!("services: {error:#}");
            }
        }
    }
    result
}

impl ServiceAction {
    fn state(&self) -> ReportedState {
        let services = std::slice::from_ref(&self.request.service);
        match look(&self.manager, services).pop() {
            Some(Inspection::Known { state, .. }) => state,
            Some(Inspection::Unknown(reason) | Inspection::OtherPlatform(reason)) => {
                ReportedState::Unknown(reason)
            }
            None => ReportedState::Unknown("the plugin did not report it".to_string()),
        }
    }

    /// Make the change, from the state that the service is in now.
    fn converge(&self) -> Result<()> {
        let name = &self.request.name;
        let now = self.state();
        if let ReportedState::Unknown(reason) = &now {
            bail!("not changing service {name}: its state is unknown: {reason}");
        }
        let Some(operation) = self.request.operation(&now, self.notified) else {
            return Ok(());
        };
        // It was started after the plan was made, which now would interrupt it.
        if operation.interrupts() && !self.may_interrupt && !crate::restart_gate::forced() {
            bail!(
                "not changing service {name}: it would now interrupt it, and its restart_when \
                 check has not run; apply again"
            );
        }
        info!("services: {} {name}", operation.as_str());
        let start = || {
            self.manager
                .start(&self.request.service)
                .wrap_err_with(|| format!("failed to start service {name}"))
        };
        if operation.interrupts() {
            self.manager
                .stop(&self.request.service)
                .wrap_err_with(|| format!("failed to stop service {name}"))?;
            self.expect(false)?;
        }
        match operation {
            Operation::Stop => return Ok(()),
            Operation::Start => start()?,
            Operation::Restart => {
                start().wrap_err_with(|| format!("service {name} was stopped for a restart"))?;
            }
        }
        if let state @ ReportedState::NeedsRestart(_) = self.expect(true)? {
            warn!(
                "services: {name} was {}ed, but its plugin reports: {}",
                operation.as_str(),
                describe(&state)
            );
        }
        Ok(())
    }

    /// Check that a hook did what it was called for, and return the state the service is in now.
    fn expect(&self, running: bool) -> Result<ReportedState> {
        let end = Instant::now() + SETTLE;
        loop {
            let state = self.state();
            let is_expected = match &state {
                ReportedState::Unknown(_) => false,
                ReportedState::Stopped => !running,
                ReportedState::Running | ReportedState::NeedsRestart(_) => running,
            };
            if is_expected {
                return Ok(state);
            }
            if Instant::now() >= end {
                bail!(
                    "the plugin {} service {}, which is now {}",
                    if running { "started" } else { "stopped" },
                    self.request.name,
                    describe(&state)
                );
            }
            std::thread::sleep(SETTLE_POLL);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;

    use super::*;
    use crate::pending_reloads::TEST_PATH;

    /// A service manager whose services are in memory.
    #[derive(Debug, Default)]
    struct Fake {
        states: Mutex<HashMap<String, ReportedState>>,
        calls: Mutex<Vec<String>>,
        unreachable: bool,
        /// Its hooks return without doing anything.
        idle: bool,
        fails: Option<&'static str>,
    }

    impl Fake {
        fn new(states: &[(&str, ReportedState)]) -> Self {
            Self {
                states: Mutex::new(
                    states
                        .iter()
                        .map(|(name, state)| (name.to_string(), state.clone()))
                        .collect(),
                ),
                ..Default::default()
            }
        }

        fn act(&self, hook: &str, service: &str, state: ReportedState) -> Result<()> {
            let call = format!("{hook} {service}");
            self.calls.lock().unwrap().push(call.clone());
            if self.fails == Some(call.as_str()) {
                bail!("{call} failed");
            }
            if !self.idle {
                self.states
                    .lock()
                    .unwrap()
                    .insert(service.to_string(), state);
            }
            Ok(())
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn set(&self, service: &str, state: ReportedState) {
            self.states
                .lock()
                .unwrap()
                .insert(service.to_string(), state);
        }
    }

    impl ServicePlugin for Fake {
        fn status(&self, services: &[String]) -> Result<HashMap<String, ReportedState>> {
            if self.unreachable {
                bail!("no route to host");
            }
            let states = self.states.lock().unwrap();
            Ok(services
                .iter()
                .filter_map(|name| Some((name.clone(), states.get(name)?.clone())))
                .collect())
        }

        fn start(&self, service: &str) -> Result<()> {
            self.act("start", service, ReportedState::Running)
        }

        fn stop(&self, service: &str) -> Result<()> {
            self.act("stop", service, ReportedState::Stopped)
        }
    }

    fn request(name: &str, toml: &str) -> Result<PluginServiceRequest> {
        PluginServiceRequest::from_toml(name.to_string(), toml::from_str(toml).unwrap(), None)
    }

    fn inspected(entries: &[(&str, &str)], fake: &Arc<Fake>) -> Vec<PluginServiceRequest> {
        let mut requests = entries
            .iter()
            .map(|(name, toml)| request(name, toml).unwrap())
            .collect::<Vec<_>>();
        inspect(&mut requests, &[("ps5", Ok(fake.clone()))]);
        requests
    }

    fn inspect(
        requests: &mut [PluginServiceRequest],
        plugins: &[(&str, std::result::Result<Arc<Fake>, Unavailable>)],
    ) {
        let mut by_plugin: IndexMap<String, Vec<String>> = IndexMap::new();
        for request in requests.iter() {
            by_plugin
                .entry(request.plugin.clone())
                .or_default()
                .push(request.service.clone());
        }
        let loaded = by_plugin
            .keys()
            .map(|plugin| {
                let (_, loaded) = plugins.iter().find(|(name, _)| name == plugin).unwrap();
                loaded.clone().map(|fake| fake as Arc<dyn ServicePlugin>)
            })
            .collect();
        inspect_with(requests, &by_plugin, loaded);
    }

    fn with_record(test: impl FnOnce(&Path)) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        TEST_PATH.set(Some(path.clone()));
        test(&path);
        TEST_PATH.set(None);
    }

    fn notify(service: &str) -> ServiceNotifications {
        let mut notifications = ServiceNotifications::default();
        notifications.notify_file(Path::new("/etc/app.conf"), &[service.to_string()]);
        notifications
    }

    fn run(requests: &[PluginServiceRequest], notifications: &ServiceNotifications) -> Result<()> {
        apply(requests, notifications, false, true)?.wait()
    }

    #[test]
    fn starts_stops_and_restarts_what_differs() {
        with_record(|_| {
            use ReportedState::*;
            let fake = Arc::new(Fake::new(&[
                ("new", Stopped),
                ("old", Running),
                ("upgraded", NeedsRestart(Some("v2 is installed".into()))),
                ("same", Running),
                ("off", Stopped),
                ("kept", NeedsRestart(None)),
            ]));
            let requests = inspected(
                &[
                    ("ps5:new", ""),
                    ("ps5:old", "state = \"stopped\""),
                    ("ps5:upgraded", ""),
                    ("ps5:same", ""),
                    ("ps5:off", "state = \"stopped\""),
                    ("ps5:kept", "on_change = \"none\""),
                ],
                &fake,
            );
            let plans = plans_with_notifications(&requests, &Default::default());
            let actions = plans.iter().map(|plan| plan.action).collect::<Vec<_>>();
            use ResourceAction::{Noop, Update};
            assert_eq!(actions, [Update, Update, Update, Noop, Noop, Noop]);
            assert_eq!(
                plans[2].current,
                "running; needs a restart: v2 is installed"
            );
            apply(&requests, &Default::default(), true, true)
                .unwrap()
                .wait()
                .unwrap();
            assert!(fake.calls().is_empty(), "a dry run calls no hook");
            run(&requests, &Default::default()).unwrap();
            assert_eq!(
                fake.calls(),
                ["start new", "stop old", "stop upgraded", "start upgraded"]
            );
        });
    }

    #[test]
    fn a_notification_restarts_and_stays_recorded_until_it_does() {
        with_record(|path| {
            let recorded = || crate::pending_reloads::recorded_services(path);
            let states = [("web", ReportedState::Running)];
            let mut fake = Fake::new(&states);
            fake.fails = Some("start web");
            let fake = Arc::new(fake);
            let requests = inspected(&[("ps5:web", "")], &fake);
            let err = run(&requests, &notify("ps5:web")).unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains("was stopped for a restart"), "{err}");
            assert_eq!(recorded().len(), 1);

            let fake = Arc::new(Fake::new(&states));
            let requests = inspected(&[("ps5:web", "")], &fake);
            run(&requests, &Default::default()).unwrap();
            assert_eq!(fake.calls(), ["stop web", "start web"]);
            assert!(recorded().is_empty());
        });
    }

    #[test]
    fn an_unknown_state_changes_nothing_and_holds_up_no_other() {
        with_record(|path| {
            let here = Arc::new(Fake::new(&[
                ("a", ReportedState::Stopped),
                ("b", ReportedState::Unknown("busy".into())),
            ]));
            let away = Arc::new(Fake {
                unreachable: true,
                ..Default::default()
            });
            let names = [
                "ps5:a",
                "ps5:b",
                "ps5:unreported",
                "nas:c",
                "gone:d",
                "mac:e",
            ];
            let mut requests = names.map(|name| request(name, "").unwrap());
            let unavailable = |reason: &str, other_platform| {
                Err(Unavailable {
                    reason: reason.into(),
                    other_platform,
                })
            };
            inspect(
                &mut requests,
                &[
                    ("ps5", Ok(here.clone())),
                    ("nas", Ok(away.clone())),
                    ("gone", unavailable("not installed", false)),
                    ("mac", unavailable("not available on linux", true)),
                ],
            );
            let plans = plans_with_notifications(&requests, &Default::default());
            let unknown = plans
                .iter()
                .map(|plan| plan.action == ResourceAction::Unknown)
                .collect::<Vec<_>>();
            assert_eq!(unknown, [false, true, true, true, true, false]);
            assert_eq!(plans[3].current, "unknown: no route to host");
            assert_eq!(plans[5].current, "skipped (not available on linux)");

            let mut notifications = notify("ps5:b");
            notifications.extend(notify("nas:c"));
            drop(crate::pending_reloads::record(path, &notifications));
            let err = run(&requests, &notifications).unwrap_err().to_string();
            assert!(
                err.contains("ps5:b, ps5:unreported, nas:c, gone:d is unknown"),
                "{err}"
            );
            assert_eq!(here.calls(), ["start a"]);
            assert!(away.calls().is_empty());
            // their restarts are made once they can be reached
            assert_eq!(crate::pending_reloads::recorded_services(path).len(), 2);
        });
    }

    #[test]
    fn a_hook_that_does_nothing_is_an_error() {
        with_record(|_| {
            for (state, toml, calls) in [
                (ReportedState::Stopped, "", vec!["start web"]),
                (
                    ReportedState::Running,
                    "state = \"stopped\"",
                    vec!["stop web"],
                ),
                // it is not started while it still runs
                (ReportedState::NeedsRestart(None), "", vec!["stop web"]),
            ] {
                let mut fake = Fake::new(&[("web", state)]);
                fake.idle = true;
                let fake = Arc::new(fake);
                let requests = inspected(&[("ps5:web", toml)], &fake);
                assert!(run(&requests, &Default::default()).is_err());
                assert_eq!(fake.calls(), calls);
            }
        });
    }

    #[test]
    fn one_failure_does_not_hold_up_the_other_services() {
        with_record(|_| {
            let mut fake =
                Fake::new(&[("a", ReportedState::Stopped), ("b", ReportedState::Stopped)]);
            fake.fails = Some("start a");
            let fake = Arc::new(fake);
            let requests = inspected(&[("ps5:a", ""), ("ps5:b", "")], &fake);
            assert!(run(&requests, &Default::default()).is_err());
            assert_eq!(fake.calls(), ["start a", "start b"]);
        });
    }

    #[test]
    fn a_service_that_changed_since_the_plan_is_looked_at_again() {
        with_record(|_| {
            let gate = "restart_when = { run = \"exit 1\" }";
            // started meanwhile: nothing is left to do
            let fake = Arc::new(Fake::new(&[("web", ReportedState::Stopped)]));
            let requests = inspected(&[("ps5:web", gate)], &fake);
            fake.set("web", ReportedState::Running);
            run(&requests, &Default::default()).unwrap();
            assert!(fake.calls().is_empty());
            // started and already outdated: its check has not run
            let requests = {
                fake.set("web", ReportedState::Stopped);
                inspected(&[("ps5:web", gate)], &fake)
            };
            fake.set("web", ReportedState::NeedsRestart(None));
            let err = run(&requests, &Default::default()).unwrap_err();
            assert!(err.to_string().contains("apply again"), "{err:#}");
            // out of reach meanwhile
            let requests = {
                fake.set("web", ReportedState::Stopped);
                inspected(&[("ps5:web", "")], &fake)
            };
            fake.set("web", ReportedState::Unknown("offline".into()));
            let err = run(&requests, &Default::default()).unwrap_err();
            assert!(err.to_string().contains("offline"), "{err:#}");
            assert!(fake.calls().is_empty());
        });
    }

    #[test]
    fn keys_a_plugin_cannot_honor_are_refused() {
        for (toml, field) in [
            ("enabled = true", "enabled"),
            ("enabled = false", "enabled"),
            ("masked = true", "masked"),
            ("requires_paths = [\"/x\"]", "requires_paths"),
            ("command = \"x\"", "command"),
            ("state = \"absent\"", "state = \"absent\""),
            ("state = \"unchanged\"", "state = \"unchanged\""),
            ("on_change = \"reload\"", "on_change = \"reload\""),
        ] {
            let err = request("ps5:web", toml).unwrap_err().to_string();
            assert!(err.contains(&format!("sets {field}, which")), "{err}");
            assert!(err.contains("scope = \"system\""), "{err}");
        }
        for toml in ["", "on_change = \"restart\"", "masked = false"] {
            request("ps5:web", toml).unwrap();
        }
    }

    #[test]
    fn plugin_entries_are_split_from_the_machines_services() {
        let requests = |body: &str| {
            let config = crate::test_host::config_with_file(Path::new("/c/mise.toml"), body);
            requests_from_config(&*config)
        };
        let found = requests(
            r#"
            [bootstrap.services]
            "ps5_apps:websrv" = {}
            "nas:web:1" = { state = "stopped" }
            "nas:left-out" = { skip = true }
            "foo:bar.service" = {}
            "foo:bar" = { scope = "system" }
            nginx = {}
            "#,
        )
        .unwrap();
        let found = found
            .iter()
            .map(|request| (request.plugin.as_str(), request.service.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(found, [("ps5-apps", "websrv"), ("nas", "web:1")]);
        let err = requests(
            r#"
            [bootstrap.services]
            "ps5_apps:websrv" = {}
            "ps5-apps:websrv" = {}
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("same service"), "{err:#}");
    }
}
