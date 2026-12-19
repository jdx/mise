use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use eyre::{Context, Result, bail, eyre};
use indexmap::IndexMap;
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourcePlan};
pub use mise_config::firewall::{
    FirewallAction, FirewallBackend, FirewallDirection, FirewallPolicy, FirewallPortToml,
    FirewallProtocol, FirewallRuleState, FirewallRuleTomlConfig, FirewallState, FirewallTomlConfig,
};

const STATE_PATH: &str = "/var/lib/mise/bootstrap/firewall.json";
const NFT_TABLE: &str = "mise_bootstrap";
const NFT_STATELESS_LIST_ARGS: [&str; 5] = ["--stateless", "list", "table", "inet", NFT_TABLE];
const NFT_RULES_PATH: &str = "/etc/mise/bootstrap/firewall.nft";
const NFT_UNIT_PATH: &str = "/etc/systemd/system/mise-bootstrap-firewall.service";
const FIREWALLD_INCOMING: &str = "mise-bootstrap-in";
const FIREWALLD_OUTGOING: &str = "mise-bootstrap-out";
const UFW_TRANSITION_PREFIX: &str = "mise-transition:";
const UFW_RESET_ARGS: [&str; 2] = ["--force", "reset"];
const FIREWALLD_POLICY_DIR: &str = "/etc/firewalld/policies";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct FirewallPort {
    start: u16,
    end: u16,
}

impl FirewallPort {
    fn from_toml(value: FirewallPortToml) -> Result<Self> {
        let (start, end) = match value {
            FirewallPortToml::Single(port) => (port, port),
            FirewallPortToml::Range(range) => {
                let Some((start, end)) = range.split_once(['-', ':']) else {
                    bail!("firewall port '{range}' must be a number or inclusive range")
                };
                (start.parse()?, end.parse()?)
            }
        };
        if start == 0 || end == 0 || start > end {
            bail!("firewall port range {start}-{end} is invalid");
        }
        Ok(Self { start, end })
    }

    fn contains(self, port: u16) -> bool {
        self.start <= port && port <= self.end
    }

    fn render(self, separator: char) -> String {
        if self.start == self.end {
            self.start.to_string()
        } else {
            format!("{}{separator}{}", self.start, self.end)
        }
    }
}

fn default_incoming() -> FirewallPolicy {
    FirewallPolicy::Deny
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct FirewallRule {
    name: String,
    state: FirewallRuleState,
    direction: FirewallDirection,
    action: FirewallAction,
    port: Option<FirewallPort>,
    protocol: Option<FirewallProtocol>,
    source: Option<IpNet>,
    destination: Option<IpNet>,
    interface: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FirewallRequest {
    backend: FirewallBackend,
    state: FirewallState,
    default_incoming: FirewallPolicy,
    default_outgoing: FirewallPolicy,
    exclusive: bool,
    allow_lockout: bool,
    rules: Vec<FirewallRule>,
    ssh_connection: Option<SshConnection>,
    #[serde(skip)]
    inspection: Option<FirewallInspection>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SshConnection {
    peer: IpAddr,
    server: IpAddr,
    server_port: u16,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct FirewallInspection {
    backend: Option<FirewallBackend>,
    managed: bool,
    exact: bool,
    active: bool,
    reason: Option<String>,
    current_rules: Option<Vec<FirewallRule>>,
    /// The commands a dry run previews, computed by the elevated inspection
    /// because they depend on the root-only state file.
    #[serde(default)]
    preview: Option<Vec<Vec<String>>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct FirewallStateFile {
    backend: FirewallBackend,
    digest: String,
    #[serde(default)]
    live_fingerprint: Option<String>,
    request: FirewallRequest,
}

pub fn prepare_request_from_config(config: &Config) -> Result<Option<FirewallRequest>> {
    if config.config_files().values().any(|cf| {
        cf.bootstrap_config()
            .is_some_and(|bootstrap| bootstrap.macos.firewall.is_some())
    }) {
        warn_once!("ignoring [bootstrap.macos.firewall] on non-macOS host");
    }
    let mut merged = None;
    // config_files is ordered local -> global; merge global -> local so a
    // more local scalar or same-named rule overrides its inherited value.
    for cf in config.config_files().values().rev() {
        if let Some(bootstrap) = cf.bootstrap_config()
            && let Some(firewall) = bootstrap.linux.firewall
        {
            merged = Some(merge_toml_config(merged.unwrap_or_default(), firewall)?);
        }
    }
    merged.map(FirewallRequest::from_toml).transpose()
}

fn merge_toml_config(
    mut inherited: FirewallTomlConfig,
    local: FirewallTomlConfig,
) -> Result<FirewallTomlConfig> {
    let mut local_names = HashSet::new();
    for rule in &local.rules {
        if !local_names.insert(&rule.name) {
            bail!("firewall rule '{}' is declared more than once", rule.name);
        }
    }
    if local.backend.is_some() {
        inherited.backend = local.backend;
    }
    if local.state.is_some() {
        inherited.state = local.state;
    }
    if local.default_incoming.is_some() {
        inherited.default_incoming = local.default_incoming;
    }
    if local.default_outgoing.is_some() {
        inherited.default_outgoing = local.default_outgoing;
    }
    if local.exclusive.is_some() {
        inherited.exclusive = local.exclusive;
    }
    if local.allow_lockout.is_some() {
        inherited.allow_lockout = local.allow_lockout;
    }
    for rule in local.rules {
        match inherited
            .rules
            .iter()
            .position(|inherited| inherited.name == rule.name)
        {
            Some(index) => inherited.rules[index] = rule,
            None => inherited.rules.push(rule),
        }
    }
    Ok(inherited)
}

pub fn request_from_config(config: &Config) -> Result<Option<FirewallRequest>> {
    let Some(mut request) = prepare_request_from_config(config)? else {
        return Ok(None);
    };
    inspect_request(&mut request)?;
    Ok(Some(request))
}

pub fn status_request_from_config(config: &Config) -> Result<Option<FirewallRequest>> {
    request_from_config(config)
}

/// Refuse a declaration that could lock out the SSH session running mise.
pub fn validate_request(request: &FirewallRequest) -> Result<()> {
    request.validate_safety()
}

pub fn inspect_request(request: &mut FirewallRequest) -> Result<()> {
    // A lockout-prone declaration is reported as unknown so read-only
    // commands still work; it is never inspected with elevation, and apply
    // refuses it.
    if let Err(error) = request.validate_safety() {
        request.inspection = Some(FirewallInspection {
            backend: None,
            managed: false,
            exact: false,
            active: false,
            reason: Some(error.to_string()),
            current_rules: None,
            preview: None,
        });
        return Ok(());
    }
    if crate::sudo::inspection_needs_prompt() {
        request.inspection = Some(FirewallInspection {
            backend: None,
            managed: false,
            exact: false,
            active: false,
            reason: Some("needs sudo".to_string()),
            current_rules: None,
            preview: None,
        });
        return Ok(());
    }
    let input = serde_json::to_vec(request)?;
    let executable = std::env::current_exe()?.to_string_lossy().to_string();
    let output = match crate::sudo::run_with_input_output(
        &executable,
        &[
            "--no-config".to_string(),
            "--no-env".to_string(),
            "--no-hooks".to_string(),
            "bootstrap".to_string(),
            "__inspect-firewall-plan".to_string(),
        ],
        &input,
    ) {
        Ok(output) => output,
        // `sudo -n` refused the helper even though `sudo -n true` worked
        Err(error) if error.is::<crate::sudo::PasswordRequired>() => {
            request.inspection = Some(FirewallInspection {
                backend: None,
                managed: false,
                exact: false,
                active: false,
                reason: Some("needs sudo".to_string()),
                current_rules: None,
                preview: None,
            });
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    request.inspection = Some(serde_json::from_slice(&output)?);
    Ok(())
}

impl FirewallRequest {
    pub fn policy_id(&self) -> ResourceId {
        ResourceId::new("firewall", "linux")
    }

    fn from_toml(config: FirewallTomlConfig) -> Result<Self> {
        let mut rules = vec![];
        let mut names = HashSet::new();
        for rule in config.rules {
            let name = rule.name;
            validate_name(&name)?;
            if !names.insert(name.clone()) {
                bail!("firewall rule '{name}' is declared more than once");
            }
            let interface = rule
                .interface
                .map(|interface| validate_interface(interface.trim()))
                .transpose()?;
            let source = rule
                .source
                .map(|source| source.parse::<IpNet>())
                .transpose()
                .wrap_err_with(|| format!("firewall rule '{name}' has an invalid source"))?;
            let destination = rule
                .destination
                .map(|destination| destination.parse::<IpNet>())
                .transpose()
                .wrap_err_with(|| format!("firewall rule '{name}' has an invalid destination"))?;
            if source.is_some_and(|source| {
                destination.is_some_and(|destination| {
                    source.addr().is_ipv4() != destination.addr().is_ipv4()
                })
            }) {
                bail!("firewall rule '{name}' mixes IPv4 and IPv6 source/destination networks");
            }
            let port = rule.port.map(FirewallPort::from_toml).transpose()?;
            if port.is_some() && rule.protocol.is_none() {
                bail!("firewall rule '{name}' sets port without protocol");
            }
            rules.push(FirewallRule {
                name,
                state: rule.state,
                direction: rule.direction,
                action: rule.action,
                port,
                protocol: rule.protocol,
                source,
                destination,
                interface,
            });
        }
        let ssh_connection = std::env::var("SSH_CONNECTION")
            .ok()
            .map(|value| parse_ssh_connection(&value))
            .transpose()?;
        Ok(Self {
            backend: config.backend.unwrap_or_default(),
            state: config.state.unwrap_or_default(),
            default_incoming: config.default_incoming.unwrap_or_else(default_incoming),
            default_outgoing: config.default_outgoing.unwrap_or_default(),
            exclusive: config.exclusive.unwrap_or_default(),
            allow_lockout: config.allow_lockout.unwrap_or_default(),
            rules,
            ssh_connection,
            inspection: None,
        })
    }

    fn validate_safety(&self) -> Result<()> {
        self.validate_safety_with_rules(
            &self.rules,
            (self.backend != FirewallBackend::Auto).then_some(self.backend),
            ssh_ancestor_present(),
        )
    }

    fn validate_safety_with_rules(
        &self,
        rules: &[FirewallRule],
        backend: Option<FirewallBackend>,
        ssh_ancestor: Option<bool>,
    ) -> Result<()> {
        if self.state != FirewallState::Enabled
            || self.default_incoming == FirewallPolicy::Allow
            || self.allow_lockout
        {
            return Ok(());
        }
        let Some(connection) = &self.ssh_connection else {
            return match ssh_ancestor {
                Some(false) => Ok(()),
                Some(true) => bail!(
                    "refusing firewall default incoming {} from an SSH-derived process without SSH_CONNECTION: mise cannot verify that remote access will survive; preserve SSH_CONNECTION or set allow_lockout = true",
                    self.default_incoming.ufw()
                ),
                None => bail!(
                    "refusing firewall default incoming {} without SSH_CONNECTION because process ancestry could not be inspected; set allow_lockout = true to acknowledge the lockout risk",
                    self.default_incoming.ufw()
                ),
            };
        };
        let mut covered = false;
        for rule in rules
            .iter()
            .filter(|rule| rule.matches_connection(connection))
        {
            if !rule.action.preserves_access() {
                match backend {
                    Some(FirewallBackend::Nftables | FirewallBackend::Ufw) if !covered => bail!(
                        "refusing firewall default incoming {} over SSH: blocking rule '{}' precedes a proven allow for peer {} on server port {}; reorder or narrow the rule, or set allow_lockout = true",
                        self.default_incoming.ufw(),
                        rule.name,
                        connection.peer,
                        connection.server_port
                    ),
                    Some(FirewallBackend::Firewalld) => bail!(
                        "refusing firewall default incoming {} over SSH: blocking rule '{}' also covers peer {} on server port {}, and firewalld cannot guarantee the allow wins; narrow the rule or set allow_lockout = true",
                        self.default_incoming.ufw(),
                        rule.name,
                        connection.peer,
                        connection.server_port
                    ),
                    // An automatic backend is validated again after it is
                    // resolved.
                    _ => {}
                }
                continue;
            }
            // SSH_CONNECTION does not identify the ingress interface. An
            // interface-constrained allow cannot prove that it preserves this
            // session, so keep looking for an unrestricted covering allow.
            if rule.interface.is_none() {
                covered = true;
                if matches!(
                    backend,
                    Some(FirewallBackend::Nftables | FirewallBackend::Ufw)
                ) {
                    break;
                }
            }
        }
        if !covered {
            bail!(
                "refusing firewall default incoming {} over SSH: no incoming TCP allow rule covers peer {} on server port {} with an unrestricted interface; add a covering rule or set allow_lockout = true",
                self.default_incoming.ufw(),
                connection.peer,
                connection.server_port
            );
        }
        Ok(())
    }

    pub fn plans(&self) -> Vec<ResourcePlan> {
        let inspection = self.inspection.as_ref();
        let backend = inspection
            .and_then(|inspection| inspection.backend)
            .unwrap_or(self.backend);
        let desired = format!(
            "{} via {}; incoming {}; outgoing {}; {}",
            match self.state {
                FirewallState::Enabled => "enabled",
                FirewallState::Disabled => "disabled",
                FirewallState::Absent => "absent",
            },
            backend.label(),
            self.default_incoming.ufw(),
            self.default_outgoing.ufw(),
            if self.exclusive {
                "exclusive"
            } else {
                "coexisting"
            }
        );
        let (current, action) = match inspection {
            None => ("not inspected".to_string(), ResourceAction::Unknown),
            Some(inspection) if inspection.reason.is_some() => (
                format!(
                    "unavailable: {}",
                    inspection.reason.as_deref().unwrap_or_default()
                ),
                ResourceAction::Unknown,
            ),
            Some(inspection) if inspection.exact => (
                match self.state {
                    FirewallState::Enabled => format!("enabled via {}", backend.label()),
                    FirewallState::Disabled => format!("disabled via {}", backend.label()),
                    FirewallState::Absent => "absent".to_string(),
                },
                ResourceAction::Noop,
            ),
            Some(inspection) if inspection.managed => (
                format!("managed drift via {}", backend.label()),
                if self.state == FirewallState::Absent {
                    ResourceAction::Remove
                } else {
                    ResourceAction::Update
                },
            ),
            Some(_) if self.state == FirewallState::Absent => {
                ("absent".to_string(), ResourceAction::Noop)
            }
            Some(_) => ("unmanaged".to_string(), ResourceAction::Create),
        };
        let mut plans = vec![ResourcePlan::new(
            ResourceId::new("firewall", "linux"),
            current,
            desired,
            action,
        )];
        let current_rules = inspection.and_then(|inspection| {
            inspection.current_rules.as_ref().map(|rules| {
                rules
                    .iter()
                    .map(|rule| (rule.name.as_str(), rule))
                    .collect::<IndexMap<_, _>>()
            })
        });
        let unknown_rule_state = match inspection {
            None => Some("not inspected"),
            Some(inspection) if inspection.current_rules.is_none() => Some(
                inspection
                    .reason
                    .as_deref()
                    .unwrap_or("live firewall differs from the saved rule snapshot"),
            ),
            Some(_) => None,
        };
        for rule in &self.rules {
            let current = current_rules
                .as_ref()
                .and_then(|rules| rules.get(rule.name.as_str()).copied());
            let desired_state = if self.state == FirewallState::Absent {
                FirewallRuleState::Absent
            } else {
                rule.state
            };
            let (current_description, action) = match unknown_rule_state {
                Some(reason) => (format!("unknown: {reason}"), ResourceAction::Unknown),
                None => match (desired_state, current) {
                    (FirewallRuleState::Absent, None) => {
                        ("absent".to_string(), ResourceAction::Noop)
                    }
                    (FirewallRuleState::Absent, Some(_)) => {
                        ("present".to_string(), ResourceAction::Remove)
                    }
                    (FirewallRuleState::Present, None) => {
                        ("absent".to_string(), ResourceAction::Create)
                    }
                    (FirewallRuleState::Present, Some(existing)) if existing == rule => {
                        (rule.describe(), ResourceAction::Noop)
                    }
                    (FirewallRuleState::Present, Some(existing)) => {
                        (existing.describe(), ResourceAction::Update)
                    }
                },
            };
            plans.push(ResourcePlan::new(
                ResourceId::new("firewall-rule", &rule.name),
                current_description,
                if desired_state == FirewallRuleState::Absent {
                    "absent".to_string()
                } else {
                    rule.describe()
                },
                action,
            ));
        }
        plans
    }
}

impl FirewallRule {
    /// Whether the rule matches the traffic of this SSH session.
    fn matches_connection(&self, connection: &SshConnection) -> bool {
        self.state == FirewallRuleState::Present
            && self.direction == FirewallDirection::Incoming
            && self
                .protocol
                .is_none_or(|protocol| protocol == FirewallProtocol::Tcp)
            && self
                .port
                .is_none_or(|port| port.contains(connection.server_port))
            && self
                .source
                .is_none_or(|source| source.contains(&connection.peer))
            && self
                .destination
                .is_none_or(|destination| destination.contains(&connection.server))
    }

    fn describe(&self) -> String {
        let mut parts = vec![
            match self.direction {
                FirewallDirection::Incoming => "incoming",
                FirewallDirection::Outgoing => "outgoing",
            }
            .to_string(),
            self.action.ufw().to_string(),
        ];
        if let Some(protocol) = self.protocol {
            parts.push(protocol.as_str().to_string());
        }
        if let Some(port) = self.port {
            parts.push(format!("port {}", port.render('-')));
        }
        if let Some(source) = self.source {
            parts.push(format!("from {source}"));
        }
        if let Some(destination) = self.destination {
            parts.push(format!("to {destination}"));
        }
        if let Some(interface) = &self.interface {
            parts.push(format!("on {interface}"));
        }
        parts.join(" ")
    }
}

pub fn apply(request: &FirewallRequest, dry_run: bool, yes: bool) -> Result<()> {
    if !dry_run {
        request.validate_safety()?;
    }
    let plan = request.plans();
    let changes = plan
        .iter()
        .filter(|resource| resource.action != ResourceAction::Noop)
        .count();
    if changes == 0 {
        info!("firewall: already converged");
        return Ok(());
    }
    if firewall_change_is_unsafe(&plan) {
        if dry_run {
            for resource in plan
                .iter()
                .filter(|resource| resource.action == ResourceAction::Unknown)
            {
                warn!(
                    "would not change {}: current {}, desired {} (manual action required)",
                    resource.id, resource.current, resource.desired
                );
            }
            return Ok(());
        }
        bail!("refusing unsafe firewall change; inspect `mise bootstrap firewall status`");
    }
    if dry_run {
        for command in preview_commands(request)? {
            miseprintln!("would run {}", shell_words::join(command));
        }
        return Ok(());
    }
    let destructive = request.exclusive
        || matches!(
            request.state,
            FirewallState::Disabled | FirewallState::Absent
        )
        || plan
            .iter()
            .any(|resource| resource.action == ResourceAction::Remove);
    if !yes
        && console::user_attended_stderr()
        && !mise_ui::prompt::confirm(format!(
            "firewall: apply {changes} change(s){}?",
            if destructive {
                " including destructive changes"
            } else {
                ""
            }
        ))?
        .is_yes()
    {
        info!("firewall: skipped");
        return Ok(());
    }
    let input = serde_json::to_vec(request)?;
    let executable = std::env::current_exe()?.to_string_lossy().to_string();
    crate::sudo::run_with_input(
        &executable,
        &[
            "--no-config".to_string(),
            "--no-env".to_string(),
            "--no-hooks".to_string(),
            "bootstrap".to_string(),
            "__apply-firewall-plan".to_string(),
        ],
        &input,
    )?;
    info!("firewall: applied changes");
    Ok(())
}

fn firewall_change_is_unsafe(plan: &[ResourcePlan]) -> bool {
    plan.iter()
        .find(|resource| resource.id.kind == "firewall" && resource.id.name == "linux")
        .is_none_or(|resource| resource.action == ResourceAction::Unknown)
}

pub fn inspect_privileged_plan_from_stdin() -> Result<()> {
    let request: FirewallRequest = serde_json::from_reader(std::io::stdin().lock())?;
    request.validate_safety()?;
    let inspection = inspect_privileged(&request);
    serde_json::to_writer(std::io::stdout().lock(), &inspection)?;
    Ok(())
}

pub fn apply_privileged_plan_from_stdin() -> Result<()> {
    let request: FirewallRequest = serde_json::from_reader(std::io::stdin().lock())?;
    request.validate_safety()?;
    apply_privileged(&request)
}

fn inspect_privileged(request: &FirewallRequest) -> FirewallInspection {
    let state = read_state().ok().flatten();
    let backend = match resolve_backend(request.backend, state.as_ref()) {
        Ok(backend) => backend,
        Err(error) => {
            return FirewallInspection {
                backend: None,
                managed: state.is_some(),
                exact: false,
                active: false,
                reason: Some(error.to_string()),
                current_rules: None,
                preview: None,
            };
        }
    };
    if let Err(error) = validate_backend_request(request, backend) {
        return FirewallInspection {
            backend: Some(backend),
            managed: state.is_some() || managed_backend_present(backend),
            exact: false,
            active: false,
            reason: Some(error.to_string()),
            current_rules: None,
            preview: None,
        };
    }
    let effective = effective_request(request, state.as_ref());
    if let Err(error) = validate_effective_backend_request(request, &effective, backend) {
        return FirewallInspection {
            backend: Some(backend),
            managed: state.is_some() || managed_backend_present(backend),
            exact: false,
            active: false,
            reason: Some(error.to_string()),
            current_rules: None,
            preview: None,
        };
    }
    let expected_digest = request_digest(&effective, backend).unwrap_or_default();
    let managed = state.is_some() || managed_backend_present(backend);
    let active = managed_backend_active(backend);
    let saved_rules_verified = state.as_ref().is_some_and(|state| {
        state.backend == backend
            && live_matches(
                backend,
                &state.request,
                &state.digest,
                state.live_fingerprint.as_deref(),
            )
    });
    let live_matches = live_matches(
        backend,
        &effective,
        &expected_digest,
        state
            .as_ref()
            .and_then(|state| state.live_fingerprint.as_deref()),
    );
    let exact = match request.state {
        FirewallState::Absent => !managed,
        FirewallState::Disabled => state.as_ref().is_some_and(|state| {
            state.backend == backend && state.digest == expected_digest && !active && live_matches
        }),
        FirewallState::Enabled => {
            state.as_ref().is_some_and(|state| {
                state.backend == backend
                    && state.digest == expected_digest
                    && active
                    && live_matches
            }) && (backend != FirewallBackend::Nftables || nftables_unit_current())
        }
    };
    FirewallInspection {
        backend: Some(backend),
        managed,
        exact,
        active,
        reason: None,
        current_rules: if saved_rules_verified {
            Some(
                state
                    .as_ref()
                    .map(|state| state.request.rules.clone())
                    .unwrap_or_default(),
            )
        } else if !managed {
            Some(vec![])
        } else {
            None
        },
        preview: Some(effective_preview_commands(
            &effective,
            backend,
            (backend == FirewallBackend::Ufw)
                .then(|| UfwLayout::read(Path::new(UFW_RULES_DIR)).ok())
                .flatten()
                .as_ref(),
        )),
    }
}

fn apply_privileged(request: &FirewallRequest) -> Result<()> {
    let state = read_state()?;
    let backend = resolve_backend(request.backend, state.as_ref())?;
    validate_backend_request(request, backend)?;
    let effective = effective_request(request, state.as_ref());
    validate_effective_backend_request(request, &effective, backend)?;
    if let Some(state) = &state
        && state.backend != backend
    {
        remove_backend(state.backend, true)?;
    }
    if request.state == FirewallState::Absent {
        remove_backend(backend, true)?;
        remove_state()?;
        return Ok(());
    }
    let digest = request_digest(&effective, backend)?;
    match effective.state {
        FirewallState::Enabled => apply_backend(backend, &effective, &digest)?,
        FirewallState::Disabled => disable_backend(backend)?,
        FirewallState::Absent => unreachable!(),
    }
    let live_fingerprint = if effective.state == FirewallState::Enabled {
        backend_live_fingerprint(backend)?
    } else {
        None
    };
    write_state(&FirewallStateFile {
        backend,
        digest,
        live_fingerprint,
        request: effective,
    })
}

fn effective_request(
    request: &FirewallRequest,
    state: Option<&FirewallStateFile>,
) -> FirewallRequest {
    let declared = request
        .rules
        .iter()
        .map(|rule| rule.name.as_str())
        .collect::<HashSet<_>>();
    // Declared rules come first, in declared order, and the rules kept on
    // record follow in their recorded order. Rules match first to last on
    // nftables and UFW, so a rule the config no longer names never overrides
    // one it does, and dropping a rule from the config moves no other rule
    // ahead of a declared one.
    let mut rules = request
        .rules
        .iter()
        .filter(|rule| rule.state == FirewallRuleState::Present)
        .map(|rule| (rule.name.clone(), rule.clone()))
        .collect::<IndexMap<_, _>>();
    if !request.exclusive
        && let Some(state) = state
    {
        for rule in &state.request.rules {
            if rule.state == FirewallRuleState::Present && !declared.contains(rule.name.as_str()) {
                rules
                    .entry(rule.name.clone())
                    .or_insert_with(|| rule.clone());
            }
        }
    }
    FirewallRequest {
        backend: request.backend,
        state: request.state,
        default_incoming: request.default_incoming,
        default_outgoing: request.default_outgoing,
        exclusive: request.exclusive,
        allow_lockout: request.allow_lockout,
        rules: rules.into_values().collect(),
        ssh_connection: None,
        inspection: None,
    }
}

fn resolve_backend(
    requested: FirewallBackend,
    state: Option<&FirewallStateFile>,
) -> Result<FirewallBackend> {
    if requested != FirewallBackend::Auto {
        ensure_backend_available(requested)?;
        return Ok(requested);
    }
    if let Some(state) = state
        && backend_available(state.backend)
    {
        return Ok(state.backend);
    }
    for backend in [FirewallBackend::Firewalld, FirewallBackend::Ufw] {
        if backend_available(backend) && backend_active(backend) {
            return Ok(backend);
        }
    }
    for backend in [
        FirewallBackend::Nftables,
        FirewallBackend::Firewalld,
        FirewallBackend::Ufw,
    ] {
        if backend_available(backend) {
            return Ok(backend);
        }
    }
    bail!("no supported firewall backend found (tried nft, firewall-cmd, and ufw)")
}

fn ensure_backend_available(backend: FirewallBackend) -> Result<()> {
    if backend_available(backend) {
        Ok(())
    } else {
        bail!(
            "firewall backend '{}' requires command '{}'",
            backend.label(),
            backend.program().unwrap_or_default()
        )
    }
}

fn backend_available(backend: FirewallBackend) -> bool {
    backend.program().and_then(mise_util::file::which).is_some()
}

fn backend_active(backend: FirewallBackend) -> bool {
    match backend {
        FirewallBackend::Nftables => command_output("nft", &["list", "table", "inet", NFT_TABLE])
            .is_ok_and(|output| output.status.success()),
        FirewallBackend::Firewalld => {
            command_output("firewall-cmd", &["--state"]).is_ok_and(|output| output.status.success())
        }
        FirewallBackend::Ufw => command_output("ufw", &["status"])
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .is_some_and(|stdout| stdout.lines().any(|line| line.trim() == "Status: active")),
        FirewallBackend::Auto => false,
    }
}

fn managed_backend_active(backend: FirewallBackend) -> bool {
    match backend {
        FirewallBackend::Nftables => managed_backend_present(backend),
        FirewallBackend::Firewalld => {
            backend_active(backend)
                && [FIREWALLD_INCOMING, FIREWALLD_OUTGOING]
                    .iter()
                    .all(|policy| {
                        command_output(
                            "firewall-cmd",
                            &["--permanent", &format!("--info-policy={policy}")],
                        )
                        .is_ok_and(|output| output.status.success())
                    })
        }
        FirewallBackend::Ufw => backend_active(backend),
        FirewallBackend::Auto => false,
    }
}

fn validate_backend_request(request: &FirewallRequest, backend: FirewallBackend) -> Result<()> {
    for rule in &request.rules {
        if rule.action == FirewallAction::Limit {
            if rule.direction != FirewallDirection::Incoming
                || rule.protocol != Some(FirewallProtocol::Tcp)
            {
                bail!(
                    "firewall rule '{}' uses action = \"limit\", which requires direction = \"incoming\" and protocol = \"tcp\"",
                    rule.name
                );
            }
            if backend == FirewallBackend::Firewalld {
                bail!(
                    "firewall rule '{}' uses per-source connection limiting, which firewalld policies cannot express safely; select backend = \"nftables\" or \"ufw\"",
                    rule.name
                );
            }
        }
        if backend == FirewallBackend::Firewalld && rule.interface.is_some() {
            bail!(
                "firewall rule '{}' uses interface matching, which firewalld policies cannot express safely; select backend = \"nftables\" or \"ufw\"",
                rule.name
            );
        }
        if backend == FirewallBackend::Ufw
            && matches!(
                rule.protocol,
                Some(FirewallProtocol::Sctp | FirewallProtocol::Dccp)
            )
        {
            bail!(
                "firewall rule '{}' uses protocol {}, which UFW does not support; select backend = \"nftables\" or \"firewalld\"",
                rule.name,
                rule.protocol.expect("matched protocol").as_str()
            );
        }
    }
    Ok(())
}

fn validate_effective_backend_request(
    request: &FirewallRequest,
    effective: &FirewallRequest,
    backend: FirewallBackend,
) -> Result<()> {
    if effective.state == FirewallState::Enabled {
        validate_backend_request(effective, backend)?;
        request.validate_safety_with_rules(
            &effective.rules,
            Some(backend),
            ssh_ancestor_present(),
        )?;
    }
    Ok(())
}

fn managed_backend_present(backend: FirewallBackend) -> bool {
    match backend {
        FirewallBackend::Nftables => backend_active(backend),
        FirewallBackend::Firewalld => {
            [FIREWALLD_INCOMING, FIREWALLD_OUTGOING]
                .iter()
                .any(|policy| {
                    Path::new(FIREWALLD_POLICY_DIR)
                        .join(format!("{policy}.xml"))
                        .exists()
                        || command_output(
                            "firewall-cmd",
                            &["--permanent", &format!("--info-policy={policy}")],
                        )
                        .is_ok_and(|output| output.status.success())
                })
        }
        FirewallBackend::Ufw => {
            ufw_added_rules().is_ok_and(|rules| rules.iter().any(|rule| rule.contains("mise:")))
        }
        FirewallBackend::Auto => false,
    }
}

fn live_matches(
    backend: FirewallBackend,
    request: &FirewallRequest,
    digest: &str,
    expected_live_fingerprint: Option<&str>,
) -> bool {
    match request.state {
        FirewallState::Absent => !managed_backend_present(backend),
        FirewallState::Disabled => match backend {
            FirewallBackend::Ufw => !backend_active(backend),
            FirewallBackend::Nftables | FirewallBackend::Firewalld => {
                !managed_backend_present(backend)
            }
            FirewallBackend::Auto => false,
        },
        FirewallState::Enabled => match backend {
            FirewallBackend::Nftables => command_output("nft", &NFT_STATELESS_LIST_ARGS)
                .ok()
                .filter(|output| output.status.success())
                .is_some_and(|output| {
                    String::from_utf8_lossy(&output.stdout)
                        .contains(&format!("mise-bootstrap:{digest}"))
                        && expected_live_fingerprint
                            .is_some_and(|expected| fingerprint(&output.stdout) == expected)
                }),
            FirewallBackend::Firewalld => {
                backend_active(backend)
                    && firewalld_policy_matches(
                        FIREWALLD_INCOMING,
                        "ANY",
                        "HOST",
                        request.default_incoming,
                        request,
                        FirewallDirection::Incoming,
                        digest,
                    )
                    && firewalld_policy_matches(
                        FIREWALLD_OUTGOING,
                        "HOST",
                        "ANY",
                        request.default_outgoing,
                        request,
                        FirewallDirection::Outgoing,
                        digest,
                    )
            }
            FirewallBackend::Ufw => ufw_matches(request),
            FirewallBackend::Auto => false,
        },
    }
}

fn backend_live_fingerprint(backend: FirewallBackend) -> Result<Option<String>> {
    if backend != FirewallBackend::Nftables {
        return Ok(None);
    }
    let output = command_output("nft", &NFT_STATELESS_LIST_ARGS)?;
    if !output.status.success() {
        return Err(command_error("nft", &NFT_STATELESS_LIST_ARGS, &output));
    }
    Ok(Some(fingerprint(&output.stdout)))
}

fn fingerprint(body: &[u8]) -> String {
    hex::encode(Sha256::digest(body))
}

fn apply_backend(backend: FirewallBackend, request: &FirewallRequest, digest: &str) -> Result<()> {
    match backend {
        FirewallBackend::Nftables => apply_nftables(request, digest),
        FirewallBackend::Firewalld => apply_firewalld(request, digest),
        FirewallBackend::Ufw => {
            let ufw = mise_util::file::which("ufw").ok_or_else(|| eyre!("ufw not found"))?;
            apply_ufw(&ufw, Path::new(UFW_RULES_DIR), request)
        }
        FirewallBackend::Auto => unreachable!(),
    }
}

fn remove_backend(backend: FirewallBackend, purge: bool) -> Result<()> {
    match backend {
        FirewallBackend::Nftables => remove_nftables(purge),
        FirewallBackend::Firewalld => remove_firewalld(),
        FirewallBackend::Ufw => remove_ufw_managed_rules(),
        FirewallBackend::Auto => Ok(()),
    }
}

fn disable_backend(backend: FirewallBackend) -> Result<()> {
    match backend {
        FirewallBackend::Nftables => remove_nftables(false),
        FirewallBackend::Firewalld => remove_firewalld(),
        FirewallBackend::Ufw => {
            let ufw = mise_util::file::which("ufw").ok_or_else(|| eyre!("ufw not found"))?;
            run(&ufw, &["--force", "disable"])
        }
        FirewallBackend::Auto => unreachable!(),
    }
}

fn apply_nftables(request: &FirewallRequest, digest: &str) -> Result<()> {
    let nft = mise_util::file::which("nft").ok_or_else(|| eyre!("nft not found"))?;
    let systemctl = mise_util::file::which("systemctl")
        .ok_or_else(|| eyre!("nftables persistence requires systemctl"))?;
    let persistent_rules = render_nftables(request, digest, false);
    let runtime_rules = render_nftables(
        request,
        digest,
        managed_backend_present(FirewallBackend::Nftables),
    );
    run_with_stdin(&nft, &["-c", "-f", "-"], runtime_rules.as_bytes())?;
    write_atomic(
        Path::new(NFT_RULES_PATH),
        persistent_rules.as_bytes(),
        0o600,
    )?;
    let unit = render_nftables_unit(&nft);
    write_atomic(Path::new(NFT_UNIT_PATH), unit.as_bytes(), 0o644)?;
    run_with_stdin(&nft, &["-f", "-"], runtime_rules.as_bytes())?;
    run(&systemctl, &["daemon-reload"])?;
    run(&systemctl, &["enable", "mise-bootstrap-firewall.service"])
}

fn remove_nftables(purge: bool) -> Result<()> {
    if let Some(nft) = mise_util::file::which("nft")
        && managed_backend_present(FirewallBackend::Nftables)
    {
        run(&nft, &["delete", "table", "inet", NFT_TABLE])?;
    }
    if let Some(systemctl) = mise_util::file::which("systemctl") {
        let _ = run(&systemctl, &["disable", "mise-bootstrap-firewall.service"]);
        if purge {
            let _ = fs::remove_file(NFT_UNIT_PATH);
            let _ = fs::remove_file(NFT_RULES_PATH);
            let _ = run(&systemctl, &["daemon-reload"]);
        }
    }
    Ok(())
}

fn render_nftables(request: &FirewallRequest, digest: &str, replace: bool) -> String {
    let mut lines = vec![];
    if replace {
        lines.push(format!("delete table inet {NFT_TABLE}"));
    }
    lines.extend([
        format!("add table inet {NFT_TABLE}"),
        format!(
            "add chain inet {NFT_TABLE} input {{ type filter hook input priority filter; policy {}; comment \"mise-bootstrap:{digest}\"; }}",
            request.default_incoming.nft()
        ),
        format!(
            "add chain inet {NFT_TABLE} output {{ type filter hook output priority filter; policy {}; comment \"mise-bootstrap:{digest}\"; }}",
            request.default_outgoing.nft()
        ),
        format!("add rule inet {NFT_TABLE} input ct state established,related accept"),
        format!("add rule inet {NFT_TABLE} input iifname lo accept"),
        format!("add rule inet {NFT_TABLE} input meta l4proto icmp accept"),
        format!("add rule inet {NFT_TABLE} input meta l4proto ipv6-icmp accept"),
    ]);
    for (index, rule) in request.rules.iter().enumerate() {
        lines.extend(render_nftables_rule(rule, index));
    }
    if request.default_incoming == FirewallPolicy::Reject {
        lines.push(format!("add rule inet {NFT_TABLE} input reject"));
    }
    if request.default_outgoing == FirewallPolicy::Reject {
        lines.push(format!("add rule inet {NFT_TABLE} output reject"));
    }
    lines.join("\n") + "\n"
}

fn render_nftables_rule(rule: &FirewallRule, index: usize) -> Vec<String> {
    let chain = match rule.direction {
        FirewallDirection::Incoming => "input",
        FirewallDirection::Outgoing => "output",
    };
    let mut parts = vec![
        "add".to_string(),
        "rule".to_string(),
        "inet".to_string(),
        NFT_TABLE.to_string(),
        chain.to_string(),
    ];
    if let Some(interface) = &rule.interface {
        parts.extend([
            match rule.direction {
                FirewallDirection::Incoming => "iifname",
                FirewallDirection::Outgoing => "oifname",
            }
            .to_string(),
            format!("\"{interface}\""),
        ]);
    }
    for (network, endpoint) in [(rule.source, "saddr"), (rule.destination, "daddr")]
        .into_iter()
        .filter_map(|(network, endpoint)| network.map(|network| (network, endpoint)))
    {
        parts.extend([
            if network.addr().is_ipv4() {
                "ip"
            } else {
                "ip6"
            }
            .to_string(),
            endpoint.to_string(),
            network.to_string(),
        ]);
    }
    if let Some(protocol) = rule.protocol {
        parts.extend([
            "meta".to_string(),
            "l4proto".to_string(),
            protocol.as_str().to_string(),
        ]);
        if let Some(port) = rule.port {
            parts.extend([
                protocol.as_str().to_string(),
                "dport".to_string(),
                port.render('-'),
            ]);
        }
    }
    if rule.action != FirewallAction::Limit {
        parts.push(rule.action.nft().to_string());
        parts.extend(["comment".to_string(), format!("\"mise:{}\"", rule.name)]);
        return vec![parts.join(" ")];
    }

    let family = rule.source.or(rule.destination).map(|network| {
        if network.addr().is_ipv4() {
            "ip"
        } else {
            "ip6"
        }
    });
    let mut rendered = ["ip", "ip6"]
        .into_iter()
        .filter(|candidate| family.is_none_or(|family| family == *candidate))
        .map(|family| {
            let mut limited = parts.clone();
            limited.extend([
                "ct".to_string(),
                "state".to_string(),
                "new".to_string(),
                "meter".to_string(),
                format!("mise_limit_{index}_{family}"),
                "size".to_string(),
                "65535".to_string(),
                "{".to_string(),
                family.to_string(),
                "saddr".to_string(),
                "timeout".to_string(),
                "30s".to_string(),
                "limit".to_string(),
                "rate".to_string(),
                "over".to_string(),
                "12/minute".to_string(),
                "burst".to_string(),
                "5".to_string(),
                "packets".to_string(),
                "}".to_string(),
                "drop".to_string(),
                "comment".to_string(),
                format!("\"mise:{}:{family}-limit\"", rule.name),
            ]);
            limited.join(" ")
        })
        .collect::<Vec<_>>();
    parts.extend([
        "accept".to_string(),
        "comment".to_string(),
        format!("\"mise:{}\"", rule.name),
    ]);
    rendered.push(parts.join(" "));
    rendered
}

/// Whether the installed unit is the one this mise would write, so that a unit
/// from an older version is rewritten although the ruleset has not changed.
fn nftables_unit_current() -> bool {
    match (
        mise_util::file::which("nft"),
        mise_util::file::which("systemctl"),
    ) {
        (Some(nft), Some(systemctl)) => unit_current(Path::new(NFT_UNIT_PATH), &nft, &systemctl),
        _ => false,
    }
}

/// An apply that stopped before `daemon-reload` leaves the right file on disk
/// while systemd still holds the old unit.
fn unit_current(unit: &Path, nft: &Path, systemctl: &Path) -> bool {
    fs::read_to_string(unit).is_ok_and(|unit| unit == render_nftables_unit(nft))
        && command_output_path(
            systemctl,
            &[
                "show",
                "--property=NeedDaemonReload",
                "--value",
                "mise-bootstrap-firewall.service",
            ],
        )
        .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii() == b"no")
}

/// The unit loads the rules before the network comes up, which is early in boot.
/// Default dependencies would order it after `basic.target` and close a cycle
/// with early services that wait for the network, such as cloud-init.
fn render_nftables_unit(nft: &Path) -> String {
    format!(
        "[Unit]\nDescription=mise bootstrap firewall\nDefaultDependencies=no\nAfter=local-fs.target\nBefore=network-pre.target shutdown.target\nWants=network-pre.target\nConflicts=shutdown.target\n\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStartPre=-{nft} delete table inet {NFT_TABLE}\nExecStart={nft} -f {NFT_RULES_PATH}\nExecReload=-{nft} delete table inet {NFT_TABLE}\nExecReload={nft} -f {NFT_RULES_PATH}\nExecStop=-{nft} delete table inet {NFT_TABLE}\n\n[Install]\nWantedBy=multi-user.target\n",
        nft = nft.display()
    )
}

fn apply_firewalld(request: &FirewallRequest, digest: &str) -> Result<()> {
    let firewall_cmd = ensure_firewalld_running()?;
    for policy in [FIREWALLD_INCOMING, FIREWALLD_OUTGOING] {
        if command_output_path(
            &firewall_cmd,
            &["--permanent", &format!("--info-policy={policy}")],
        )
        .is_ok_and(|output| output.status.success())
        {
            run(
                &firewall_cmd,
                &["--permanent", &format!("--delete-policy={policy}")],
            )?;
        }
        run(
            &firewall_cmd,
            &["--permanent", &format!("--new-policy={policy}")],
        )?;
        run(
            &firewall_cmd,
            &[
                "--permanent",
                &format!("--policy={policy}"),
                &format!("--set-description=mise-bootstrap:{digest}"),
            ],
        )?;
        run(
            &firewall_cmd,
            &[
                "--permanent",
                &format!("--policy={policy}"),
                "--set-priority=-1000",
            ],
        )?;
    }
    configure_firewalld_policy(
        &firewall_cmd,
        FIREWALLD_INCOMING,
        "ANY",
        "HOST",
        request.default_incoming,
    )?;
    configure_firewalld_policy(
        &firewall_cmd,
        FIREWALLD_OUTGOING,
        "HOST",
        "ANY",
        request.default_outgoing,
    )?;
    for rule in &request.rules {
        let policy = match rule.direction {
            FirewallDirection::Incoming => FIREWALLD_INCOMING,
            FirewallDirection::Outgoing => FIREWALLD_OUTGOING,
        };
        let rich_rule = render_firewalld_rule(rule);
        run(
            &firewall_cmd,
            &[
                "--permanent",
                &format!("--policy={policy}"),
                &format!("--add-rich-rule={rich_rule}"),
            ],
        )?;
    }
    run(&firewall_cmd, &["--check-config"])?;
    run(&firewall_cmd, &["--reload"])
}

fn configure_firewalld_policy(
    command: &Path,
    name: &str,
    ingress: &str,
    egress: &str,
    target: FirewallPolicy,
) -> Result<()> {
    for option in [
        format!("--add-ingress-zone={ingress}"),
        format!("--add-egress-zone={egress}"),
        format!("--set-target={}", target.firewalld()),
    ] {
        run(
            command,
            &["--permanent", &format!("--policy={name}"), &option],
        )?;
    }
    Ok(())
}

fn render_firewalld_rule(rule: &FirewallRule) -> String {
    let mut parts = vec!["rule".to_string()];
    let family = rule.source.or(rule.destination).map(|network| {
        if network.addr().is_ipv4() {
            "ipv4"
        } else {
            "ipv6"
        }
    });
    if let Some(family) = family {
        parts.push(format!("family=\"{family}\""));
    }
    if let Some(source) = rule.source {
        parts.push(format!("source address=\"{source}\""));
    }
    if let Some(destination) = rule.destination {
        parts.push(format!("destination address=\"{destination}\""));
    }
    if let Some(protocol) = rule.protocol {
        if let Some(port) = rule.port {
            parts.push(format!(
                "port port=\"{}\" protocol=\"{}\"",
                port.render('-'),
                protocol.as_str()
            ));
        } else {
            parts.push(format!("protocol value=\"{}\"", protocol.as_str()));
        }
    }
    parts.push(rule.action.firewalld().to_string());
    parts.join(" ")
}

fn firewalld_policy_matches(
    policy: &str,
    ingress: &str,
    egress: &str,
    target: FirewallPolicy,
    request: &FirewallRequest,
    direction: FirewallDirection,
    digest: &str,
) -> bool {
    let path = Path::new(FIREWALLD_POLICY_DIR).join(format!("{policy}.xml"));
    if !fs::read_to_string(path)
        .is_ok_and(|body| body.contains(&format!("mise-bootstrap:{digest}")))
    {
        return false;
    }
    let Some(info) = command_output(
        "firewall-cmd",
        &["--permanent", &format!("--info-policy={policy}")],
    )
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| String::from_utf8(output.stdout).ok()) else {
        return false;
    };
    let lines = info.lines().map(str::trim).collect::<HashSet<_>>();
    if !lines.contains("priority: -1000")
        || !lines.contains(format!("target: {}", target.firewalld()).as_str())
        || !lines.contains(format!("ingress-zones: {ingress}").as_str())
        || !lines.contains(format!("egress-zones: {egress}").as_str())
        || ![
            "services:",
            "ports:",
            "protocols:",
            "forward-ports:",
            "source-ports:",
            "icmp-blocks:",
        ]
        .iter()
        .all(|empty| lines.contains(empty))
        || !lines.contains("masquerade: no")
    {
        return false;
    }
    let actual_rules = lines
        .iter()
        .filter(|line| line.starts_with("rule "))
        .map(|line| (*line).to_string())
        .collect::<HashSet<_>>();
    let expected_rules = request
        .rules
        .iter()
        .filter(|rule| rule.direction == direction)
        .map(render_firewalld_rule)
        .collect::<HashSet<_>>();
    actual_rules == expected_rules
}

fn remove_firewalld() -> Result<()> {
    if !managed_backend_present(FirewallBackend::Firewalld) {
        return Ok(());
    }
    let command = ensure_firewalld_running()?;
    let mut changed = false;
    for policy in [FIREWALLD_INCOMING, FIREWALLD_OUTGOING] {
        if command_output_path(
            &command,
            &["--permanent", &format!("--info-policy={policy}")],
        )
        .is_ok_and(|output| output.status.success())
        {
            run(
                &command,
                &["--permanent", &format!("--delete-policy={policy}")],
            )?;
            changed = true;
        }
    }
    if changed {
        run(&command, &["--reload"])?;
    }
    Ok(())
}

fn apply_ufw(ufw: &Path, rules_dir: &Path, request: &FirewallRequest) -> Result<()> {
    if request.exclusive {
        run(ufw, &UFW_RESET_ARGS)?;
    } else {
        let existing = ufw_added_rules_at(ufw)?;
        let nonce = mise_util::rand::random_string(8);
        let transition = request
            .rules
            .iter()
            .map(|rule| {
                render_ufw_rule_with_comment(
                    rule,
                    format!("{UFW_TRANSITION_PREFIX}{nonce}:{}", rule.name),
                )
            })
            .collect::<Vec<_>>();

        // Keep the old rules live until a complete replacement exists. This
        // avoids a default-deny gap that could sever the SSH session running
        // bootstrap. A unique transition marker also lets a later run safely
        // recover after interruption at any point in this sequence: it stages
        // another complete replacement before cleaning up either marker set.
        add_ufw_rules(ufw, &transition)?;
        remove_ufw_rules(ufw, &existing)?;
        let stable = request
            .rules
            .iter()
            .map(render_ufw_rule)
            .collect::<Vec<_>>();
        add_ufw_rules(ufw, &stable)?;
        remove_ufw_commands(ufw, &transition)?;
        reorder_ufw_rules(ufw, rules_dir, request)?;
        return finish_ufw_apply(ufw, request);
    }
    let stable = request
        .rules
        .iter()
        .map(render_ufw_rule)
        .collect::<Vec<_>>();
    add_ufw_rules(ufw, &stable)?;
    finish_ufw_apply(ufw, request)
}

fn finish_ufw_apply(ufw: &Path, request: &FirewallRequest) -> Result<()> {
    for args in ufw_finish_args(request) {
        run(ufw, &args)?;
    }
    Ok(())
}

/// The policy and enable commands every UFW apply ends with, shared with the
/// dry-run preview so it lists what apply runs.
fn ufw_finish_args(request: &FirewallRequest) -> [Vec<&'static str>; 3] {
    [
        vec!["default", request.default_incoming.ufw(), "incoming"],
        vec!["default", request.default_outgoing.ufw(), "outgoing"],
        vec!["--force", "enable"],
    ]
}

fn add_ufw_rules(ufw: &Path, rules: &[Vec<String>]) -> Result<()> {
    for args in rules {
        run_owned(ufw, args)?;
    }
    Ok(())
}

fn render_ufw_rule(rule: &FirewallRule) -> Vec<String> {
    render_ufw_rule_with_comment(rule, format!("mise:{}", rule.name))
}

fn render_ufw_rule_with_comment(rule: &FirewallRule, comment: String) -> Vec<String> {
    let mut args = vec![rule.action.ufw().to_string()];
    if rule.direction == FirewallDirection::Outgoing {
        args.push("out".to_string());
    } else if rule.interface.is_some() {
        args.push("in".to_string());
    }
    if let Some(interface) = &rule.interface {
        args.extend(["on".to_string(), interface.clone()]);
    }
    if let Some(protocol) = rule.protocol {
        args.extend(["proto".to_string(), protocol.as_str().to_string()]);
    }
    if let Some(source) = rule.source {
        args.extend(["from".to_string(), source.to_string()]);
    } else {
        args.extend(["from".to_string(), "any".to_string()]);
    }
    if let Some(destination) = rule.destination {
        args.extend(["to".to_string(), destination.to_string()]);
    } else {
        args.extend(["to".to_string(), "any".to_string()]);
    }
    if let Some(port) = rule.port {
        args.extend(["port".to_string(), port.render(':')]);
    }
    args.extend(["comment".to_string(), comment]);
    args
}

fn remove_ufw_managed_rules() -> Result<()> {
    let Some(ufw) = mise_util::file::which("ufw") else {
        return Ok(());
    };
    let added = ufw_added_rules()?;
    remove_ufw_rules(&ufw, &added)
}

fn remove_ufw_rules(ufw: &Path, added: &[String]) -> Result<()> {
    let commands = added
        .iter()
        .filter_map(|added| added.strip_prefix("ufw "))
        .map(shell_words::split)
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|command| ufw_owned_rule(command))
        .collect::<Vec<_>>();
    remove_ufw_commands(ufw, &commands)
}

fn remove_ufw_commands(ufw: &Path, commands: &[Vec<String>]) -> Result<()> {
    // UFW uses first-match ordering. Removing from the end keeps an earlier
    // SSH allow effective until every later rule from that generation is gone.
    for command in commands.iter().rev() {
        let mut args = vec!["--force".to_string(), "delete".to_string()];
        args.extend(command.iter().cloned());
        run_owned(ufw, &args)?;
    }
    Ok(())
}

fn ufw_owned_rule(tokens: &[String]) -> bool {
    value_after(tokens, "comment").is_some_and(ufw_owned_comment)
}

fn ufw_owned_comment(comment: &str) -> bool {
    if let Some(name) = comment
        .strip_prefix("mise:")
        .or_else(|| comment.strip_prefix(UFW_COPY_PREFIX))
    {
        return validate_name(name).is_ok();
    }
    let Some((nonce, name)) = comment
        .strip_prefix(UFW_TRANSITION_PREFIX)
        .and_then(|value| value.split_once(':'))
    else {
        return false;
    };
    nonce.len() == 8
        && nonce
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
        && validate_name(name).is_ok()
}

/// Where UFW keeps its user rules, one file per address family, in the
/// order it checks them.
const UFW_RULES_DIR: &str = "/etc/ufw";
const UFW_FAMILY_FILES: [&str; 2] = ["user.rules", "user6.rules"];
/// The comment of a temporary copy that keeps a rule in force while it moves.
const UFW_COPY_PREFIX: &str = "mise-copy:";

/// The comments of UFW's user rules in the order UFW checks them, IPv4 first
/// and IPv6 second, with `None` for a rule without one. `ufw show added`
/// cannot stand in for this: it lists IPv6-only rules after all the others.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct UfwLayout {
    families: [Vec<Option<String>>; 2],
}

impl UfwLayout {
    fn read(dir: &Path) -> Result<Self> {
        let mut layout = Self::default();
        for (family, file) in UFW_FAMILY_FILES.iter().enumerate() {
            let path = dir.join(file);
            let body = fs::read_to_string(&path)
                .wrap_err_with(|| format!("could not read UFW's rules from {}", path.display()))?;
            layout.families[family] = body
                .lines()
                .filter_map(|line| line.strip_prefix("### tuple ### "))
                .map(|tuple| {
                    tuple
                        .split_whitespace()
                        .find_map(|field| field.strip_prefix("comment="))
                        .and_then(|comment| hex::decode(comment).ok())
                        .and_then(|comment| String::from_utf8(comment).ok())
                })
                .collect();
        }
        Ok(layout)
    }

    /// The names of mise's rules in one family, in order.
    fn names(&self, family: usize) -> Vec<&str> {
        self.families[family]
            .iter()
            .flatten()
            .filter_map(|comment| comment.strip_prefix("mise:"))
            .collect()
    }

    /// The number `ufw insert` takes for a place in one family: UFW numbers
    /// the IPv4 rules first and the IPv6 rules after them.
    fn number(&self, family: usize, index: usize) -> usize {
        let before = if family == 0 {
            0
        } else {
            self.families[0].len()
        };
        before + index + 1
    }

    /// What the apply's first steps leave: mise's other rules removed and
    /// the missing ones added at the end.
    fn projected(&self, rules: &[FirewallRule]) -> Self {
        let mut projected = self.clone();
        for (family, entries) in projected.families.iter_mut().enumerate() {
            let wanted = ufw_family_rules(rules, family)
                .map(|rule| format!("mise:{}", rule.name))
                .collect::<Vec<_>>();
            entries.retain(|entry| {
                entry.as_deref().is_none_or(|comment| {
                    !ufw_owned_comment(comment) || wanted.iter().any(|w| w == comment)
                })
            });
            for comment in wanted {
                if !entries
                    .iter()
                    .any(|entry| entry.as_deref() == Some(comment.as_str()))
                {
                    entries.push(Some(comment));
                }
            }
        }
        projected
    }

    /// Whether mise's rules are the request's, in its order, in both families.
    fn matches(&self, rules: &[FirewallRule]) -> bool {
        (0..2).all(|family| {
            let owned = self.families[family]
                .iter()
                .flatten()
                .filter(|comment| ufw_owned_comment(comment))
                .count();
            let names = self.names(family);
            owned == names.len()
                && names
                    .into_iter()
                    .eq(ufw_family_rules(rules, family).map(|rule| rule.name.as_str()))
        })
    }
}

/// Which address families a UFW rule applies to: IPv4, then IPv6.
fn ufw_families(rule: &FirewallRule) -> [bool; 2] {
    let only = |v6: bool| {
        [rule.source, rule.destination]
            .iter()
            .flatten()
            .all(|net| matches!(net, IpNet::V6(_)) == v6)
    };
    [only(false), only(true)]
}

fn ufw_family_rules(rules: &[FirewallRule], family: usize) -> impl Iterator<Item = &FirewallRule> {
    rules.iter().filter(move |rule| ufw_families(rule)[family])
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UfwStepKind {
    Copy,
    Delete,
    Add,
    Uncopy,
}

/// One UFW command of a reorder.
#[derive(Clone, Debug)]
struct UfwStep {
    kind: UfwStepKind,
    /// The rule that moves
    name: String,
    /// What the command adds or deletes: the rule, or a copy of it
    rule: FirewallRule,
    comment: String,
    /// Where a copy goes, as `ufw insert` numbers it
    position: Option<usize>,
}

impl UfwStep {
    fn args(&self) -> Vec<String> {
        let mut args = match (self.kind, self.position) {
            (UfwStepKind::Copy, Some(position)) => vec!["insert".to_string(), position.to_string()],
            (UfwStepKind::Delete | UfwStepKind::Uncopy, _) => {
                vec!["--force".to_string(), "delete".to_string()]
            }
            _ => vec![],
        };
        args.extend(render_ufw_rule_with_comment(
            &self.rule,
            self.comment.clone(),
        ));
        args
    }

    fn failure(&self) -> String {
        let name = &self.name;
        match self.kind {
            UfwStepKind::Copy => format!(
                "could not add a temporary copy of UFW rule '{name}' to move it; no rule was deleted, and the next `mise bootstrap firewall apply` removes the copies"
            ),
            UfwStepKind::Delete => format!(
                "could not delete UFW rule '{name}' to move it; temporary copies keep the rules in force until the next `mise bootstrap firewall apply` finishes the move"
            ),
            UfwStepKind::Add => format!(
                "UFW rule '{name}' was deleted to move it and could not be added back; a temporary copy keeps it in force until the next `mise bootstrap firewall apply` restores it"
            ),
            UfwStepKind::Uncopy => format!(
                "UFW rules moved, but a temporary copy of '{name}' could not be removed; the next `mise bootstrap firewall apply` removes it"
            ),
        }
    }
}

/// Puts mise's UFW rules in the request's order.
fn reorder_ufw_rules(ufw: &Path, rules_dir: &Path, request: &FirewallRequest) -> Result<()> {
    let layout = UfwLayout::read(rules_dir)?;
    for step in ufw_reorder_steps(&layout, &request.rules)? {
        run_owned(ufw, &step.args()).wrap_err_with(|| step.failure())?;
    }
    Ok(())
}

/// The UFW commands that put mise's rules in the request's order.
///
/// UFW knows a rule by everything but its comment: adding one that exists only
/// updates the comment and leaves it where it was, so the only way to move a
/// rule is to delete it and add it again at the end. The leading rules already
/// in order stay. Before the others move, a temporary copy of each goes ahead
/// of them, in the new order: the same rule with its source, or else its
/// destination, split into two halves, which UFW counts as different rules.
/// Then the originals are deleted and added again in the new order, and the
/// copies are removed from the last to the first. At every step a connection
/// meets the rule it met before the apply or the one it meets after it, so no
/// deny lapses and the SSH session running mise stays allowed. If a step
/// fails, the copies that remain keep the rules in force, and the next apply
/// removes them once the rules are back.
fn ufw_reorder_steps(layout: &UfwLayout, rules: &[FirewallRule]) -> Result<Vec<UfwStep>> {
    let in_order = (0..=rules.len())
        .rev()
        .find(|&count| {
            (0..2).all(|family| {
                let leading = ufw_family_rules(&rules[..count], family)
                    .map(|rule| rule.name.as_str())
                    .collect::<Vec<_>>();
                layout.names(family).starts_with(&leading)
            })
        })
        .unwrap_or(0);
    let moving = &rules[in_order..];
    if layout.matches(rules) || moving.is_empty() {
        return Ok(vec![]);
    }
    let copies = moving
        .iter()
        .map(|rule| {
            ufw_copies(rule).ok_or_else(|| {
                eyre!(
                    "UFW rule '{}' has to move to keep the declared order, but it is between two single addresses, so mise cannot keep a copy of it in force while it moves; declare it where it already is, or set exclusive = true",
                    rule.name
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let mut layout = layout.clone();
    let mut steps = vec![];
    let step = |kind, rule: &FirewallRule, copy: &FirewallRule, comment: String| UfwStep {
        kind,
        name: rule.name.clone(),
        rule: copy.clone(),
        comment,
        position: None,
    };
    for family in 0..2 {
        let moving_comments = moving
            .iter()
            .map(|rule| format!("mise:{}", rule.name))
            .collect::<Vec<_>>();
        let Some(mut index) = layout.families[family].iter().position(|entry| {
            entry
                .as_deref()
                .is_some_and(|comment| moving_comments.iter().any(|moving| moving == comment))
        }) else {
            continue;
        };
        for (rule, copies) in moving.iter().zip(&copies) {
            for (copy_family, copy) in copies {
                if *copy_family != family {
                    continue;
                }
                let comment = format!("{UFW_COPY_PREFIX}{}", rule.name);
                steps.push(UfwStep {
                    position: Some(layout.number(family, index)),
                    ..step(UfwStepKind::Copy, rule, copy, comment.clone())
                });
                layout.families[family].insert(index, Some(comment));
                index += 1;
            }
        }
    }
    for rule in moving {
        let comment = format!("mise:{}", rule.name);
        if layout.families.iter().any(|entries| {
            entries
                .iter()
                .any(|entry| entry.as_deref() == Some(comment.as_str()))
        }) {
            steps.push(step(UfwStepKind::Delete, rule, rule, comment));
        }
    }
    for rule in moving {
        steps.push(step(
            UfwStepKind::Add,
            rule,
            rule,
            format!("mise:{}", rule.name),
        ));
    }
    for (rule, copies) in moving.iter().zip(&copies).rev() {
        for (_, copy) in copies.iter().rev() {
            let comment = format!("{UFW_COPY_PREFIX}{}", rule.name);
            steps.push(step(UfwStepKind::Uncopy, rule, copy, comment));
        }
    }
    Ok(steps)
}

/// Temporary copies of a rule, with the family each applies to: the same
/// rule with its source, or else its destination, split into its two halves,
/// which UFW counts as different rules. `None` for a rule between two single
/// addresses, which cannot be split.
fn ufw_copies(rule: &FirewallRule) -> Option<Vec<(usize, FirewallRule)>> {
    let families = ufw_families(rule);
    let mut copies = vec![];
    for family in (0..2).filter(|family| families[*family]) {
        let everything = if family == 0 {
            IpNet::V4(Default::default())
        } else {
            IpNet::V6(Default::default())
        };
        let halves = |net: Option<IpNet>| {
            let net = net.unwrap_or(everything);
            let halves = net
                .subnets(net.prefix_len().checked_add(1)?)
                .ok()?
                .collect::<Vec<_>>();
            (halves.len() == 2).then_some(halves)
        };
        if let Some(halves) = halves(rule.source) {
            copies.extend(halves.into_iter().map(|half| {
                (
                    family,
                    FirewallRule {
                        source: Some(half),
                        ..rule.clone()
                    },
                )
            }));
        } else {
            copies.extend(halves(rule.destination)?.into_iter().map(|half| {
                (
                    family,
                    FirewallRule {
                        destination: Some(half),
                        ..rule.clone()
                    },
                )
            }));
        }
    }
    Some(copies)
}

fn ufw_added_rules() -> Result<Vec<String>> {
    let ufw = mise_util::file::which("ufw").ok_or_else(|| eyre!("ufw not found"))?;
    ufw_added_rules_at(&ufw)
}

fn ufw_added_rules_at(ufw: &Path) -> Result<Vec<String>> {
    let output = command_output_path(ufw, &["show", "added"])?;
    if !output.status.success() {
        return Err(command_error(
            &ufw.display().to_string(),
            &["show", "added"],
            &output,
        ));
    }
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("ufw "))
        .map(str::to_string)
        .collect())
}

fn ufw_matches(request: &FirewallRequest) -> bool {
    if !backend_active(FirewallBackend::Ufw) {
        return false;
    }
    let Ok(output) = command_output("ufw", &["status", "verbose"]) else {
        return false;
    };
    let Ok(status) = String::from_utf8(output.stdout) else {
        return false;
    };
    let defaults_match = status.lines().any(|line| {
        line.starts_with("Default:")
            && line.contains(&format!("{} (incoming)", request.default_incoming.ufw()))
            && line.contains(&format!("{} (outgoing)", request.default_outgoing.ufw()))
    });
    if !defaults_match {
        return false;
    }
    let Ok(added) = ufw_added_rules() else {
        return false;
    };
    let parsed = added
        .iter()
        .filter_map(|line| line.strip_prefix("ufw "))
        .filter_map(|line| shell_words::split(line).ok())
        .collect::<Vec<_>>();
    ufw_managed_rules_match(&parsed, &request.rules)
        && UfwLayout::read(Path::new(UFW_RULES_DIR))
            .is_ok_and(|layout| layout.matches(&request.rules))
}

/// Whether mise's rules are the request's. `ufw show added` lists IPv6-only
/// rules last, so the order comes from [`UfwLayout`] instead.
fn ufw_managed_rules_match(parsed: &[Vec<String>], rules: &[FirewallRule]) -> bool {
    let managed = parsed
        .iter()
        .filter(|tokens| ufw_owned_rule(tokens))
        .collect::<Vec<_>>();
    managed.len() == rules.len()
        && rules
            .iter()
            .all(|rule| managed.iter().any(|tokens| ufw_rule_matches(tokens, rule)))
}

fn ufw_rule_matches(tokens: &[String], rule: &FirewallRule) -> bool {
    if tokens.first().map(String::as_str) != Some(rule.action.ufw()) {
        return false;
    }
    let outgoing = tokens.iter().any(|token| token == "out");
    if outgoing != (rule.direction == FirewallDirection::Outgoing) {
        return false;
    }
    let marker = format!("mise:{}", rule.name);
    if value_after(tokens, "comment") != Some(marker.as_str()) {
        return false;
    }
    if value_after(tokens, "on") != rule.interface.as_deref() {
        return false;
    }
    if !ufw_endpoint_matches(value_after(tokens, "from"), rule.source)
        || !ufw_endpoint_matches(value_after(tokens, "to"), rule.destination)
    {
        return false;
    }
    // A `from`/`to` value can be a CIDR (`10.42.0.0/16`), which is not a port/proto.
    let compound = tokens
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            !matches!(
                index.checked_sub(1).map(|prev| tokens[prev].as_str()),
                Some("from" | "to")
            )
        })
        .find_map(|(_, token)| token.split_once('/'));
    let actual_protocol =
        value_after(tokens, "proto").or_else(|| compound.map(|(_, protocol)| protocol));
    if actual_protocol != rule.protocol.map(FirewallProtocol::as_str) {
        return false;
    }
    let actual_port = value_after(tokens, "port").or_else(|| compound.map(|(port, _)| port));
    actual_port == rule.port.map(|port| port.render(':')).as_deref()
}

fn value_after<'a>(tokens: &'a [String], key: &str) -> Option<&'a str> {
    tokens
        .windows(2)
        .find(|pair| pair[0] == key)
        .map(|pair| pair[1].as_str())
}

fn ufw_endpoint_matches(actual: Option<&str>, desired: Option<IpNet>) -> bool {
    match (actual, desired) {
        (None | Some("any"), None) => true,
        (Some(actual), Some(desired)) => actual
            .parse::<IpNet>()
            .map(|actual| actual == desired)
            .or_else(|_| {
                actual
                    .parse::<IpAddr>()
                    .map(IpNet::from)
                    .map(|actual| actual == desired)
            })
            .unwrap_or(false),
        _ => false,
    }
}

/// The dry-run commands from the elevated inspection. The state file they
/// depend on is root-only, so the unprivileged process never reads it.
fn preview_commands(request: &FirewallRequest) -> Result<&[Vec<String>]> {
    request
        .inspection
        .as_ref()
        .and_then(|inspection| inspection.preview.as_deref())
        .ok_or_else(|| eyre!("firewall inspection did not include a dry-run preview"))
}

fn effective_preview_commands(
    effective: &FirewallRequest,
    backend: FirewallBackend,
    ufw_layout: Option<&UfwLayout>,
) -> Vec<Vec<String>> {
    let mut commands = vec![];
    match effective.state {
        FirewallState::Absent => commands.push(vec![
            backend.label().to_string(),
            "remove mise-managed firewall state".to_string(),
        ]),
        FirewallState::Disabled => commands.push(vec![
            backend.label().to_string(),
            "disable mise-managed firewall state".to_string(),
        ]),
        FirewallState::Enabled => match backend {
            FirewallBackend::Nftables => commands.push(vec![
                "nft".to_string(),
                "-f".to_string(),
                NFT_RULES_PATH.to_string(),
            ]),
            FirewallBackend::Firewalld => {
                commands.push(vec![
                    "firewall-cmd".to_string(),
                    "--permanent".to_string(),
                    "reconcile mise-bootstrap policies".to_string(),
                ]);
                commands.push(vec!["firewall-cmd".to_string(), "--reload".to_string()]);
            }
            FirewallBackend::Ufw => {
                let ufw = |args: &[&str]| {
                    std::iter::once("ufw")
                        .chain(args.iter().copied())
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                };
                if effective.exclusive {
                    commands.push(ufw(&UFW_RESET_ARGS));
                }
                for rule in &effective.rules {
                    let mut command = vec!["ufw".to_string()];
                    command.extend(render_ufw_rule(rule));
                    commands.push(command);
                }
                // the moves that put the rules in order, from the live layout
                if let Some(layout) = ufw_layout.filter(|_| !effective.exclusive) {
                    let layout = layout.projected(&effective.rules);
                    match ufw_reorder_steps(&layout, &effective.rules) {
                        Ok(steps) => commands.extend(steps.iter().map(|step| {
                            std::iter::once("ufw".to_string())
                                .chain(step.args())
                                .collect()
                        })),
                        Err(error) => commands.push(vec![format!("# {error}")]),
                    }
                }
                commands.extend(ufw_finish_args(effective).iter().map(|args| ufw(args)));
            }
            FirewallBackend::Auto => unreachable!(),
        },
    }
    commands
}

fn request_digest(request: &FirewallRequest, backend: FirewallBackend) -> Result<String> {
    let mut canonical = request.clone();
    canonical.backend = backend;
    canonical.exclusive = false;
    canonical.allow_lockout = false;
    canonical.ssh_connection = None;
    canonical.inspection = None;
    let bytes = serde_json::to_vec(&(backend, canonical))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

fn ensure_firewalld_running() -> Result<PathBuf> {
    let firewall_cmd =
        mise_util::file::which("firewall-cmd").ok_or_else(|| eyre!("firewall-cmd not found"))?;
    if !backend_active(FirewallBackend::Firewalld) {
        let systemctl = mise_util::file::which("systemctl")
            .ok_or_else(|| eyre!("starting firewalld requires systemctl"))?;
        run(&systemctl, &["enable", "--now", "firewalld.service"])?;
    }
    Ok(firewall_cmd)
}

fn read_state() -> Result<Option<FirewallStateFile>> {
    let path = Path::new(STATE_PATH);
    if !path.exists() {
        return Ok(None);
    }
    let mut body = vec![];
    fs::File::open(path)?.read_to_end(&mut body)?;
    Ok(Some(serde_json::from_slice(&body)?))
}

fn write_state(state: &FirewallStateFile) -> Result<()> {
    let body = serde_json::to_vec_pretty(state)?;
    write_atomic(Path::new(STATE_PATH), &body, 0o600)
}

fn remove_state() -> Result<()> {
    match fs::remove_file(STATE_PATH) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn write_atomic(path: &Path, body: &[u8], mode: u32) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| eyre!("{} has no parent", path.display()))?;
    fs::create_dir_all(parent)?;
    let prefix = format!(
        ".{}.mise-",
        path.file_name().unwrap_or_default().to_string_lossy()
    );
    let mut temporary = tempfile::Builder::new()
        .prefix(&prefix)
        .tempfile_in(parent)?;
    std::io::Write::write_all(&mut temporary, body)?;
    temporary.as_file().sync_all()?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn command_output(program: &str, args: &[&str]) -> Result<Output> {
    let path = mise_util::file::which(program).ok_or_else(|| eyre!("{program} not found"))?;
    command_output_path(&path, args)
}

/// A command that prints English: `LANGUAGE` outranks `LC_ALL` for gettext.
fn c_locale_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.env("LC_ALL", "C").env_remove("LANGUAGE");
    command
}

fn command_output_path(program: &Path, args: &[&str]) -> Result<Output> {
    Ok(c_locale_command(program).args(args).output()?)
}

fn run(program: &Path, args: &[&str]) -> Result<()> {
    let output = command_output_path(program, args)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(command_error(&program.display().to_string(), args, &output))
    }
}

fn run_owned(program: &Path, args: &[String]) -> Result<()> {
    let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
    run(program, &refs)
}

fn run_with_stdin(program: &Path, args: &[&str], input: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = c_locale_command(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().expect("piped stdin").write_all(input)?;
    let output = child.wait_with_output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(command_error(&program.display().to_string(), args, &output))
    }
}

fn command_error(program: &str, args: &[&str], output: &Output) -> eyre::Report {
    eyre!(
        "{} failed with {}: {}",
        shell_words::join(
            std::iter::once(program.to_string()).chain(args.iter().map(|arg| (*arg).to_string()))
        ),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        bail!("firewall rule name '{name}' must contain only ASCII letters, numbers, '-' or '_'");
    }
    Ok(())
}

fn validate_interface(interface: &str) -> Result<String> {
    if interface.is_empty()
        || interface.len() > 15
        || !interface
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
    {
        bail!("firewall interface '{interface}' is invalid");
    }
    Ok(interface.to_string())
}

fn parse_ssh_connection(value: &str) -> Result<SshConnection> {
    let fields = value.split_ascii_whitespace().collect::<Vec<_>>();
    if fields.len() != 4 {
        bail!("SSH_CONNECTION must contain client address/port and server address/port");
    }
    Ok(SshConnection {
        peer: fields[0].parse()?,
        server: fields[2].parse()?,
        server_port: fields[3].parse()?,
    })
}

/// Detect an sshd ancestor when SSH_CONNECTION was stripped by sudo, env -i,
/// or a wrapper. `None` fails closed because ancestry could not be inspected.
fn ssh_ancestor_present() -> Option<bool> {
    let mut pid = std::process::id();
    let mut visited = HashSet::new();
    for _ in 0..64 {
        if !visited.insert(pid) {
            return None;
        }
        let comm = fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        let comm = comm.trim();
        if comm == "sshd" || comm == "sshd-session" || comm.starts_with("sshd:") {
            return Some(true);
        }
        if pid <= 1 {
            return Some(false);
        }
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        pid = proc_parent_pid(&stat)?;
        if pid == 0 {
            return Some(false);
        }
    }
    None
}

fn proc_parent_pid(stat: &str) -> Option<u32> {
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct FirewallWrapper {
        firewall: FirewallTomlConfig,
    }

    fn request_with_ssh(source: Option<&str>) -> FirewallRequest {
        FirewallRequest {
            backend: FirewallBackend::Nftables,
            state: FirewallState::Enabled,
            default_incoming: FirewallPolicy::Deny,
            default_outgoing: FirewallPolicy::Allow,
            exclusive: false,
            allow_lockout: false,
            rules: vec![FirewallRule {
                name: "ssh".to_string(),
                state: FirewallRuleState::Present,
                direction: FirewallDirection::Incoming,
                action: FirewallAction::Allow,
                port: Some(FirewallPort { start: 22, end: 22 }),
                protocol: Some(FirewallProtocol::Tcp),
                source: source.map(|source| source.parse().unwrap()),
                destination: None,
                interface: None,
            }],
            ssh_connection: Some(SshConnection {
                peer: "203.0.113.10".parse().unwrap(),
                server: "192.0.2.20".parse().unwrap(),
                server_port: 22,
            }),
            inspection: None,
        }
    }

    #[test]
    fn ssh_lockout_guard_accepts_covering_rule() {
        request_with_ssh(Some("203.0.113.0/24"))
            .validate_safety()
            .unwrap();
    }

    #[test]
    fn ssh_lockout_guard_accepts_covering_limit_rule() {
        let mut request = request_with_ssh(Some("203.0.113.0/24"));
        request.rules[0].action = FirewallAction::Limit;
        request.validate_safety().unwrap();
    }

    #[test]
    fn ssh_lockout_guard_rejects_uncovered_peer() {
        let error = request_with_ssh(Some("198.51.100.0/24"))
            .validate_safety()
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("refusing firewall default incoming")
        );
    }

    #[test]
    fn ssh_lockout_guard_rejects_interface_constrained_coverage() {
        let mut request = request_with_ssh(Some("203.0.113.0/24"));
        request.rules[0].interface = Some("eth1".to_string());
        assert!(request.validate_safety().is_err());
    }

    #[test]
    fn ssh_lockout_guard_distinguishes_local_and_stripped_ssh_context() {
        let mut request = request_with_ssh(None);
        request.ssh_connection = None;
        request
            .validate_safety_with_rules(
                &request.rules,
                Some(FirewallBackend::Nftables),
                Some(false),
            )
            .unwrap();
        assert!(
            request
                .validate_safety_with_rules(
                    &request.rules,
                    Some(FirewallBackend::Nftables),
                    Some(true),
                )
                .unwrap_err()
                .to_string()
                .contains("SSH-derived process without SSH_CONNECTION")
        );
        assert!(
            request
                .validate_safety_with_rules(&request.rules, Some(FirewallBackend::Nftables), None)
                .is_err()
        );
    }

    #[test]
    fn ssh_lockout_guard_rejects_earlier_covering_block_rule() {
        let mut request = request_with_ssh(None);
        let mut block = request.rules[0].clone();
        block.name = "block-ssh".to_string();
        block.action = FirewallAction::Deny;
        request.rules.insert(0, block);
        assert!(
            request
                .validate_safety()
                .unwrap_err()
                .to_string()
                .contains("blocking rule 'block-ssh' precedes")
        );

        request.backend = FirewallBackend::Ufw;
        assert!(
            request
                .validate_safety()
                .unwrap_err()
                .to_string()
                .contains("blocking rule 'block-ssh' precedes")
        );
    }

    #[test]
    fn parses_proc_parent_pid_after_complex_process_names() {
        assert_eq!(
            proc_parent_pid("123 (name with ) paren) S 42 1 2 3"),
            Some(42)
        );
    }

    #[test]
    fn layered_config_inherits_scalars_and_merges_rules_by_name() {
        let inherited: FirewallWrapper = toml::from_str(
            r#"
                [firewall]
                backend = "nftables"
                default_incoming = "reject"

                [[firewall.rules]]
                name = "ssh"
                port = 22
                protocol = "tcp"
                action = "allow"
            "#,
        )
        .unwrap();
        let local: FirewallWrapper = toml::from_str(
            r#"
                [firewall]
                state = "disabled"
                exclusive = true

                [[firewall.rules]]
                name = "ssh"
                port = 2222
                protocol = "tcp"
                action = "allow"

                [[firewall.rules]]
                name = "https"
                port = 443
                protocol = "tcp"
                action = "allow"
            "#,
        )
        .unwrap();

        let request = FirewallRequest::from_toml(
            merge_toml_config(inherited.firewall, local.firewall).unwrap(),
        )
        .unwrap();
        assert_eq!(request.backend, FirewallBackend::Nftables);
        assert_eq!(request.state, FirewallState::Disabled);
        assert_eq!(request.default_incoming, FirewallPolicy::Reject);
        assert!(request.exclusive);
        assert_eq!(request.rules.len(), 2);
        assert_eq!(request.rules[0].name, "ssh");
        assert_eq!(request.rules[0].port.unwrap().start, 2222);
        assert_eq!(request.rules[1].name, "https");
    }

    #[test]
    fn effective_request_preserves_undeclared_rules_without_exclusive_ownership() {
        let current = request_with_ssh(None);
        let state = FirewallStateFile {
            backend: FirewallBackend::Nftables,
            digest: "old".to_string(),
            live_fingerprint: None,
            request: current.clone(),
        };
        let mut desired = current;
        desired.rules.clear();
        desired.ssh_connection = None;
        let effective = effective_request(&desired, Some(&state));
        assert_eq!(effective.rules.len(), 1);
        assert_eq!(effective.rules[0].name, "ssh");
    }

    fn port_rule(name: &str, action: FirewallAction, start: u16, end: u16) -> FirewallRule {
        FirewallRule {
            name: name.to_string(),
            state: FirewallRuleState::Present,
            direction: FirewallDirection::Incoming,
            action,
            port: Some(FirewallPort { start, end }),
            protocol: Some(FirewallProtocol::Tcp),
            source: None,
            destination: None,
            interface: None,
        }
    }

    /// A kept allow that overlaps a declared deny must not move ahead of it
    /// when an unrelated rule leaves the config.
    #[test]
    fn kept_rules_never_move_ahead_of_declared_rules() {
        let ssh = request_with_ssh(None).rules.remove(0);
        let deny = port_rule("deny-8000", FirewallAction::Deny, 8000, 8000);
        let allow = port_rule("allow-8000-8010", FirewallAction::Allow, 8000, 8010);
        let extra = port_rule("extra", FirewallAction::Allow, 9000, 9000);
        // the allow was applied first and has since left the config
        let mut recorded = request_with_ssh(None);
        recorded.rules = vec![allow.clone(), ssh.clone(), deny.clone(), extra.clone()];
        let state = FirewallStateFile {
            backend: FirewallBackend::Nftables,
            digest: "old".to_string(),
            live_fingerprint: None,
            request: recorded,
        };
        let mut desired = request_with_ssh(None);
        desired.ssh_connection = None;
        desired.rules = vec![ssh.clone(), deny.clone(), extra.clone()];
        let names = |request: &FirewallRequest| {
            request
                .rules
                .iter()
                .map(|rule| rule.name.clone())
                .collect::<Vec<_>>()
        };
        let effective = effective_request(&desired, Some(&state));
        assert_eq!(
            names(&effective),
            ["ssh", "deny-8000", "extra", "allow-8000-8010"]
        );

        // dropping the unrelated rule leaves the deny ahead of the kept allow
        desired.rules = vec![ssh, deny];
        let state = FirewallStateFile {
            request: effective,
            ..state
        };
        let effective = effective_request(&desired, Some(&state));
        assert_eq!(
            names(&effective),
            ["ssh", "deny-8000", "extra", "allow-8000-8010"]
        );
        let rendered = render_nftables(&effective, "abc", false);
        let position = |comment: &str| rendered.find(comment).unwrap();
        assert!(position("mise:deny-8000") < position("mise:allow-8000-8010"));
        let ufw = effective
            .rules
            .iter()
            .map(render_ufw_rule)
            .map(|args| args.join(" "))
            .collect::<Vec<_>>();
        let index = |comment: &str| ufw.iter().position(|rule| rule.ends_with(comment)).unwrap();
        assert!(index("mise:deny-8000") < index("mise:allow-8000-8010"));
    }

    /// UFW's two rule lists, as the reorder tests model them.
    type UfwModel = [Vec<(String, FirewallRule)>; 2];

    fn ufw_model(rules: &[FirewallRule]) -> UfwModel {
        let mut model = UfwModel::default();
        for rule in rules {
            for (entries, applies) in model.iter_mut().zip(ufw_families(rule)) {
                if applies {
                    entries.push((format!("mise:{}", rule.name), rule.clone()));
                }
            }
        }
        model
    }

    fn ufw_model_layout(model: &UfwModel) -> UfwLayout {
        UfwLayout {
            families: model.clone().map(|entries| {
                entries
                    .into_iter()
                    .map(|(comment, _)| Some(comment))
                    .collect()
            }),
        }
    }

    /// How UFW knows a rule: everything but its comment.
    fn ufw_spec(rule: &FirewallRule) -> Vec<String> {
        render_ufw_rule_with_comment(rule, String::new())
    }

    /// Runs one step the way UFW would, failing where UFW refuses it.
    fn ufw_model_step(model: &mut UfwModel, step: &UfwStep) {
        let families = ufw_families(&step.rule);
        match step.kind {
            UfwStepKind::Copy => {
                let position = step.position.unwrap() - 1;
                let (family, index) = if position <= model[0].len() && families[0] {
                    (0, position)
                } else {
                    (1, position - model[0].len())
                };
                assert!(
                    families[family],
                    "UFW rejects inserting {step:?} at that position"
                );
                assert!(
                    families.iter().filter(|f| **f).count() == 1,
                    "a copy has one family"
                );
                model[family].insert(index, (step.comment.clone(), step.rule.clone()));
            }
            UfwStepKind::Delete | UfwStepKind::Uncopy => {
                let before = model.iter().map(Vec::len).sum::<usize>();
                for entries in model.iter_mut() {
                    entries.retain(|(comment, rule)| {
                        *comment != step.comment || ufw_spec(rule) != ufw_spec(&step.rule)
                    });
                }
                assert!(
                    model.iter().map(Vec::len).sum::<usize>() < before,
                    "{step:?}"
                );
            }
            UfwStepKind::Add => {
                for (entries, applies) in model.iter_mut().zip(families) {
                    assert!(
                        !entries
                            .iter()
                            .any(|(_, rule)| ufw_spec(rule) == ufw_spec(&step.rule)),
                        "UFW would only update the comment of {step:?}"
                    );
                    if applies {
                        entries.push((step.comment.clone(), step.rule.clone()));
                    }
                }
            }
        }
    }

    /// What the first matching rule does with a TCP connection, or the
    /// default deny.
    fn ufw_verdict(model: &UfwModel, source: IpAddr, port: u16) -> FirewallAction {
        let family = usize::from(source.is_ipv6());
        model[family]
            .iter()
            .map(|(_, rule)| rule)
            .find(|rule| {
                rule.protocol
                    .is_none_or(|protocol| protocol == FirewallProtocol::Tcp)
                    && rule
                        .port
                        .is_none_or(|range| (range.start..=range.end).contains(&port))
                    && rule.source.is_none_or(|net| net.contains(&source))
            })
            .map_or(FirewallAction::Deny, |rule| rule.action)
    }

    /// Reorders a model from `current` to `desired` and checks that after
    /// every step each connection gets the verdict it got before or the one
    /// it gets after.
    fn assert_ufw_reorder_never_lapses(current: &[FirewallRule], desired: &[FirewallRule]) {
        let mut model = ufw_model(current);
        let steps = ufw_reorder_steps(&ufw_model_layout(&model), desired).unwrap();
        let wanted = ufw_model(desired);
        let connections = [
            "203.0.113.10",
            "10.0.0.1",
            "200.1.1.1",
            "2001:db8::1",
            "9000::1",
            "fe80::1",
        ]
        .into_iter()
        .map(|source| source.parse::<IpAddr>().unwrap())
        .flat_map(|source| [22, 443, 8000, 8005, 8443, 9000].map(|port| (source, port)))
        .collect::<Vec<_>>();
        let verdicts = |model: &UfwModel| {
            connections
                .iter()
                .map(|(source, port)| ufw_verdict(model, *source, *port))
                .collect::<Vec<_>>()
        };
        let (before, after) = (verdicts(&model), verdicts(&wanted));
        for step in &steps {
            ufw_model_step(&mut model, step);
            for (index, verdict) in verdicts(&model).into_iter().enumerate() {
                assert!(
                    verdict == before[index] || verdict == after[index],
                    "after {:?} {:?}, {:?} gets {verdict:?}",
                    step.kind,
                    step.comment,
                    connections[index]
                );
            }
        }
        assert!(ufw_model_layout(&model).matches(desired), "{model:?}");
        assert_eq!(ufw_model_layout(&model), ufw_model_layout(&wanted));
    }

    fn sourced(mut rule: FirewallRule, source: &str) -> FirewallRule {
        rule.source = Some(source.parse().unwrap());
        rule
    }

    /// Moving a deny ahead of an allow it overlaps must not open its port,
    /// not even between two moves.
    #[test]
    fn ufw_reorder_keeps_a_moving_deny_in_force() {
        let ssh = request_with_ssh(None).rules.remove(0);
        let deny = port_rule("deny-8000", FirewallAction::Deny, 8000, 8000);
        let allow = port_rule("allow-range", FirewallAction::Allow, 8000, 8010);
        assert_ufw_reorder_never_lapses(
            &[deny.clone(), allow.clone(), ssh.clone()],
            &[ssh.clone(), deny.clone(), allow.clone()],
        );
        assert_ufw_reorder_never_lapses(
            &[allow.clone(), ssh.clone(), deny.clone()],
            &[ssh.clone(), deny.clone(), allow.clone()],
        );
        assert_ufw_reorder_never_lapses(&[ssh.clone(), deny.clone()], &[deny, ssh]);
    }

    /// `ufw show added` lists IPv6-only rules last, so their order comes
    /// from UFW's per-family rule files, and copies of them go in the IPv6
    /// list.
    #[test]
    fn ufw_reorder_follows_each_address_family() {
        let ssh = request_with_ssh(None).rules.remove(0);
        let web = port_rule("web", FirewallAction::Allow, 8000, 8000);
        let deny_v6 = sourced(
            port_rule("deny-v6", FirewallAction::Deny, 8000, 8000),
            "2001:db8::/32",
        );
        let current = [ssh.clone(), deny_v6.clone(), web.clone()];
        let desired = [ssh.clone(), web.clone(), deny_v6.clone()];
        let layout = ufw_model_layout(&ufw_model(&current));
        // the names `ufw show added` lists are already in the desired order
        assert_eq!(layout.names(0), ["ssh", "web"]);
        assert!(!layout.matches(&desired));
        assert_ufw_reorder_never_lapses(&current, &desired);

        let https = port_rule("https", FirewallAction::Allow, 443, 443);
        let admin_v6 = sourced(
            port_rule("admin-v6", FirewallAction::Allow, 8443, 8443),
            "2001:db8::/32",
        );
        let v4_only = sourced(
            port_rule("deny-v4", FirewallAction::Deny, 9000, 9000),
            "10.0.0.0/8",
        );
        assert_ufw_reorder_never_lapses(
            &[
                ssh.clone(),
                web.clone(),
                https.clone(),
                admin_v6.clone(),
                v4_only.clone(),
            ],
            &[ssh.clone(), admin_v6, v4_only, web, https],
        );
    }

    #[test]
    fn ufw_reorder_leaves_the_leading_rules_in_order_alone() {
        let ssh = request_with_ssh(None).rules.remove(0);
        let deny = port_rule("deny-8000", FirewallAction::Deny, 8000, 8000);
        let allow = port_rule("allow-range", FirewallAction::Allow, 8000, 8010);
        let extra = port_rule("extra", FirewallAction::Allow, 9000, 9000);
        let current = [ssh.clone(), deny.clone(), allow.clone(), extra.clone()];
        let layout = ufw_model_layout(&ufw_model(&current));
        assert!(ufw_reorder_steps(&layout, &current).unwrap().is_empty());
        let steps = ufw_reorder_steps(&layout, &[ssh, deny, extra, allow]).unwrap();
        assert!(
            steps
                .iter()
                .all(|step| step.name == "extra" || step.name == "allow-range"),
            "{steps:?}"
        );
    }

    #[test]
    fn ufw_copies_split_the_source_or_else_the_destination() {
        let ssh = request_with_ssh(None).rules.remove(0);
        let copies = ufw_copies(&ssh).unwrap();
        let sources = copies
            .iter()
            .map(|(family, copy)| (*family, copy.source.unwrap().to_string()))
            .collect::<Vec<_>>();
        assert_eq!(
            sources,
            [
                (0, "0.0.0.0/1".to_string()),
                (0, "128.0.0.0/1".to_string()),
                (1, "::/1".to_string()),
                (1, "8000::/1".to_string()),
            ]
        );
        let mut host = sourced(ssh.clone(), "203.0.113.10/32");
        host.name = "admin".to_string();
        let copies = ufw_copies(&host).unwrap();
        assert_eq!(copies.len(), 2);
        assert!(copies.iter().all(|(family, copy)| *family == 0
            && copy.source == host.source
            && copy.destination.unwrap().prefix_len() == 1));
        host.destination = Some("192.0.2.20/32".parse().unwrap());
        assert!(ufw_copies(&host).is_none());
        let error = ufw_reorder_steps(
            &ufw_model_layout(&ufw_model(&[ssh.clone(), host.clone()])),
            &[host, ssh],
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("between two single addresses"),
            "{error}"
        );
    }

    #[test]
    fn reads_ufw_rule_order_from_its_rule_files() {
        let dir = tempfile::tempdir().unwrap();
        let tuple = |comment: &str| {
            format!(
                "### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in comment={}\n",
                hex::encode(comment)
            )
        };
        fs::write(
            dir.path().join("user.rules"),
            format!(
                "*filter\n{}### tuple ### allow tcp 25 0.0.0.0/0 any 0.0.0.0/0 in\n{}",
                tuple("mise:ssh"),
                tuple("mise:web")
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("user6.rules"),
            format!("{}{}", tuple("mise:admin-v6"), tuple("mise:ssh")),
        )
        .unwrap();
        let layout = UfwLayout::read(dir.path()).unwrap();
        assert_eq!(
            layout.families[0],
            [
                Some("mise:ssh".to_string()),
                None,
                Some("mise:web".to_string())
            ]
        );
        assert_eq!(layout.names(1), ["admin-v6", "ssh"]);
        assert_eq!(layout.number(1, 0), 4);
    }

    #[test]
    fn ufw_preview_lists_the_moves() {
        let mut request = request_with_ssh(None);
        request.backend = FirewallBackend::Ufw;
        let deny = port_rule("deny-8000", FirewallAction::Deny, 8000, 8000);
        let layout = ufw_model_layout(&ufw_model(&[request.rules[0].clone(), deny.clone()]));
        request.rules.insert(0, deny);
        let commands = effective_preview_commands(&request, FirewallBackend::Ufw, Some(&layout))
            .into_iter()
            .map(|command| command.join(" "))
            .collect::<Vec<_>>();
        assert!(
            commands.iter().any(|command| command
                == "ufw insert 1 deny proto tcp from 0.0.0.0/1 to any port 8000 comment mise-copy:deny-8000"),
            "{commands:#?}"
        );
        assert!(
            commands.contains(
                &"ufw --force delete allow proto tcp from any to any port 22 comment mise:ssh"
                    .to_string()
            )
        );
        assert!(commands.contains(
            &"ufw --force delete deny proto tcp from ::/1 to any port 8000 comment mise-copy:deny-8000"
                .to_string()
        ));
    }

    /// A stand-in for `ufw` that, like UFW 0.36, keeps one rule list per
    /// address family in `user.rules` and `user6.rules`, knows a rule by
    /// everything but its comment, ignores a delete whose comment differs,
    /// and inserts at a position in one family. Adding the rule in `fail`
    /// fails.
    const FAKE_UFW: &str = r#"#!/bin/sh
dir=$(dirname "$0"); touch "$dir/v4" "$dir/v6"
families() {
  addresses=$(printf '%s\n' "$1" | awk '{ for (i = 1; i < NF; i++) if ($i == "from" || $i == "to") print $(i + 1) }')
  case "$addresses" in *:*) echo 6 ;; *.*) echo 4 ;; *) echo 46 ;; esac
}
render() {
  for f in 4 6; do
    out=user.rules; [ $f = 6 ] && out=user6.rules
    while IFS= read -r l; do
      printf '### tuple ### x comment=%s\n' "$(printf '%s' "${l##* comment }" | od -An -tx1 | tr -d ' \n')"
    done < "$dir/v$f" > "$dir/$out"
  done
}
case "$1" in
show) echo "Added user rules (see 'ufw status' for running firewall):"; { cat "$dir/v4"; grep -vxF -f "$dir/v4" "$dir/v6"; } | sed 's/^/ufw /'; exit 0 ;;
status) echo "Status: active"; exit 0 ;;
default|enable) exit 0 ;;
--force)
  if [ "$2" = delete ]; then
    shift 2; line="$*"; found=
    for f in 4 6; do
      if grep -qxF -- "$line" "$dir/v$f"; then grep -vxF -- "$line" "$dir/v$f" > "$dir/t"; mv "$dir/t" "$dir/v$f"; found=1; fi
    done
    [ -n "$found" ] || echo "Could not delete non-existent rule"
  elif [ "$2" = reset ]; then : > "$dir/v4"; : > "$dir/v6"; fi
  render; exit 0 ;;
esac
position=
if [ "$1" = insert ]; then position=$2; shift 2; fi
line="$*"; spec="${line% comment *}"; updated=
for f in 4 6; do
  if awk -v s="$spec comment " 'index($0, s) == 1 { found = 1 } END { exit !found }' "$dir/v$f"; then
    awk -v s="$spec comment " -v l="$line" 'index($0, s) == 1 { print l; next } { print }' "$dir/v$f" > "$dir/t"; mv "$dir/t" "$dir/v$f"; updated=1
  fi
done
if [ -n "$updated" ]; then render; exit 0; fi
if [ -f "$dir/fail" ] && [ "$line" = "$(cat "$dir/fail")" ]; then echo "ERROR: injected failure" >&2; exit 1; fi
families=$(families "$line")
if [ -n "$position" ]; then
  n4=$(wc -l < "$dir/v4")
  if [ "$position" -le "$n4" ]; then f=4; p=$position; else f=6; p=$((position - n4)); fi
  [ "$families" = "$f" ] || { echo "ERROR: Invalid position '$position'" >&2; exit 1; }
  awk -v p="$p" -v l="$line" 'NR == p { print l } { print } END { if (NR < p) print l }' "$dir/v$f" > "$dir/t"; mv "$dir/t" "$dir/v$f"
else
  case "$families" in *4*) echo "$line" >> "$dir/v4" ;; esac
  case "$families" in *6*) echo "$line" >> "$dir/v6" ;; esac
fi
render
"#;

    #[test]
    fn a_failed_ufw_move_keeps_the_rules_in_force_and_the_next_apply_converges() {
        let dir = tempfile::tempdir().unwrap();
        let ufw = dir.path().join("ufw");
        fs::write(&ufw, FAKE_UFW).unwrap();
        fs::set_permissions(&ufw, fs::Permissions::from_mode(0o755)).unwrap();
        let comments = |family: usize| {
            UfwLayout::read(dir.path()).unwrap().families[family]
                .iter()
                .map(|comment| comment.clone().unwrap())
                .collect::<Vec<_>>()
        };
        let mut request = request_with_ssh(None);
        let deny = port_rule("deny-8000", FirewallAction::Deny, 8000, 8000);
        request.rules.push(deny.clone());
        apply_ufw(&ufw, dir.path(), &request).unwrap();
        assert_eq!(comments(0), ["mise:ssh", "mise:deny-8000"]);
        assert_eq!(comments(1), ["mise:ssh", "mise:deny-8000"]);

        // moving the deny ahead of ssh fails after both were deleted
        request.rules.reverse();
        fs::write(dir.path().join("fail"), render_ufw_rule(&deny).join(" ")).unwrap();
        let error = apply_ufw(&ufw, dir.path(), &request).unwrap_err();
        assert!(
            format!("{error:#}").contains("UFW rule 'deny-8000' was deleted"),
            "{error:#}"
        );
        // the copies keep the deny and the SSH allow in force
        for family in 0..2 {
            assert_eq!(
                comments(family),
                [
                    "mise-copy:deny-8000",
                    "mise-copy:deny-8000",
                    "mise-copy:ssh",
                    "mise-copy:ssh"
                ]
            );
        }

        fs::remove_file(dir.path().join("fail")).unwrap();
        apply_ufw(&ufw, dir.path(), &request).unwrap();
        for family in 0..2 {
            assert_eq!(comments(family), ["mise:deny-8000", "mise:ssh"]);
        }
        assert!(UfwLayout::read(dir.path()).unwrap().matches(&request.rules));
    }

    #[test]
    fn nftables_rules_are_isolated_and_allow_before_default_policy() {
        let request = request_with_ssh(None);
        let rendered = render_nftables(&request, "abc", false);
        assert!(rendered.contains("add table inet mise_bootstrap"));
        assert!(rendered.contains("policy drop"));
        assert!(rendered.contains("tcp dport 22 accept comment \"mise:ssh\""));
        assert!(rendered.contains("mise-bootstrap:abc"));
    }

    #[test]
    fn nftables_unit_starts_before_the_network_without_default_dependencies() {
        let unit = render_nftables_unit(Path::new("/usr/sbin/nft"));
        for line in [
            "DefaultDependencies=no",
            "After=local-fs.target",
            "Before=network-pre.target shutdown.target",
            "Conflicts=shutdown.target",
        ] {
            assert!(unit.lines().any(|candidate| candidate == line), "{line}");
        }
    }

    #[test]
    fn nftables_unit_is_not_current_until_systemd_reloads_it() {
        let dir = tempfile::tempdir().unwrap();
        let nft = Path::new("/usr/sbin/nft");
        let unit = dir.path().join("unit");
        fs::write(&unit, render_nftables_unit(nft)).unwrap();
        let systemctl = |answer: &str| {
            let path = dir.path().join(format!("systemctl-{answer}"));
            fs::write(&path, format!("#!/bin/sh\necho {answer}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        assert!(unit_current(&unit, nft, &systemctl("no")));
        assert!(!unit_current(&unit, nft, &systemctl("yes")));
        fs::write(&unit, "[Unit]\n").unwrap();
        assert!(!unit_current(&unit, nft, &systemctl("no")));
    }

    #[test]
    fn parses_documented_firewall_config() {
        let parsed: FirewallWrapper = toml::from_str(
            r#"
                [firewall]
                backend = "auto"
                state = "enabled"
                default_incoming = "deny"
                default_outgoing = "allow"
                allow_lockout = true

                [[firewall.rules]]
                name = "web"
                port = "8000-8010"
                protocol = "tcp"
                source = "2001:db8::/32"
                action = "limit"
            "#,
        )
        .unwrap();
        let request = FirewallRequest::from_toml(parsed.firewall).unwrap();
        assert_eq!(request.rules.len(), 1);
        assert_eq!(
            request.rules[0].port,
            Some(FirewallPort {
                start: 8000,
                end: 8010
            })
        );
        assert_eq!(
            request.rules[0].source,
            Some("2001:db8::/32".parse().unwrap())
        );
        assert_eq!(request.rules[0].action, FirewallAction::Limit);
    }

    #[test]
    fn rejects_duplicate_names_and_ports_without_protocols() {
        let duplicate: FirewallWrapper = toml::from_str(
            r#"
                [firewall]
                [[firewall.rules]]
                name = "web"
                [[firewall.rules]]
                name = "web"
            "#,
        )
        .unwrap();
        assert!(FirewallRequest::from_toml(duplicate.firewall).is_err());

        let missing_protocol: FirewallWrapper = toml::from_str(
            r#"
                [firewall]
                [[firewall.rules]]
                name = "web"
                port = 443
            "#,
        )
        .unwrap();
        assert!(FirewallRequest::from_toml(missing_protocol.firewall).is_err());
    }

    #[test]
    fn renders_backend_native_actions() {
        let mut request = request_with_ssh(None);
        request.rules[0].action = FirewallAction::Deny;
        assert!(render_nftables_rule(&request.rules[0], 0)[0].contains(" drop comment"));
        assert!(render_firewalld_rule(&request.rules[0]).ends_with(" drop"));
        assert_eq!(render_ufw_rule(&request.rules[0])[0], "deny");
    }

    #[test]
    fn renders_per_source_connection_limits() {
        let mut request = request_with_ssh(None);
        request.rules[0].action = FirewallAction::Limit;

        assert_eq!(render_ufw_rule(&request.rules[0])[0], "limit");
        let rendered = render_nftables_rule(&request.rules[0], 0);
        assert_eq!(rendered.len(), 3);
        assert!(rendered[0].contains("meter mise_limit_0_ip"));
        assert!(rendered[0].contains("ip saddr timeout 30s"));
        assert!(rendered[1].contains("meter mise_limit_0_ip6"));
        assert!(rendered[1].contains("ip6 saddr timeout 30s"));
        assert!(rendered[2].ends_with("accept comment \"mise:ssh\""));

        request.rules[0].source = Some("203.0.113.0/24".parse().unwrap());
        let rendered = render_nftables_rule(&request.rules[0], 0);
        assert_eq!(rendered.len(), 2);
        assert!(rendered[0].contains("meter mise_limit_0_ip"));
        assert!(!rendered[0].contains("ip6 saddr"));
    }

    #[test]
    fn renders_ufw_interface_rules_with_explicit_direction() {
        let mut rule = request_with_ssh(None).rules.remove(0);
        rule.name = "tailnet".to_string();
        rule.port = None;
        rule.protocol = None;
        rule.interface = Some("tailscale0".to_string());

        for action in [
            FirewallAction::Allow,
            FirewallAction::Limit,
            FirewallAction::Deny,
            FirewallAction::Reject,
        ] {
            rule.action = action;
            for (direction, token) in [
                (FirewallDirection::Incoming, "in"),
                (FirewallDirection::Outgoing, "out"),
            ] {
                rule.direction = direction;
                for comment in ["mise:tailnet", "mise-transition:a1B2c3D4:tailnet"] {
                    assert_eq!(
                        render_ufw_rule_with_comment(&rule, comment.to_string()),
                        [
                            action.ufw(),
                            token,
                            "on",
                            "tailscale0",
                            "from",
                            "any",
                            "to",
                            "any",
                            "comment",
                            comment,
                        ]
                    );
                }
                let canonical = shell_words::split(&format!(
                    "{} {token} on tailscale0 comment 'mise:tailnet'",
                    action.ufw()
                ))
                .unwrap();
                assert!(ufw_rule_matches(&canonical, &rule));
            }
        }
    }

    #[test]
    fn matches_ufw_canonical_rule_output_semantically() {
        let request = request_with_ssh(None);
        let compact = shell_words::split("allow 22/tcp comment 'mise:ssh'").unwrap();
        assert!(ufw_rule_matches(&compact, &request.rules[0]));

        let mut outgoing = request.rules[0].clone();
        outgoing.name = "dns".to_string();
        outgoing.direction = FirewallDirection::Outgoing;
        outgoing.protocol = Some(FirewallProtocol::Udp);
        outgoing.port = Some(FirewallPort { start: 53, end: 53 });
        outgoing.source = None;
        outgoing.destination = Some("1.1.1.1/32".parse().unwrap());
        let expanded =
            shell_words::split("allow out to 1.1.1.1 port 53 proto udp comment 'mise:dns'")
                .unwrap();
        assert!(ufw_rule_matches(&expanded, &outgoing));
    }

    #[test]
    fn matches_ufw_rule_with_cidr_endpoints() {
        let mut rule = request_with_ssh(None).rules[0].clone();
        rule.name = "k3s-pods".to_string();
        rule.protocol = None;
        rule.port = None;
        rule.interface = Some("cni0".to_string());
        rule.source = Some("10.42.0.0/16".parse().unwrap());
        let tokens =
            shell_words::split("allow in on cni0 from 10.42.0.0/16 comment 'mise:k3s-pods'")
                .unwrap();
        assert!(ufw_rule_matches(&tokens, &rule));

        rule.source = None;
        rule.interface = None;
        rule.destination = Some("10.43.0.0/16".parse().unwrap());
        rule.protocol = Some(FirewallProtocol::Tcp);
        rule.port = Some(FirewallPort {
            start: 443,
            end: 443,
        });
        let tokens =
            shell_words::split("allow to 10.43.0.0/16 443/tcp comment 'mise:k3s-pods'").unwrap();
        assert!(ufw_rule_matches(&tokens, &rule));

        rule.source = Some("10.42.0.0/16".parse().unwrap());
        let tokens = shell_words::split(
            "allow from 10.42.0.0/16 to 10.43.0.0/16 443/tcp comment 'mise:k3s-pods'",
        )
        .unwrap();
        assert!(ufw_rule_matches(&tokens, &rule));

        rule.protocol = None;
        rule.port = None;
        let tokens =
            shell_words::split("allow from 10.42.0.0/16 to 10.43.0.0/16 comment 'mise:k3s-pods'")
                .unwrap();
        assert!(ufw_rule_matches(&tokens, &rule));

        let tokens = shell_words::split(
            "allow from 10.42.0.0/16 to 10.43.0.0/16 443/tcp comment 'mise:k3s-pods'",
        )
        .unwrap();
        assert!(!ufw_rule_matches(&tokens, &rule));
    }

    #[test]
    fn commands_run_with_a_c_locale() {
        let command = c_locale_command(Path::new("ufw"));
        let envs = command
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.map(ToOwned::to_owned)))
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            envs[std::ffi::OsStr::new("LC_ALL")].as_deref(),
            Some("C".as_ref())
        );
        // `None` means the variable is removed from the child's environment.
        assert_eq!(envs[std::ffi::OsStr::new("LANGUAGE")], None);
    }

    #[test]
    fn matches_ufw_managed_rules_in_any_listed_order() {
        let mut request = request_with_ssh(None);
        let mut denied = request.rules[0].clone();
        denied.name = "blocked-ssh".to_string();
        denied.action = FirewallAction::Deny;
        request.rules.push(denied);

        let declared = request
            .rules
            .iter()
            .map(render_ufw_rule)
            .collect::<Vec<_>>();
        assert!(ufw_managed_rules_match(&declared, &request.rules));

        // `ufw show added` does not give UFW's order; UfwLayout checks it
        let reversed = declared.into_iter().rev().collect::<Vec<_>>();
        assert!(ufw_managed_rules_match(&reversed, &request.rules));
        assert!(!ufw_managed_rules_match(&reversed[1..], &request.rules));
    }

    #[test]
    fn recognizes_recoverable_ufw_transition_rules() {
        assert!(ufw_owned_comment("mise:ssh"));
        assert!(ufw_owned_comment("mise-copy:ssh"));
        assert!(ufw_owned_comment("mise-transition:a1B2c3D4:ssh"));
        assert!(!ufw_owned_comment("mise-transition:short:ssh"));
        assert!(!ufw_owned_comment("mise-transition:a1B2c3D4:../ssh"));

        let request = request_with_ssh(None);
        let transition = vec![render_ufw_rule_with_comment(
            &request.rules[0],
            "mise-transition:a1B2c3D4:ssh".to_string(),
        )];
        assert!(!ufw_managed_rules_match(&transition, &request.rules));
    }

    #[test]
    fn renders_reject_defaults_as_terminal_nft_rules() {
        let mut request = request_with_ssh(None);
        request.default_incoming = FirewallPolicy::Reject;
        request.default_outgoing = FirewallPolicy::Reject;
        let rendered = render_nftables(&request, "abc", false);
        assert!(rendered.contains("add rule inet mise_bootstrap input reject"));
        assert!(rendered.contains("add rule inet mise_bootstrap output reject"));
    }

    #[test]
    fn explicit_absence_removes_a_previously_managed_rule() {
        let current = request_with_ssh(None);
        let state = FirewallStateFile {
            backend: FirewallBackend::Nftables,
            digest: "old".to_string(),
            live_fingerprint: None,
            request: current.clone(),
        };
        let mut desired = current;
        desired.ssh_connection = None;
        desired.rules[0].state = FirewallRuleState::Absent;
        let effective = effective_request(&desired, Some(&state));
        assert!(effective.rules.is_empty());
    }

    #[test]
    fn absent_parent_makes_nested_rules_absent_in_the_plan() {
        let mut request = request_with_ssh(None);
        request.state = FirewallState::Absent;
        request.ssh_connection = None;
        request.inspection = Some(FirewallInspection {
            backend: Some(FirewallBackend::Nftables),
            managed: false,
            exact: true,
            active: false,
            reason: None,
            current_rules: Some(vec![]),
            preview: None,
        });
        let plans = request.plans();
        assert!(plans.iter().all(|plan| plan.action == ResourceAction::Noop));
        assert_eq!(plans[0].current, "absent");
        assert_eq!(plans[1].desired, "absent");
    }

    #[test]
    fn live_drift_marks_rule_status_unknown() {
        let mut request = request_with_ssh(None);
        request.inspection = Some(FirewallInspection {
            backend: Some(FirewallBackend::Nftables),
            managed: true,
            exact: false,
            active: true,
            reason: None,
            current_rules: None,
            preview: None,
        });

        let plans = request.plans();
        assert_eq!(plans[0].action, ResourceAction::Update);
        assert_eq!(plans[1].action, ResourceAction::Unknown);
        assert!(plans[1].current.contains("live firewall differs"));
        assert!(!firewall_change_is_unsafe(&plans));
    }

    #[test]
    fn unavailable_firewall_inspection_remains_unsafe_to_apply() {
        let mut request = request_with_ssh(None);
        request.inspection = Some(FirewallInspection {
            backend: None,
            managed: false,
            exact: false,
            active: false,
            reason: Some("firewall backend unavailable".to_string()),
            current_rules: None,
            preview: None,
        });

        let plans = request.plans();
        assert_eq!(plans[0].action, ResourceAction::Unknown);
        assert!(firewall_change_is_unsafe(&plans));
    }

    #[test]
    fn verified_saved_rules_keep_precise_rule_updates() {
        let mut request = request_with_ssh(None);
        let current_rules = request.rules.clone();
        request.rules[0].port = Some(FirewallPort {
            start: 2222,
            end: 2222,
        });
        request.inspection = Some(FirewallInspection {
            backend: Some(FirewallBackend::Nftables),
            managed: true,
            exact: false,
            active: true,
            reason: None,
            current_rules: Some(current_rules),
            preview: None,
        });

        let plans = request.plans();
        assert_eq!(plans[0].action, ResourceAction::Update);
        assert_eq!(plans[1].action, ResourceAction::Update);
        assert!(!plans[1].current.contains("unknown"));
    }

    #[test]
    fn backend_capability_mismatches_fail_closed() {
        let mut request = request_with_ssh(None);
        request.rules[0].interface = Some("eth0".to_string());
        assert!(validate_backend_request(&request, FirewallBackend::Firewalld).is_err());
        request.rules[0].interface = None;
        request.rules[0].protocol = Some(FirewallProtocol::Sctp);
        assert!(validate_backend_request(&request, FirewallBackend::Ufw).is_err());

        request.rules[0].action = FirewallAction::Limit;
        request.rules[0].protocol = Some(FirewallProtocol::Tcp);
        assert!(validate_backend_request(&request, FirewallBackend::Nftables).is_ok());
        assert!(validate_backend_request(&request, FirewallBackend::Ufw).is_ok());
        assert!(validate_backend_request(&request, FirewallBackend::Firewalld).is_err());

        request.rules[0].direction = FirewallDirection::Outgoing;
        assert!(validate_backend_request(&request, FirewallBackend::Nftables).is_err());
    }

    #[test]
    fn backend_capability_checks_include_inherited_state_rules() {
        let mut inherited = request_with_ssh(None);
        inherited.rules[0].interface = Some("eth0".to_string());
        let state = FirewallStateFile {
            backend: FirewallBackend::Firewalld,
            digest: "old".to_string(),
            live_fingerprint: None,
            request: inherited,
        };
        let mut desired = request_with_ssh(None);
        desired.rules.clear();
        desired.ssh_connection = None;
        let effective = effective_request(&desired, Some(&state));

        assert!(validate_backend_request(&desired, FirewallBackend::Firewalld).is_ok());
        assert!(
            validate_effective_backend_request(&desired, &effective, FirewallBackend::Firewalld)
                .is_err()
        );
    }

    #[test]
    fn lockout_risk_is_reported_as_unknown_and_refused_on_apply() {
        // The declared allow does not cover the SSH peer.
        let mut request = request_with_ssh(Some("198.51.100.0/24"));
        assert!(request.validate_safety().is_err());

        // Read-only paths report it without elevating to inspect it.
        inspect_request(&mut request).unwrap();
        let inspection = request.inspection.as_ref().unwrap();
        assert!(inspection.backend.is_none());
        assert!(
            inspection
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("no incoming TCP allow rule covers"))
        );
        let plans = request.plans();
        assert_eq!(plans[0].action, ResourceAction::Unknown);
        assert!(
            plans[0]
                .current
                .contains("no incoming TCP allow rule covers")
        );
        assert_eq!(plans[1].action, ResourceAction::Unknown);
        assert!(firewall_change_is_unsafe(&plans));
        apply(&request, true, true).unwrap();

        let error = apply(&request, false, true).unwrap_err().to_string();
        assert!(
            error.contains("no incoming TCP allow rule covers"),
            "{error}"
        );
        assert!(validate_request(&request).is_err());
    }

    #[test]
    fn ufw_preview_lists_exclusive_reset_and_default_policies() {
        let mut request = request_with_ssh(None);
        request.backend = FirewallBackend::Ufw;
        request.exclusive = true;
        let commands = effective_preview_commands(&request, FirewallBackend::Ufw, None)
            .into_iter()
            .map(|command| command.join(" "))
            .collect::<Vec<_>>();
        assert_eq!(commands[0], "ufw --force reset");
        assert!(commands[1].starts_with("ufw allow"), "{commands:?}");
        assert_eq!(
            commands[2..],
            [
                "ufw default deny incoming",
                "ufw default allow outgoing",
                "ufw --force enable",
            ]
        );

        request.exclusive = false;
        let commands = effective_preview_commands(&request, FirewallBackend::Ufw, None);
        assert!(!commands.contains(&vec![
            "ufw".to_string(),
            "--force".to_string(),
            "reset".to_string()
        ]));
    }

    #[test]
    fn dry_run_preview_comes_from_the_elevated_inspection() {
        // A non-root dry run cannot read the 0600 state file, so the preview
        // must come from the inspection rather than from `read_state`.
        let mut request = request_with_ssh(None);
        let preview = vec![vec![
            "ufw".to_string(),
            "--force".to_string(),
            "reset".to_string(),
        ]];
        request.inspection = Some(FirewallInspection {
            backend: Some(FirewallBackend::Ufw),
            managed: true,
            exact: false,
            active: true,
            reason: None,
            current_rules: None,
            preview: Some(preview.clone()),
        });
        assert_eq!(preview_commands(&request).unwrap(), preview.as_slice());
        apply(&request, true, true).unwrap();

        request.inspection.as_mut().unwrap().preview = None;
        assert!(preview_commands(&request).is_err());
    }
}
