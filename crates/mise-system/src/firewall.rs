use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use indexmap::IndexMap;
use ipnet::IpNet;
use jdx_err::{Context, Result, bail, err};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourcePlan};
pub use mise_config::firewall::{
    FirewallAction, FirewallBackend, FirewallDirection, FirewallPolicy, FirewallPortToml,
    FirewallProtocol, FirewallRuleState, FirewallRuleTomlConfig, FirewallState, FirewallTomlConfig,
};

const STATE_PATH: &str = "/var/lib/mise/bootstrap/firewall.json";
/// Held for a whole apply, so that two applies never interleave their steps.
const LOCK_PATH: &str = "/var/lib/mise/bootstrap/firewall.lock";
/// Lists, one per line, the backends' own boot units that were not enabled
/// until mise enabled them, so that removing the firewall disables them
/// again. A unit is added before the apply that enables it, so a failed apply
/// cannot lose it, and stays until it is disabled.
const ENABLED_UNIT_PATH: &str = "/var/lib/mise/bootstrap/firewall-enabled-unit";
const NFT_TABLE: &str = "mise_bootstrap";
const NFT_STATELESS_LIST_ARGS: [&str; 5] = ["--stateless", "list", "table", "inet", NFT_TABLE];
const NFT_RULES_PATH: &str = "/etc/mise/bootstrap/firewall.nft";
const NFT_UNIT: &str = "mise-bootstrap-firewall.service";
const NFT_UNIT_PATH: &str = "/etc/systemd/system/mise-bootstrap-firewall.service";
const UFW_UNIT: &str = "ufw.service";
const FIREWALLD_UNIT: &str = "firewalld.service";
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
    /// The systemd unit that loads the backend's rules at boot
    #[serde(default)]
    unit: Option<BootUnitState>,
    /// Rules mise applied earlier and keeps on record that the request does
    /// not name, from the root-only state file
    #[serde(default)]
    undeclared_rules: Vec<FirewallRule>,
}

/// The state of the systemd unit that loads a backend's rules at boot.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct BootUnitState {
    name: String,
    /// `ActiveState`, such as `active`, `inactive` or `failed`
    active: String,
    /// `UnitFileState`, such as `enabled` or `disabled`
    enabled: String,
}

impl BootUnitState {
    fn running(&self) -> bool {
        self.active == "active"
    }

    /// Only a persistent `enabled` counts: `enabled-runtime` lasts until the
    /// next reboot, and a masked unit never starts.
    fn starts_at_boot(&self) -> bool {
        self.enabled == "enabled"
    }

    /// Whether `systemctl` reported both states.
    fn known(&self) -> bool {
        self.active != "unknown" && self.enabled != "unknown"
    }

    fn masked(&self) -> bool {
        matches!(self.enabled.as_str(), "masked" | "masked-runtime")
    }

    fn describe(&self) -> String {
        format!("{} {}, {}", self.name, self.active, self.enabled)
    }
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
    if config.config_files().values().any(|cf| {
        cf.bootstrap_config()
            .is_some_and(|bootstrap| bootstrap.windows.firewall.is_some())
    }) {
        warn_once!("ignoring [bootstrap.windows.firewall] on non-Windows host");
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

/// The status row for a firewall an earlier apply left on record, for when
/// no config has a `[bootstrap.linux.firewall]` section: mise keeps that
/// firewall and its rules but has no declaration to compare them with.
pub fn recorded_without_config_plans() -> Vec<ResourcePlan> {
    recorded_without_config_plans_at(Path::new(STATE_PATH))
}

/// A record mise cannot look for, such as one behind a directory only root
/// can enter, is reported as unknown rather than as no record.
fn recorded_without_config_plans_at(path: &Path) -> Vec<ResourcePlan> {
    let (current, action) = match path.try_exists() {
        Ok(false) => return vec![],
        Ok(true) => (RECORDED_WITHOUT_CONFIG.to_string(), ResourceAction::Noop),
        Err(error) => (
            format!(
                "unknown: cannot check {} for a firewall kept on record ({error}); run status as root",
                path.display()
            ),
            ResourceAction::Unknown,
        ),
    };
    vec![ResourcePlan::new(
        ResourceId::new("firewall", "linux"),
        current,
        "not declared",
        action,
    )]
}

/// What status says about a firewall on record that no config declares.
const RECORDED_WITHOUT_CONFIG: &str = "applied by an earlier run and kept on record, but no [bootstrap.linux.firewall] declares it; declare it again to see its rules, or set state = \"absent\" to remove it";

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
            unit: None,
            undeclared_rules: vec![],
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
            unit: None,
            undeclared_rules: vec![],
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
                unit: None,
                undeclared_rules: vec![],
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
            // Nothing is on record, but a unit, rules file or table left
            // behind would load the rules again at boot, or a boot unit mise
            // enabled is still enabled.
            Some(_) if self.state == FirewallState::Absent => (
                "left behind by an earlier apply".to_string(),
                ResourceAction::Remove,
            ),
            Some(_) => ("unmanaged".to_string(), ResourceAction::Create),
        };
        let current = match inspection.and_then(|inspection| inspection.unit.as_ref()) {
            Some(unit) => format!("{current}; {}", unit.describe()),
            None => current,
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
        // A rule removed from the config stays on record, and in force while
        // the firewall is enabled, until it is removed explicitly, so it is
        // listed even though no config names it.
        let removes_undeclared = self.exclusive || self.state == FirewallState::Absent;
        let desired = |rule: &FirewallRule| match self.state {
            // Disabling only drops rules from the record or keeps them there;
            // removing one takes an enabled apply.
            FirewallState::Disabled if !removes_undeclared => format!(
                "kept on record, not enforced while the firewall is disabled; once it is enabled again, remove it with name = \"{}\" and state = \"absent\", or set exclusive = true",
                rule.name
            ),
            _ if !removes_undeclared => format!(
                "kept because the firewall is not exclusive; remove it with name = \"{}\" and state = \"absent\", or set exclusive = true",
                rule.name
            ),
            // A disabled exclusive firewall only drops the rule from mise's
            // record: disabling UFW keeps its rules, and the other backends
            // already removed mise's rules when they were disabled.
            FirewallState::Disabled if backend == FirewallBackend::Ufw => {
                "dropped from mise's record; disabled UFW keeps it in its own rules".to_string()
            }
            FirewallState::Disabled => {
                "dropped from mise's record; the disabled firewall does not enforce it".to_string()
            }
            FirewallState::Enabled | FirewallState::Absent => "absent".to_string(),
        };
        for rule in inspection
            .map(|inspection| inspection.undeclared_rules.as_slice())
            .unwrap_or_default()
        {
            // The rule comes from the record, so an apply acts on it even
            // when the live firewall cannot be checked against the record:
            // an enabled apply applies it again, and any apply that removes
            // undeclared rules removes it. A disabled apply leaves it alone.
            // An inspection that failed leaves it unknown, like the firewall,
            // and one that found the whole policy in force verified it too.
            let failed = inspection.is_some_and(|inspection| inspection.reason.is_some());
            let converged = inspection.is_some_and(|inspection| inspection.exact);
            let action = if failed {
                ResourceAction::Unknown
            } else if removes_undeclared {
                ResourceAction::Remove
            } else if unknown_rule_state.is_some()
                && self.state == FirewallState::Enabled
                && !converged
            {
                ResourceAction::Update
            } else {
                ResourceAction::Noop
            };
            let current = match unknown_rule_state {
                Some(reason) => format!(
                    "{}; not declared, live state unknown: {reason}",
                    rule.describe()
                ),
                None if removes_undeclared => format!("{}; not declared", rule.describe()),
                None => format!("{}; not declared, kept on record", rule.describe()),
            };
            plans.push(ResourcePlan::new(
                ResourceId::new("firewall-rule", &rule.name),
                current,
                desired(rule),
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
            // a preview line that is not a command says why the apply fails
            if let [note] = command.as_slice()
                && let Some(reason) = note.strip_prefix(PREVIEW_NOTE)
            {
                miseprintln!("would fail: {reason}");
            } else {
                miseprintln!("would run {}", shell_words::join(command));
            }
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
    if mise_ui::prompt::should_ask(yes)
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
    let _lock = mise_util::lock_file::LockFile::at(Path::new(LOCK_PATH)).lock()?;
    apply_privileged(&request)
}

fn inspect_privileged(request: &FirewallRequest) -> FirewallInspection {
    // a record that cannot be read leaves both the firewall and the rules it
    // keeps unknown, so an apply refuses before it changes anything
    let state = match read_state() {
        Ok(state) => state,
        Err(error) => {
            return FirewallInspection {
                backend: None,
                managed: true,
                exact: false,
                active: false,
                reason: Some(format!("{error:#}")),
                current_rules: None,
                preview: None,
                unit: None,
                undeclared_rules: vec![],
            };
        }
    };
    let listed_units = match enabled_units(Path::new(ENABLED_UNIT_PATH)) {
        Ok(units) => units,
        Err(error) => {
            return FirewallInspection {
                backend: None,
                managed: true,
                exact: false,
                active: false,
                reason: Some(format!("{error:#}")),
                current_rules: None,
                preview: None,
                unit: None,
                undeclared_rules: undeclared_rules(request, state.as_ref()),
            };
        }
    };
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
                unit: None,
                undeclared_rules: undeclared_rules(request, state.as_ref()),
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
            unit: None,
            undeclared_rules: undeclared_rules(request, state.as_ref()),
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
            unit: None,
            undeclared_rules: undeclared_rules(request, state.as_ref()),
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
    let unit = boot_unit_state(backend);
    let no_nftables_leftover = backend == FirewallBackend::Nftables || !nftables_leftover();
    let exact = unit_matches(backend, request.state, unit.as_ref())
        && match request.state {
            // a leftover nftables unit or table from an apply that never
            // saved its record loads the rules again at boot, whichever
            // backend is in use now
            // and so does a boot unit mise enabled that is not disabled yet
            FirewallState::Absent => !managed && !nftables_leftover() && listed_units.is_empty(),
            FirewallState::Disabled => {
                no_nftables_leftover
                    && !other_units_listed(backend, &listed_units)
                    && state.as_ref().is_some_and(|state| {
                        state.backend == backend
                            && state.digest == expected_digest
                            && !active
                            && live_matches
                    })
            }
            FirewallState::Enabled => {
                no_nftables_leftover
                    && !other_units_listed(backend, &listed_units)
                    && state.as_ref().is_some_and(|state| {
                        state.backend == backend
                            && state.digest == expected_digest
                            && active
                            && live_matches
                    })
                    && (backend != FirewallBackend::Nftables || nftables_unit_current())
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
            unit.as_ref(),
            (backend == FirewallBackend::Ufw && !effective.exclusive)
                .then(|| ufw_preview_layout(&effective.rules))
                .as_ref(),
        )),
        unit,
        undeclared_rules: undeclared_rules(request, state.as_ref()),
    }
}

/// The rules on record that the request does not name. Without `exclusive`
/// an apply keeps them; with it, or with `state = "absent"`, it removes them.
fn undeclared_rules(
    request: &FirewallRequest,
    state: Option<&FirewallStateFile>,
) -> Vec<FirewallRule> {
    let declared = request
        .rules
        .iter()
        .map(|rule| rule.name.as_str())
        .collect::<HashSet<_>>();
    state
        .map(|state| {
            state
                .request
                .rules
                .iter()
                .filter(|rule| {
                    rule.state == FirewallRuleState::Present
                        && !declared.contains(rule.name.as_str())
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn apply_privileged(request: &FirewallRequest) -> Result<()> {
    let state = read_state()?;
    let backend = resolve_backend(request.backend, state.as_ref())?;
    validate_backend_request(request, backend)?;
    let effective = effective_request(request, state.as_ref());
    validate_effective_backend_request(request, &effective, backend)?;
    // refuse an apply that would fail before a switch removes the old
    // backend's rules, so a refused switch leaves them in force
    let digest = request_digest(&effective, backend)?;
    let nftables = (backend == FirewallBackend::Nftables
        && request.state != FirewallState::Absent
        && effective.state == FirewallState::Enabled)
        .then(|| nftables_preflight(&effective, &digest))
        .transpose()?;
    let switching = state.as_ref().is_some_and(|state| state.backend != backend);
    if request.state != FirewallState::Absent && backend != FirewallBackend::Nftables {
        package_backend_preflight(backend, &effective, switching)?;
    }
    // record a unit that does not start at boot until this apply enables it
    // before removing the previous backend, so a failed write leaves the old
    // firewall in force
    if request.state != FirewallState::Absent
        && effective.state == FirewallState::Enabled
        && backend != FirewallBackend::Nftables
        && let Some(unit) = boot_unit_state(backend)
        && unit.known()
        && !unit.starts_at_boot()
        && unit.enabled != "not-found"
    {
        record_enabled_unit(Path::new(ENABLED_UNIT_PATH), &unit.name)?;
    }
    if let Some(state) = &state
        && state.backend != backend
    {
        // with `state = "absent"`, a unit that will not stop is an error
        // rather than a warning, as for the backend named in the config
        let removal = if request.state == FirewallState::Absent {
            Removal::Absent
        } else {
            Removal::Switch
        };
        remove_backend(state.backend, removal)?;
        if let Err(error) =
            restore_boot_units(Path::new(ENABLED_UNIT_PATH), boot_unit(state.backend))
        {
            warn!("{error:#}");
        }
    }
    if request.state == FirewallState::Absent {
        remove_backend(backend, Removal::Absent)?;
        if backend != FirewallBackend::Nftables && nftables_leftover() {
            remove_nftables(Removal::Absent)?;
        }
        // the firewall is gone, so every unit mise enabled for it goes back
        restore_boot_units(Path::new(ENABLED_UNIT_PATH), None)?;
        remove_state()?;
        return Ok(());
    }
    match effective.state {
        FirewallState::Enabled => apply_backend(backend, &effective, &digest, nftables)?,
        FirewallState::Disabled => disable_backend(backend)?,
        FirewallState::Absent => unreachable!(),
    }
    let live_fingerprint = if effective.state == FirewallState::Enabled {
        backend_live_fingerprint(backend, &digest)?
    } else {
        None
    };
    // an unrecorded nftables apply, or a unit mise enabled for another
    // backend before stopping early, goes once this backend is in place
    if backend != FirewallBackend::Nftables && nftables_leftover() {
        remove_nftables(Removal::Switch)?;
    }
    for other in PACKAGE_UNIT_BACKENDS {
        if other != backend
            && let Err(error) = restore_boot_units(Path::new(ENABLED_UNIT_PATH), boot_unit(other))
        {
            warn!("{error:#}");
        }
    }
    write_state(&FirewallStateFile {
        backend,
        digest,
        live_fingerprint,
        request: effective,
    })
}

/// The backends whose boot unit their package ships, which mise may enable.
const PACKAGE_UNIT_BACKENDS: [FirewallBackend; 2] =
    [FirewallBackend::Ufw, FirewallBackend::Firewalld];

/// Whether `listed` still holds a unit mise enabled for a backend other than
/// `backend`, which an apply that stopped early can leave enabled.
fn other_units_listed(backend: FirewallBackend, listed: &[String]) -> bool {
    PACKAGE_UNIT_BACKENDS.into_iter().any(|other| {
        other != backend
            && boot_unit(other).is_some_and(|unit| listed.iter().any(|name| name == unit))
    })
}

fn enabled_units(path: &Path) -> Result<Vec<String>> {
    let body = match fs::read_to_string(path) {
        Ok(body) => body,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("could not read {}", path.display()));
        }
    };
    Ok(body
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

fn write_enabled_units(path: &Path, units: &[String]) -> Result<()> {
    if units.is_empty() {
        return match fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        };
    }
    write_atomic(path, format!("{}\n", units.join("\n")).as_bytes(), 0o600)
}

/// Adds a unit to the ones mise enabled, keeping any already listed.
fn record_enabled_unit(path: &Path, unit: &str) -> Result<()> {
    let mut units = enabled_units(path)?;
    if !units.iter().any(|listed| listed == unit) {
        units.push(unit.to_string());
        write_enabled_units(path, &units)?;
    }
    Ok(())
}

/// Disables the boot units mise enabled, only `only` when given, so that
/// removing the firewall leaves them as mise found them. The rules are gone
/// by then, so a disable failure only warns and keeps the unit listed for the
/// next removal, unless the package's unit itself was uninstalled.
fn restore_boot_units(path: &Path, only: Option<&str>) -> Result<()> {
    restore_boot_units_with(path, only, |unit| {
        let systemctl =
            mise_util::file::which("systemctl").ok_or_else(|| err!("systemctl not found"))?;
        match run(&systemctl, &["disable", "--", unit]) {
            Ok(()) => Ok(()),
            Err(_) if unit_uninstalled(&systemctl, unit) => Ok(()),
            Err(error) => Err(error),
        }
    })
}

fn unit_uninstalled(systemctl: &Path, unit: &str) -> bool {
    systemd_booted()
        && command_output_path(
            systemctl,
            &["show", "--property=LoadState", "--value", "--", unit],
        )
        .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii() == b"not-found")
}

fn restore_boot_units_with(
    path: &Path,
    only: Option<&str>,
    disable: impl Fn(&str) -> Result<()>,
) -> Result<()> {
    let mut kept = vec![];
    for unit in enabled_units(path)? {
        if only.is_some_and(|only| only != unit) {
            kept.push(unit);
        } else if let Err(error) = disable(&unit) {
            warn!("could not disable {unit}, which mise enabled: {error:#}");
            kept.push(unit);
        }
    }
    write_enabled_units(path, &kept)
        .wrap_err_with(|| format!("could not update {}", path.display()))
}

/// Whether mise's nftables unit, rules file or table is left on the host.
fn nftables_leftover() -> bool {
    Path::new(NFT_UNIT_PATH).exists()
        || Path::new(NFT_RULES_PATH).exists()
        || managed_backend_present(FirewallBackend::Nftables)
        || nftables_unit_running()
}

/// Whether mise's nftables unit is still active, which it stays after its
/// file is deleted until something stops it.
fn nftables_unit_running() -> bool {
    // `boot_unit_state` reports a unit whose file is gone as not installed
    systemd_booted()
        && command_output("systemctl", &["is-active", "--quiet", "--", NFT_UNIT])
            .is_ok_and(|output| output.status.success())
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

/// The live table's fingerprint, once it is known to hold the rules this
/// apply loaded, so that a load from elsewhere in between is never recorded
/// as success.
fn backend_live_fingerprint(backend: FirewallBackend, digest: &str) -> Result<Option<String>> {
    if backend != FirewallBackend::Nftables {
        return Ok(None);
    }
    let output = command_output("nft", &NFT_STATELESS_LIST_ARGS)?;
    if !output.status.success() {
        return Err(command_error("nft", &NFT_STATELESS_LIST_ARGS, &output));
    }
    if !String::from_utf8_lossy(&output.stdout).contains(&format!("mise-bootstrap:{digest}")) {
        bail!(
            "nftables table {NFT_TABLE} does not hold the rules this apply loaded, so something else loaded rules meanwhile; apply again"
        );
    }
    Ok(Some(fingerprint(&output.stdout)))
}

fn fingerprint(body: &[u8]) -> String {
    hex::encode(Sha256::digest(body))
}

fn apply_backend(
    backend: FirewallBackend,
    request: &FirewallRequest,
    digest: &str,
    nftables: Option<NftablesPlan>,
) -> Result<()> {
    match backend {
        FirewallBackend::Nftables => apply_nftables(match nftables {
            Some(plan) => plan,
            None => nftables_preflight(request, digest)?,
        }),
        FirewallBackend::Firewalld => apply_firewalld(request, digest),
        FirewallBackend::Ufw => {
            let ufw = mise_util::file::which("ufw").ok_or_else(|| err!("ufw not found"))?;
            apply_ufw(&ufw, &UfwFiles::system(), request)?;
            // `ufw enable` loads the rules and says they load at boot, but
            // leaves `ufw.service` as it was: when the unit is disabled they
            // do not, and when it is inactive it says nothing is loaded.
            ensure_boot_unit(FirewallBackend::Ufw)
        }
        FirewallBackend::Auto => unreachable!(),
    }
}

/// Why mise removes a backend's rules, which decides what else goes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Removal {
    /// `state = "disabled"`: the record and the nftables files stay.
    Disable,
    /// `state = "absent"`: everything goes, and any failure is reported.
    Absent,
    /// A switch to another backend: everything goes, and a unit that will
    /// not stop only warns once it has nothing left to load, so that the
    /// new backend is still installed.
    Switch,
}

fn remove_backend(backend: FirewallBackend, removal: Removal) -> Result<()> {
    match backend {
        FirewallBackend::Nftables => remove_nftables(removal),
        FirewallBackend::Firewalld => remove_firewalld(),
        FirewallBackend::Ufw => remove_ufw_managed_rules(),
        FirewallBackend::Auto => Ok(()),
    }
}

fn disable_backend(backend: FirewallBackend) -> Result<()> {
    match backend {
        FirewallBackend::Nftables => remove_nftables(Removal::Disable),
        FirewallBackend::Firewalld => remove_firewalld(),
        FirewallBackend::Ufw => {
            let ufw = mise_util::file::which("ufw").ok_or_else(|| err!("ufw not found"))?;
            run(&ufw, &["--force", "disable"])
        }
        FirewallBackend::Auto => unreachable!(),
    }
}

/// Loads the rules and leaves the boot unit active, so that
/// `systemctl is-active mise-bootstrap-firewall` says whether they are loaded.
///
/// The rules replace the table in one transaction, so the old rules stay in
/// force until the new ones are. mise loads the bytes it checked, and only then
/// publishes them as the rules file that the unit loads at boot and on a
/// reload, so a reload never loads rules an apply has not loaded. Reloading
/// the unit afterwards, or starting it, loads the published file last, so a
/// reload that read the old file in between cannot outlast the apply; it swaps
/// the table for an identical one without a gap.
/// What an nftables apply needs, checked before anything changes.
struct NftablesPlan {
    nft: PathBuf,
    systemctl: PathBuf,
    rules: String,
    /// The rules file and the unit, written next to where they go and put
    /// in place only after the rules load
    staged_rules: tempfile::NamedTempFile,
    staged_unit: tempfile::NamedTempFile,
}

/// Finds `nft` and `systemctl`, refuses a masked boot unit, checks the rules
/// with `nft -c`, and writes the rules file and the unit next to where they
/// go, so that a full disk fails here, before a switch removes the old
/// backend's rules; none of it changes what is in force.
fn nftables_preflight(request: &FirewallRequest, digest: &str) -> Result<NftablesPlan> {
    let nft = mise_util::file::which("nft").ok_or_else(|| err!("nft not found"))?;
    let systemctl = mise_util::file::which("systemctl")
        .ok_or_else(|| err!("nftables persistence requires systemctl"))?;
    // writing the unit file would replace a mask's link to /dev/null
    check_nftables_boot_unit(
        Path::new(NFT_UNIT_PATH),
        boot_unit_state(FirewallBackend::Nftables).as_ref(),
    )?;
    let rules = render_nftables(request, digest);
    run_with_stdin(&nft, &["-c", "-f", "-"], rules.as_bytes())?;
    let staged_rules = stage_atomic(Path::new(NFT_RULES_PATH), rules.as_bytes(), 0o600)?;
    let unit = render_nftables_unit(&nft);
    let staged_unit = stage_atomic(Path::new(NFT_UNIT_PATH), unit.as_bytes(), 0o644)?;
    Ok(NftablesPlan {
        nft,
        systemctl,
        rules,
        staged_rules,
        staged_unit,
    })
}

fn unit_file_masked(path: &Path) -> bool {
    fs::read_link(path).is_ok_and(|target| target == Path::new("/dev/null"))
}

fn check_nftables_boot_unit(unit_path: &Path, unit: Option<&BootUnitState>) -> Result<()> {
    if unit_file_masked(unit_path) || unit.is_some_and(BootUnitState::masked) {
        bail!("{NFT_UNIT} is masked; run `systemctl unmask {NFT_UNIT}` before applying");
    }
    if unit.is_some_and(|unit| !unit.known()) {
        bail!(
            "could not inspect {NFT_UNIT} via systemctl before writing {}",
            unit_path.display()
        );
    }
    Ok(())
}

fn apply_nftables(plan: NftablesPlan) -> Result<()> {
    let NftablesPlan {
        nft,
        systemctl,
        rules,
        staged_rules,
        staged_unit,
    } = plan;
    run_with_stdin(&nft, &["-f", "-"], rules.as_bytes())?;
    staged_rules
        .persist(NFT_RULES_PATH)
        .map_err(|error| error.error)?;
    staged_unit
        .persist(NFT_UNIT_PATH)
        .map_err(|error| error.error)?;
    run(&systemctl, &["daemon-reload"])?;
    run(&systemctl, &["enable", NFT_UNIT])?;
    run(&systemctl, &["reload-or-restart", NFT_UNIT])
}

fn remove_nftables(removal: Removal) -> Result<()> {
    let purge = removal != Removal::Disable;
    // Delete the table first. If that fails, the old rules are still in
    // force, so leave the unit and its files to load them at boot too, and
    // stop before anything replaces them.
    if let Some(nft) = mise_util::file::which("nft")
        && managed_backend_present(FirewallBackend::Nftables)
    {
        run(&nft, &["delete", "table", "inet", NFT_TABLE])
            .wrap_err_with(|| format!("could not delete nftables table {NFT_TABLE}"))?;
    }
    // stopping the unit leaves it inactive to match; when its file exists on
    // disk without `daemon-reload` having loaded it, `disable --now` would
    // fail to stop an unloaded unit and wedge `state = "disabled"`
    let stopped = match mise_util::file::which("systemctl") {
        Some(systemctl) if Path::new(NFT_UNIT_PATH).exists() => {
            run(&systemctl, &["disable", NFT_UNIT]).and_then(|()| {
                match boot_unit_state(FirewallBackend::Nftables) {
                    Some(unit) if unit.active != "inactive" => run(&systemctl, &["stop", NFT_UNIT]),
                    _ => Ok(()),
                }
            })
        }
        // a unit whose file an earlier removal deleted may no longer be
        // disabled, but it can be stopped; disabling then only drops an
        // enable link left behind, if any
        Some(systemctl) if nftables_unit_running() => {
            run(&systemctl, &["stop", NFT_UNIT]).inspect(|()| {
                let _ = run(&systemctl, &["disable", NFT_UNIT]);
            })
        }
        _ => Ok(()),
    };
    // purge even when the unit could not be stopped, so no file is left to
    // load the rules at the next boot; an enable link left behind dangles
    if purge {
        let _ = fs::remove_file(NFT_UNIT_PATH);
        let _ = fs::remove_file(NFT_RULES_PATH);
        if let Some(systemctl) = mise_util::file::which("systemctl") {
            let _ = run(&systemctl, &["daemon-reload"]);
        }
    }
    match stopped {
        // with the table and both files gone the unit loads nothing, so a
        // backend switch can still install its successor
        Err(error)
            if removal == Removal::Switch
                && !Path::new(NFT_UNIT_PATH).exists()
                && !Path::new(NFT_RULES_PATH).exists() =>
        {
            warn!(
                "could not stop and disable {NFT_UNIT}, but its table, unit and rules files are deleted: {error:#}"
            );
            Ok(())
        }
        stopped => stopped.wrap_err_with(|| format!("could not stop and disable {NFT_UNIT}")),
    }
}

/// The ruleset as one transaction that replaces the table whether or not it
/// exists: adding an existing table is a no-op, so the delete that follows
/// always has a table to delete.
fn render_nftables(request: &FirewallRequest, digest: &str) -> String {
    let mut lines = vec![
        format!("add table inet {NFT_TABLE}"),
        format!("delete table inet {NFT_TABLE}"),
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
    ];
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
///
/// Start and reload both load the rules file, which replaces the table in one
/// transaction, so neither leaves a moment without the rules.
///
/// The distribution's `nftables.service` loads `/etc/nftables.conf`, which
/// usually starts with `flush ruleset`, and its stop flushes the ruleset. The
/// unit neither needs nor starts it, but when it is in use the unit loads after
/// it at boot, stops when it stops, and loads again when it restarts or
/// reloads, so that the unit's state still says whether the table is loaded.
fn render_nftables_unit(nft: &Path) -> String {
    format!(
        "[Unit]\nDescription=mise bootstrap firewall\nDefaultDependencies=no\nAfter=local-fs.target nftables.service\nBefore=network-pre.target shutdown.target\nWants=network-pre.target\nConflicts=shutdown.target\nPartOf=nftables.service\nReloadPropagatedFrom=nftables.service\n\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart={nft} -f {NFT_RULES_PATH}\nExecReload={nft} -f {NFT_RULES_PATH}\nExecStop=-{nft} delete table inet {NFT_TABLE}\n\n[Install]\nWantedBy=multi-user.target\n",
        nft = nft.display()
    )
}

/// The unit that loads a backend's rules at boot. mise writes the nftables
/// one; UFW and firewalld ship their own.
fn boot_unit(backend: FirewallBackend) -> Option<&'static str> {
    match backend {
        FirewallBackend::Nftables => Some(NFT_UNIT),
        FirewallBackend::Firewalld => Some(FIREWALLD_UNIT),
        FirewallBackend::Ufw => Some(UFW_UNIT),
        FirewallBackend::Auto => None,
    }
}

/// Whether systemd is the init system, as `sd_booted(3)` checks.
fn systemd_booted() -> bool {
    Path::new("/run/systemd/system").is_dir()
}

/// The boot unit's state, or `None` without systemd or when the unit is not
/// installed. A masked or broken unit is reported, so that it reads as drift
/// and an apply fails to enable it instead of skipping it, and so is a unit
/// whose state `systemctl` cannot report.
fn boot_unit_state(backend: FirewallBackend) -> Option<BootUnitState> {
    let unit = boot_unit(backend)?;
    if !systemd_booted() {
        return None;
    }
    let unknown = || BootUnitState {
        name: unit.to_string(),
        active: "unknown".to_string(),
        enabled: "unknown".to_string(),
    };
    let Some(output) = command_output(
        "systemctl",
        &[
            "show",
            "--property=LoadState",
            "--property=ActiveState",
            "--property=UnitFileState",
            "--",
            unit,
        ],
    )
    .ok()
    .filter(|output| output.status.success()) else {
        return Some(unknown());
    };
    let state = parse_boot_unit_state(unit, &String::from_utf8_lossy(&output.stdout));
    // mise writes the nftables unit itself, but without the unit its package
    // ships, UFW or firewalld has nothing to load its rules at boot
    if state.is_none() && backend != FirewallBackend::Nftables {
        return Some(BootUnitState {
            name: unit.to_string(),
            active: "inactive".to_string(),
            enabled: "not-found".to_string(),
        });
    }
    state
}

fn parse_boot_unit_state(unit: &str, output: &str) -> Option<BootUnitState> {
    let properties = output
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect::<IndexMap<_, _>>();
    let load_state = properties.get("LoadState").copied().unwrap_or_default();
    if load_state.is_empty() || load_state == "not-found" {
        return None;
    }
    let property = |name: &str| {
        properties
            .get(name)
            .copied()
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown")
            .to_string()
    };
    Some(BootUnitState {
        name: unit.to_string(),
        active: property("ActiveState"),
        enabled: if load_state == "loaded" {
            property("UnitFileState")
        } else {
            load_state.to_string()
        },
    })
}

/// Whether the boot unit agrees with the declared state. An enabled firewall
/// needs its unit active and enabled, so that the rules are loaded now and at
/// boot. A disabled nftables firewall needs mise's unit stopped and disabled;
/// UFW and firewalld keep running their own units with mise's rules removed.
fn unit_matches(
    backend: FirewallBackend,
    state: FirewallState,
    unit: Option<&BootUnitState>,
) -> bool {
    match (state, unit) {
        (FirewallState::Enabled, Some(unit)) => unit.running() && unit.starts_at_boot(),
        // nftables persistence needs systemd; UFW and firewalld work without it
        (FirewallState::Enabled, None) => backend != FirewallBackend::Nftables || !systemd_booted(),
        // an absent firewall leaves no unit behind to load the rules at boot
        (FirewallState::Absent, Some(_)) => backend != FirewallBackend::Nftables,
        (FirewallState::Disabled, Some(unit)) if backend == FirewallBackend::Nftables => {
            unit.known() && !unit.running() && !unit.starts_at_boot()
        }
        (FirewallState::Disabled | FirewallState::Absent, _) => true,
    }
}

/// Checks, before a switch removes the old backend's rules, that a package
/// backend's command and boot unit can reach the target state.
fn package_backend_preflight(
    backend: FirewallBackend,
    effective: &FirewallRequest,
    switching: bool,
) -> Result<()> {
    let has_systemctl = mise_util::file::which("systemctl").is_some();
    match backend {
        FirewallBackend::Ufw => {
            let ufw = mise_util::file::which("ufw").ok_or_else(|| err!("ufw not found"))?;
            if effective.state == FirewallState::Enabled {
                check_package_boot_unit(
                    boot_unit_state(FirewallBackend::Ufw).as_ref(),
                    has_systemctl,
                    true,
                )?;
                if switching && !effective.exclusive {
                    ufw_preflight(&UfwFiles::system(), &ufw_added_rules_at(&ufw)?, effective)?;
                }
            }
            Ok(())
        }
        FirewallBackend::Firewalld => {
            let needs_daemon = effective.state == FirewallState::Enabled
                || managed_backend_present(FirewallBackend::Firewalld);
            if needs_daemon {
                mise_util::file::which("firewall-cmd")
                    .ok_or_else(|| err!("firewall-cmd not found"))?;
                let unit = boot_unit_state(FirewallBackend::Firewalld);
                let running = backend_active(FirewallBackend::Firewalld);
                if !running && !has_systemctl {
                    bail!("starting firewalld requires systemctl");
                }
                if effective.state == FirewallState::Enabled || !running {
                    check_package_boot_unit(
                        unit.as_ref(),
                        has_systemctl,
                        effective.state == FirewallState::Enabled,
                    )?;
                }
            }
            Ok(())
        }
        FirewallBackend::Nftables | FirewallBackend::Auto => Ok(()),
    }
}

fn check_package_boot_unit(
    unit: Option<&BootUnitState>,
    has_systemctl: bool,
    needs_enable: bool,
) -> Result<()> {
    let Some(unit) = unit else {
        return Ok(());
    };
    if unit.running() && (!needs_enable || unit.starts_at_boot()) {
        return Ok(());
    }
    if !has_systemctl {
        let action = if needs_enable { "enabling" } else { "starting" };
        bail!("{action} {} requires systemctl", unit.name);
    }
    if !unit.known() {
        bail!(
            "could not inspect {} via systemctl before applying",
            unit.name
        );
    }
    if unit.masked() {
        bail!(
            "{} is masked; run `systemctl unmask {}` before applying",
            unit.name,
            unit.name
        );
    }
    if unit.enabled == "not-found" {
        bail!(
            "{} was not found; install its service unit before applying",
            unit.name
        );
    }
    if matches!(unit.enabled.as_str(), "bad-setting" | "error") {
        bail!(
            "{} cannot be loaded ({}); fix the unit before applying",
            unit.name,
            unit.enabled
        );
    }
    Ok(())
}

/// Starts a backend's own boot unit and enables it, so that the rules an apply
/// loaded are also loaded at boot and the unit reports them as loaded.
fn ensure_boot_unit(backend: FirewallBackend) -> Result<()> {
    let Some(unit) = boot_unit_state(backend) else {
        return Ok(());
    };
    if unit.running() && unit.starts_at_boot() {
        return Ok(());
    }
    let systemctl = mise_util::file::which("systemctl");
    check_package_boot_unit(Some(&unit), systemctl.is_some(), true)?;
    let systemctl = systemctl.ok_or_else(|| err!("enabling {} requires systemctl", unit.name))?;
    run(&systemctl, &["enable", "--now", &unit.name])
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
    run(&firewall_cmd, &["--reload"])?;
    // Only an enabled apply enables firewalld at boot, and only once its
    // policies are in force; removing them leaves the unit as it found it.
    ensure_boot_unit(FirewallBackend::Firewalld)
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

fn apply_ufw(ufw: &Path, files: &UfwFiles, request: &FirewallRequest) -> Result<()> {
    if request.exclusive {
        run(ufw, &UFW_RESET_ARGS)?;
        files.clear_pending()?;
    } else {
        let existing = ufw_added_rules_at(ufw)?;
        let before = ufw_preflight(files, &existing, request)?;
        // the next steps move mise's rules to the end; until they are back
        // in order, a later apply puts them where this layout has them
        files.record_left(&before.intended)?;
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
        let stable = request
            .rules
            .iter()
            .map(render_ufw_rule)
            .collect::<Vec<_>>();
        // after each step, record what this apply has left, so that if it
        // stops, the next one can tell whether anyone has changed UFW's
        // rules since
        // a step that fails partway has changed some rules too
        let step = |result: Result<()>| {
            let recorded = files.record_left(&before.intended);
            result.and(recorded)
        };
        step(add_ufw_rules(ufw, &transition))?;
        step(remove_ufw_rules(ufw, &existing))?;
        step(add_ufw_rules(ufw, &stable))?;
        step(remove_ufw_commands(ufw, &transition))?;
        if let Err(error) = reorder_ufw_rules(ufw, files, &before, request) {
            let _ = files.record_left(&before.intended);
            return Err(error);
        }
        files.clear_pending()?;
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

/// Refuses, before anything changes, a coexisting UFW apply whose rules
/// could not be put in order, and returns UFW's layout before the apply.
fn ufw_preflight(
    files: &UfwFiles,
    existing: &[String],
    request: &FirewallRequest,
) -> Result<UfwBefore> {
    let parsed = existing
        .iter()
        .filter_map(|line| line.strip_prefix("ufw "))
        .filter_map(|line| shell_words::split(line).ok())
        .collect::<Vec<_>>();
    // read under UFW's lock, so that no `ufw` command is halfway through
    // writing the files: a rule missing from them counts as deleted
    let current = {
        let _lock = files.lock()?;
        files.layout()?
    };
    let before = files.intended(&current)?;
    let projected = current.projected(&request.rules, |rule| {
        parsed.iter().any(|tokens| ufw_rule_matches(tokens, rule))
    });
    before.check_arrangement(&current, &projected, &request.rules, &files.dir)?;
    Ok(UfwBefore {
        intended: before,
        seen: current,
    })
}

/// Where mise's rules belong (see [`UfwFiles::intended`]), and the rules as
/// an apply found them.
struct UfwBefore {
    intended: UfwLayout,
    seen: UfwLayout,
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
    remove_ufw_rules(&ufw, &added)?;
    UfwFiles::system().clear_pending()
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

/// The name of the mise rule a UFW comment marks, whether its stable
/// `mise:` comment or the transition comment of an apply that stopped.
fn ufw_managed_name(comment: &str) -> Option<&str> {
    if !ufw_owned_comment(comment) {
        return None;
    }
    comment.strip_prefix("mise:").or_else(|| {
        comment
            .strip_prefix(UFW_TRANSITION_PREFIX)?
            .split_once(':')
            .map(|(_, name)| name)
    })
}

fn ufw_owned_comment(comment: &str) -> bool {
    if let Some(name) = comment.strip_prefix("mise:") {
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
const UFW_PENDING_ORDER_PATH: &str = "/var/lib/mise/bootstrap/ufw-order.json";

/// UFW's user rule files and the commands that load them.
#[derive(Clone, Debug)]
struct UfwFiles {
    dir: PathBuf,
    /// Whether UFW filters IPv6 (`IPV6=yes` in /etc/default/ufw)
    ipv6: bool,
    /// `iptables-restore` and `ip6tables-restore`
    restore: [PathBuf; 2],
    /// The lock every `ufw` command holds while it changes rules
    lock: PathBuf,
    /// The layout from before an apply whose rules are not back in order
    /// yet; see [`UfwFiles::intended`]
    pending: PathBuf,
}

impl UfwFiles {
    fn system() -> Self {
        let ipv6 = match fs::read_to_string("/etc/default/ufw") {
            Ok(defaults) => defaults
                .lines()
                .filter_map(|line| line.trim().strip_prefix("IPV6="))
                .next_back()
                .is_none_or(|value| value.trim_matches('"').eq_ignore_ascii_case("yes")),
            Err(_) => true,
        };
        let restore =
            |name: &str| mise_util::file::which(name).unwrap_or_else(|| PathBuf::from(name));
        Self {
            dir: PathBuf::from(UFW_RULES_DIR),
            ipv6,
            restore: [restore("iptables-restore"), restore("ip6tables-restore")],
            lock: PathBuf::from("/run/ufw.lock"),
            pending: PathBuf::from(UFW_PENDING_ORDER_PATH),
        }
    }

    /// The address families UFW filters: IPv4, and IPv6 unless disabled.
    fn families(&self) -> std::ops::Range<usize> {
        0..if self.ipv6 { 2 } else { 1 }
    }

    fn path(&self, family: usize) -> PathBuf {
        self.dir.join(UFW_FAMILY_FILES[family])
    }

    fn read(&self, family: usize) -> Result<UfwRulesFile> {
        let path = self.path(family);
        fs::read_to_string(&path)
            .map(|text| UfwRulesFile::parse(&text))
            .wrap_err_with(|| format!("could not read UFW's rules from {}", path.display()))
    }

    fn layout(&self) -> Result<UfwLayout> {
        Ok(UfwLayout {
            families: self
                .families()
                .map(|family| self.read(family).map(|file| file.entries()))
                .collect::<Result<_>>()?,
        })
    }

    /// Where mise's rules belong among the others. An apply adds all of
    /// mise's rules again at the end before it puts them back in order, so
    /// until that succeeds their places come from the layout saved before
    /// the apply that moved them, not from where they are now.
    fn intended(&self, current: &UfwLayout) -> Result<UfwLayout> {
        let text = match fs::read_to_string(&self.pending) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(current.clone());
            }
            Err(error) => {
                return Err(error)
                    .wrap_err_with(|| format!("could not read {}", self.pending.display()));
            }
        };
        let saved: UfwPendingOrder = serde_json::from_str(&text)
            .wrap_err_with(|| format!("could not read {}", self.pending.display()))?;
        // a layout saved before IPv6 was turned on or off no longer fits
        if saved.intended.families.len() != current.families.len() {
            return Ok(current.clone());
        }
        // Someone who changed UFW's rules since may have meant a rule to go
        // ahead of one of mise's or behind it, and where mise's rules stand
        // now does not say which, so mise does not guess.
        let moved = (0..current.families.len()).any(|family| {
            saved.left.family_moved(family, current)
                && saved
                    .planned
                    .as_ref()
                    .is_none_or(|planned| planned.family_moved(family, current))
        });
        if moved {
            bail!(
                "a UFW rule moved after an apply stopped with mise's rules out of order, so mise cannot tell where its rules belong relative to it; check `ufw status numbered` and put that rule back, or delete {} to let mise keep its rules where they are now",
                self.pending.display()
            );
        }
        // A rule deleted since is gone from the order too, so that if it is
        // added again, wherever that is, it counts as a rule added since
        // rather than as the rule mise's rules were placed around.
        let mut intended = saved.intended;
        for (saved, current) in intended.families.iter_mut().zip(&current.families) {
            saved.retain(|entry| {
                !entry.unmanaged()
                    || current
                        .iter()
                        .any(|other| other.unmanaged() && other.tuple == entry.tuple)
            });
        }
        Ok(intended)
    }

    fn pending(&self) -> bool {
        self.pending.exists()
    }

    /// Saves `intended` with the rules as they are now, read under UFW's
    /// lock so that no `ufw` command is halfway through writing them.
    fn record_left(&self, intended: &UfwLayout) -> Result<()> {
        let _lock = self.lock()?;
        let left = self.layout()?;
        self.save_pending(intended, left, None)
    }

    fn save_pending(
        &self,
        intended: &UfwLayout,
        left: UfwLayout,
        planned: Option<UfwLayout>,
    ) -> Result<()> {
        let order = UfwPendingOrder {
            intended: intended.clone(),
            left,
            planned,
        };
        write_atomic(
            &self.pending,
            serde_json::to_string(&order)?.as_bytes(),
            0o600,
        )
    }

    fn clear_pending(&self) -> Result<()> {
        match fs::remove_file(&self.pending) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).wrap_err_with(|| format!("could not remove {}", self.pending.display()))
            }
            _ => Ok(()),
        }
    }

    /// Takes UFW's own lock, which `ufw` holds with `lockf` while it changes
    /// rules, so that no `ufw` command writes the rule files meanwhile. It is
    /// released when the returned file closes; a `ufw` this process runs
    /// meanwhile would wait for it.
    fn lock(&self) -> Result<fs::File> {
        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock)
            .wrap_err_with(|| format!("could not open UFW's lock {}", self.lock.display()))?;
        let whole_file = nix::libc::flock {
            l_type: nix::libc::F_WRLCK as _,
            l_whence: nix::libc::SEEK_SET as _,
            l_start: 0,
            l_len: 0,
            l_pid: 0,
        };
        nix::fcntl::fcntl(&file, nix::fcntl::FcntlArg::F_SETLKW(&whole_file))
            .wrap_err_with(|| format!("could not take UFW's lock {}", self.lock.display()))?;
        Ok(file)
    }
}

/// One of UFW's user rule files, split so that whole rules can move: the
/// lines before the first rule, each rule (its `### tuple ###` line, which
/// UFW reads the rule from, and the iptables lines UFW wrote for it), and the
/// lines after the last.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct UfwRulesFile {
    head: Vec<String>,
    rules: Vec<UfwRuleBlock>,
    tail: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct UfwRuleBlock {
    comment: Option<String>,
    lines: Vec<String>,
}

impl UfwRulesFile {
    fn parse(text: &str) -> Self {
        let mut file = Self::default();
        for line in text.lines() {
            if let Some(tuple) = line.strip_prefix("### tuple ### ")
                && file.tail.is_empty()
            {
                let comment = tuple
                    .split_whitespace()
                    .find_map(|field| field.strip_prefix("comment="))
                    .and_then(|comment| hex::decode(comment).ok())
                    .and_then(|comment| String::from_utf8(comment).ok());
                file.rules.push(UfwRuleBlock {
                    comment,
                    lines: vec![line.to_string()],
                });
            } else if let Some(rule) = file.rules.last_mut()
                && file.tail.is_empty()
                && !line.starts_with("### ")
            {
                rule.lines.push(line.to_string());
            } else if file.rules.is_empty() {
                file.head.push(line.to_string());
            } else {
                file.tail.push(line.to_string());
            }
        }
        file
    }

    fn render(&self) -> String {
        let mut text = self
            .head
            .iter()
            .chain(self.rules.iter().flat_map(|rule| &rule.lines))
            .chain(&self.tail)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        text.push('\n');
        text
    }

    fn entries(&self) -> Vec<UfwEntry> {
        self.rules.iter().map(UfwRuleBlock::entry).collect()
    }

    /// The file with mise's rules in the order of `names` within each chain,
    /// each between the same rules mise does not manage as in `before` (see
    /// [`ufw_arrangement`]); `None` when they are in that order already.
    #[cfg(test)]
    fn arranged(&self, before: &[UfwEntry], names: &[&str], path: &Path) -> Result<Option<Self>> {
        self.arranged_seen(before, before, names, path)
    }

    /// The file with mise's rules in the order of `names` within each chain,
    /// each between the same rules mise does not manage as in `before`, for
    /// an apply that found the rules as in `seen` (see [`ufw_arrangement`]);
    /// `None` when they are in that order already.
    fn arranged_seen(
        &self,
        before: &[UfwEntry],
        seen: &[UfwEntry],
        names: &[&str],
        path: &Path,
    ) -> Result<Option<Self>> {
        let order = ufw_arrangement(before, seen, &self.entries(), names, path)?;
        let rules = order
            .into_iter()
            .map(|index| self.rules[index].clone())
            .collect::<Vec<_>>();
        Ok((rules != self.rules).then(|| Self {
            rules,
            ..self.clone()
        }))
    }
}

impl UfwRuleBlock {
    fn entry(&self) -> UfwEntry {
        UfwEntry {
            comment: self.comment.clone(),
            chain: self
                .lines
                .iter()
                .find_map(|line| line.strip_prefix("-A "))
                .and_then(|rest| rest.split_whitespace().next())
                .unwrap_or_default()
                .to_string(),
            tuple: self.lines[0].clone(),
        }
    }
}

/// What putting rules in order needs to know about one of UFW's user rules.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct UfwEntry {
    comment: Option<String>,
    /// The iptables chain that checks the rule, such as `ufw-user-input`.
    /// Rules in different chains never see the same packet, so their order
    /// relative to each other does not matter.
    chain: String,
    /// The `### tuple ###` line, which tells the rule apart from the others
    tuple: String,
}

impl UfwEntry {
    fn ours(&self, names: &[&str]) -> Option<usize> {
        let name = self.comment.as_deref()?.strip_prefix("mise:")?;
        names.iter().position(|wanted| *wanted == name)
    }

    /// A rule that mise does not manage, which mise's rules must not cross.
    fn unmanaged(&self) -> bool {
        !self.comment.as_deref().is_some_and(ufw_owned_comment)
    }
}

/// The order to put the rules of `after` in, as indexes into it, so that
/// within each chain mise's rules follow `names` and every rule mise does not
/// manage keeps its place among them.
///
/// Each of mise's rules goes between the same rules mise does not manage as
/// before the apply (`before`), even when the apply's first steps added it
/// again at the end because its match changed; a new rule stays where those
/// steps added it. An order that would need one of mise's rules to move past
/// a rule mise does not manage could change what either rule lets in or
/// blocks, so it is refused, and so is moving one past a rule mise does not
/// manage that is not in `before`.
fn ufw_arrangement(
    before: &[UfwEntry],
    seen: &[UfwEntry],
    after: &[UfwEntry],
    names: &[&str],
    path: &Path,
) -> Result<Vec<usize>> {
    let mut chains: Vec<&str> = vec![];
    for entry in after {
        if !chains.contains(&entry.chain.as_str()) {
            chains.push(&entry.chain);
        }
    }
    let mut placed: Vec<(&str, std::collections::VecDeque<usize>)> = vec![];
    for chain in chains {
        let slots = (0..after.len())
            .filter(|index| after[*index].chain == chain)
            .collect::<Vec<_>>();
        let anchors = slots
            .iter()
            .copied()
            .filter(|index| after[*index].unmanaged())
            .collect::<Vec<_>>();
        let anchor_at = |tuple: &str| {
            anchors
                .iter()
                .position(|index| after[*index].tuple == tuple)
        };
        let before_chain = before
            .iter()
            .filter(|entry| entry.chain == chain)
            .collect::<Vec<_>>();
        // The gap between rules mise does not manage that a rule was in
        // before the apply: before the first of the rules that followed it
        // that is still there, or else after the last of the rules that
        // preceded it. A rule is found by name, as an interrupted apply can have left it
        // with a transition comment.
        let gap_before = |name: &str| {
            let at = before_chain.iter().position(|entry| {
                entry.comment.as_deref().and_then(ufw_managed_name) == Some(name)
            })?;
            Some(
                before_chain[at + 1..]
                    .iter()
                    .filter(|entry| entry.unmanaged())
                    .find_map(|entry| anchor_at(&entry.tuple))
                    .unwrap_or_else(|| {
                        before_chain[..at]
                            .iter()
                            .rev()
                            .filter(|entry| entry.unmanaged())
                            .find_map(|entry| anchor_at(&entry.tuple))
                            .map_or(0, |anchor| anchor + 1)
                    }),
            )
        };
        let mut ours = slots
            .iter()
            .filter_map(|index| {
                let entry = &after[*index];
                let rank = entry.ours(names)?;
                let gap = entry
                    .comment
                    .as_deref()
                    .and_then(ufw_managed_name)
                    .and_then(gap_before)
                    .unwrap_or_else(|| anchors.iter().filter(|anchor| **anchor < *index).count());
                Some((rank, gap, *index))
            })
            .collect::<Vec<_>>();
        ours.sort_by_key(|(rank, ..)| *rank);
        for pair in ours.windows(2) {
            let ((earlier, earlier_gap, _), (_, gap, _)) = (pair[0], pair[1]);
            if earlier_gap > gap {
                bail!(
                    "UFW rule '{}' would have to move past rule {} in {}, which mise does not manage, and that could change what either rule lets in or blocks; move or delete that rule, declare mise's rules in their current order, or set exclusive = true",
                    names[earlier],
                    anchors[gap] + 1,
                    path.display()
                );
            }
        }
        let mut order = std::collections::VecDeque::new();
        let mut ours = ours.into_iter().peekable();
        for gap in 0..=anchors.len() {
            while let Some((_, _, index)) = ours.next_if(|(_, at, _)| *at == gap) {
                order.push_back(index);
            }
            if let Some(anchor) = anchors.get(gap) {
                order.push_back(*anchor);
            }
        }
        // a rule of mise's that `names` does not list keeps its place
        let listed = order.iter().copied().collect::<HashSet<_>>();
        let mut order = order.into_iter();
        let mut chain_order = std::collections::VecDeque::new();
        for slot in &slots {
            if listed.contains(slot) {
                chain_order.extend(order.next());
            } else {
                chain_order.push_back(*slot);
            }
        }
        // A rule mise does not manage that is not in `before` was added or
        // changed while mise's rules were at the end, so where it was meant
        // to go among them is not known: none of them may move past it.
        let added = anchors
            .iter()
            .copied()
            .filter(|anchor| {
                !before_chain
                    .iter()
                    .any(|entry| entry.unmanaged() && entry.tuple == after[*anchor].tuple)
            })
            .collect::<HashSet<_>>();
        // Which side of such a rule one of mise's rules goes on: where the
        // apply found them both (`seen`), if it did, as the rule was added
        // there before this apply re-added mise's rules at the end; else,
        // as it was added during this apply, where they are now.
        let name_of = |entry: &UfwEntry| {
            entry
                .comment
                .as_deref()
                .and_then(ufw_managed_name)
                .map(str::to_string)
        };
        let seen_at = |entry: &UfwEntry| {
            seen.iter().position(|other| {
                other.chain == entry.chain
                    && if entry.unmanaged() {
                        other.unmanaged() && other.tuple == entry.tuple
                    } else {
                        name_of(other).is_some() && name_of(other) == name_of(entry)
                    }
            })
        };
        let position = |order: &std::collections::VecDeque<usize>, index: usize| {
            order.iter().position(|at| *at == index)
        };
        let slot_order = slots
            .iter()
            .copied()
            .collect::<std::collections::VecDeque<_>>();
        let crossed = slots.iter().copied().find(|ours| {
            !after[*ours].unmanaged()
                && added.iter().any(|anchor| {
                    let was_ahead = match (seen_at(&after[*anchor]), seen_at(&after[*ours])) {
                        (Some(anchor_at), Some(ours_at)) => anchor_at < ours_at,
                        _ => position(&slot_order, *anchor) < position(&slot_order, *ours),
                    };
                    let now_ahead = position(&chain_order, *anchor) < position(&chain_order, *ours);
                    was_ahead != now_ahead
                })
        });
        if let Some(moved) = crossed {
            let name = after[moved]
                .comment
                .as_deref()
                .and_then(ufw_managed_name)
                .unwrap_or_default();
            bail!(
                "UFW rule '{name}' would have to move past a rule in {} that mise does not manage and that was added or changed while mise's rules were out of order, so where it belongs among them is not known; delete that rule, apply again, then add it back where it belongs",
                path.display()
            );
        }
        placed.push((chain, chain_order));
    }
    Ok(after
        .iter()
        .map(|entry| {
            let (_, order) = placed
                .iter_mut()
                .find(|(chain, _)| *chain == entry.chain)
                .expect("every chain is placed");
            order.pop_front().expect("one rule per slot")
        })
        .collect())
}

/// UFW's user rules in the order UFW checks them, one list per address
/// family UFW filters. `ufw show added` cannot stand in for this: it lists
/// IPv6-only rules after all the others.
/// What an apply that has not put mise's rules back in order yet leaves
/// for the next one.
#[derive(Serialize, Deserialize)]
struct UfwPendingOrder {
    /// The layout before that apply, where mise's rules belong
    intended: UfwLayout,
    /// The layout after the last step that apply finished
    left: UfwLayout,
    /// The layout its reorder was putting in place, which an apply that
    /// stopped in the middle of it may have left in some families
    #[serde(default)]
    planned: Option<UfwLayout>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
struct UfwLayout {
    families: Vec<Vec<UfwEntry>>,
}

impl UfwLayout {
    /// Whether mise's rules in one family are the request's, and in its
    /// order within each chain. Rules in different chains never see the same
    /// packet, so their order relative to each other does not matter.
    fn family_matches(&self, family: usize, rules: &[FirewallRule]) -> bool {
        let entries = &self.families[family];
        let wanted = ufw_family_rules(rules, family)
            .map(|rule| rule.name.as_str())
            .collect::<Vec<_>>();
        let owned = entries
            .iter()
            .filter(|entry| !entry.unmanaged())
            .collect::<Vec<_>>();
        let ranks = owned
            .iter()
            .map(|entry| entry.ours(&wanted))
            .collect::<Option<Vec<_>>>();
        let Some(ranks) = ranks else {
            return false;
        };
        let mut seen = ranks.clone();
        seen.sort_unstable();
        seen.dedup();
        seen.len() == wanted.len()
            && ranks.len() == wanted.len()
            && owned
                .iter()
                .zip(&ranks)
                .enumerate()
                .all(|(at, (entry, rank))| {
                    owned[..at]
                        .iter()
                        .zip(&ranks)
                        .all(|(earlier, earlier_rank)| {
                            earlier.chain != entry.chain || earlier_rank < rank
                        })
                })
    }

    /// Whether a rule that is in both this layout and `current` is in a
    /// different place relative to the others there, within its chain.
    /// Deleting a rule moves none, and nor does adding one: mise's rules do
    /// not move past a rule added since anyway. One of mise's rules that
    /// only one of them has, as when an apply stopped halfway through a
    /// `ufw` command, is left out.
    fn family_moved(&self, family: usize, current: &Self) -> bool {
        let (Some(left), Some(current)) = (self.families.get(family), current.families.get(family))
        else {
            return true;
        };
        let order = |entries: &[UfwEntry], other: &[UfwEntry]| {
            let mut order = entries
                .iter()
                .filter(|entry| other.contains(entry))
                .cloned()
                .collect::<Vec<_>>();
            // rules in different chains never see the same packet
            order.sort_by(|a, b| a.chain.cmp(&b.chain));
            order
        };
        order(left, current) != order(current, left)
    }

    fn matches(&self, rules: &[FirewallRule]) -> bool {
        (0..self.families.len()).all(|family| self.family_matches(family, rules))
    }

    /// What the apply's first steps leave: mise's other rules removed, and
    /// a rule that is missing or that `unchanged` says changed added at the
    /// end, where UFW adds it.
    fn projected(&self, rules: &[FirewallRule], unchanged: impl Fn(&FirewallRule) -> bool) -> Self {
        let mut projected = self.clone();
        for (family, entries) in projected.families.iter_mut().enumerate() {
            let kept = ufw_family_rules(rules, family)
                .filter(|rule| unchanged(rule))
                .map(|rule| format!("mise:{}", rule.name))
                .collect::<Vec<_>>();
            entries.retain(|entry| {
                entry.unmanaged()
                    || entry
                        .comment
                        .as_deref()
                        .is_some_and(|comment| kept.iter().any(|kept| kept == comment))
            });
            for rule in ufw_family_rules(rules, family) {
                let comment = format!("mise:{}", rule.name);
                if !entries
                    .iter()
                    .any(|entry| entry.comment.as_deref() == Some(comment.as_str()))
                {
                    entries.push(UfwEntry {
                        comment: Some(comment),
                        chain: ufw_chain(rule).to_string(),
                        tuple: String::new(),
                    });
                }
            }
        }
        projected
    }

    /// Refuses, before anything changes, an apply whose rules could not be
    /// put in order (see [`ufw_arrangement`]): `self` is the layout before
    /// the apply.
    fn check_arrangement(
        &self,
        seen: &Self,
        projected: &Self,
        rules: &[FirewallRule],
        dir: &Path,
    ) -> Result<()> {
        for (family, entries) in projected.families.iter().enumerate() {
            let names = ufw_family_rules(rules, family)
                .map(|rule| rule.name.as_str())
                .collect::<Vec<_>>();
            ufw_arrangement(
                &self.families[family],
                &seen.families[family],
                entries,
                &names,
                &dir.join(UFW_FAMILY_FILES[family]),
            )?;
        }
        Ok(())
    }
}

/// The iptables chain UFW checks a rule in.
fn ufw_chain(rule: &FirewallRule) -> &'static str {
    if rule.direction == FirewallDirection::Outgoing {
        "ufw-user-output"
    } else {
        "ufw-user-input"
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

/// Puts mise's UFW rules in the request's order, each address family in one
/// step.
///
/// UFW knows a rule by everything but its comment: adding a rule it has only
/// updates the comment where the rule is, so its commands can move a rule
/// only by deleting it and adding it again, and the rule is gone in between.
/// Instead mise moves its rules within UFW's rule files, each into a place
/// one of its rules held (see [`ufw_arrangement`]), so the rules it does not
/// manage keep their places. It loads each file with `iptables-restore -n`,
/// which replaces that family's UFW chains in one transaction, loading back
/// the families already loaded if one fails, and then writes the files, so
/// that UFW reads the new order back. If the apply stops in between, status
/// reads the old order from the files and reports drift. It holds UFW's lock
/// throughout, from reading the files to writing them.
fn reorder_ufw_rules(
    ufw: &Path,
    files: &UfwFiles,
    before: &UfwBefore,
    request: &FirewallRequest,
) -> Result<()> {
    let active = ufw_active_at(ufw);
    // no `ufw` command changes the rule files while this holds UFW's lock,
    // so none of their changes is lost when the files are replaced
    let _lock = files.lock()?;
    let mut changes = vec![];
    let mut left = UfwLayout::default();
    let mut planned = UfwLayout::default();
    for family in files.families() {
        let path = files.path(family);
        let names = ufw_family_rules(&request.rules, family)
            .map(|rule| rule.name.as_str())
            .collect::<Vec<_>>();
        let current = files.read(family)?;
        left.families.push(current.entries());
        planned.families.push(current.entries());
        if let Some(arranged) = current.arranged_seen(
            &before.intended.families[family],
            &before.seen.families[family],
            &names,
            &path,
        )? {
            planned.families[family] = arranged.entries();
            changes.push(UfwFileChange {
                family,
                path,
                previous: current.render(),
                text: arranged.render(),
            });
        }
    }
    // if this apply stops partway through the reorder, the next one finishes
    // it rather than take mise's own moves for someone else's
    files.save_pending(&before.intended, left, Some(planned))?;
    commit_ufw_reorder(files, active, &changes, write_atomic)
}

/// One address family's rule file, before and after the reorder.
struct UfwFileChange {
    family: usize,
    path: PathBuf,
    previous: String,
    text: String,
}

/// Loads every changed family, then writes every file. If a step fails, it
/// puts back what the earlier steps changed: the previous order in each
/// family loaded and each file written, so UFW's live rules and its files
/// stay in the same order, and the families in the same order as each
/// other. A file that cannot be written back keeps its family's new order
/// live as well, so that the next apply sees what is left to do.
fn commit_ufw_reorder(
    files: &UfwFiles,
    active: bool,
    changes: &[UfwFileChange],
    write: impl Fn(&Path, &[u8], u32) -> Result<()>,
) -> Result<()> {
    let undo = |loaded: &[UfwFileChange], written: &[UfwFileChange]| {
        let mut failures = vec![];
        // a family whose file keeps the declared order keeps it live too, so
        // that UFW loads the same order from the file as it has now
        let mut kept = HashSet::new();
        for change in written {
            let restored = fs::metadata(&change.path)
                .map_err(jdx_err::Report::from)
                .and_then(|metadata| {
                    let mode = metadata.permissions().mode() & 0o7777;
                    write(&change.path, change.previous.as_bytes(), mode)
                });
            if let Err(error) = restored {
                failures.push(format!("writing {} back: {error:#}", change.path.display()));
                kept.insert(change.family);
            }
        }
        for change in loaded
            .iter()
            .filter(|change| !kept.contains(&change.family))
        {
            if let Err(error) = run_with_stdin(
                &files.restore[change.family],
                &["-n"],
                change.previous.as_bytes(),
            ) {
                failures.push(format!("loading {} back: {error:#}", change.path.display()));
            }
        }
        failures
    };
    let fail = |error: jdx_err::Report, step: &str, path: &Path, failures: Vec<String>| {
        let path = path.display();
        if failures.is_empty() {
            error.wrap_err(format!(
                "could not {step} {path} with mise's UFW rules in the declared order; the rules are unchanged"
            ))
        } else {
            error.wrap_err(format!(
                "could not {step} {path} with mise's UFW rules in the declared order, nor put back the previous order everywhere ({}); UFW's live rules may differ from its files: run the apply again to finish putting them in order, or `ufw reload` to load the order in the files",
                failures.join("; ")
            ))
        }
    };
    let loaded = if active { changes.len() } else { 0 };
    for (at, change) in changes[..loaded].iter().enumerate() {
        if let Err(error) = run_with_stdin(
            &files.restore[change.family],
            &["-n"],
            change.text.as_bytes(),
        ) {
            return Err(fail(error, "load", &change.path, undo(&changes[..at], &[])));
        }
    }
    for (at, change) in changes.iter().enumerate() {
        let written = fs::metadata(&change.path)
            .map_err(jdx_err::Report::from)
            .and_then(|metadata| {
                let mode = metadata.permissions().mode() & 0o7777;
                write(&change.path, change.text.as_bytes(), mode)
            });
        if let Err(error) = written {
            let failures = undo(&changes[..loaded], &changes[..at]);
            return Err(fail(error, "write", &change.path, failures));
        }
    }
    Ok(())
}

fn ufw_active_at(ufw: &Path) -> bool {
    command_output_path(ufw, &["status"]).is_ok_and(|output| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.trim() == "Status: active")
    })
}

/// Marks a dry-run line that explains a failure instead of naming a command.
const PREVIEW_NOTE: &str = "# ";

/// The live UFW layout before the apply, and as the apply's first steps
/// leave it, for the dry-run preview.
struct UfwPreviewLayout {
    before: UfwLayout,
    seen: UfwLayout,
    projected: UfwLayout,
}

impl UfwPreviewLayout {
    /// Whether apply would load a family with its rules rearranged: the
    /// same arrangement it uses, so an edited rule that goes back to its
    /// place counts.
    fn moves(&self, family: usize, rules: &[FirewallRule]) -> bool {
        let projected = &self.projected.families[family];
        let names = ufw_family_rules(rules, family)
            .map(|rule| rule.name.as_str())
            .collect::<Vec<_>>();
        ufw_arrangement(
            &self.before.families[family],
            &self.seen.families[family],
            projected,
            &names,
            Path::new(UFW_FAMILY_FILES[family]),
        )
        .is_ok_and(|order| !order.iter().copied().eq(0..projected.len()))
    }
}

fn ufw_preview_layout(rules: &[FirewallRule]) -> Result<UfwPreviewLayout> {
    let files = UfwFiles::system();
    let current = files.layout()?;
    let before = files.intended(&current)?;
    let added = ufw_added_rules()?
        .iter()
        .filter_map(|line| line.strip_prefix("ufw "))
        .filter_map(|line| shell_words::split(line).ok())
        .collect::<Vec<_>>();
    let projected = current.projected(rules, |rule| {
        added.iter().any(|tokens| ufw_rule_matches(tokens, rule))
    });
    Ok(UfwPreviewLayout {
        before,
        seen: current,
        projected,
    })
}

fn ufw_added_rules() -> Result<Vec<String>> {
    let ufw = mise_util::file::which("ufw").ok_or_else(|| err!("ufw not found"))?;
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
    let files = UfwFiles::system();
    // rules an apply left at the end are not in their places yet
    ufw_managed_rules_match(&parsed, &request.rules)
        && !files.pending()
        && files
            .layout()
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
        .ok_or_else(|| err!("firewall inspection did not include a dry-run preview"))
}

fn effective_preview_commands(
    effective: &FirewallRequest,
    backend: FirewallBackend,
    unit: Option<&BootUnitState>,
    ufw_layout: Option<&Result<UfwPreviewLayout>>,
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
        FirewallState::Enabled => {
            match backend {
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
                    let layout = ufw_layout.filter(|_| !effective.exclusive);
                    // apply checks the live layout before it changes
                    // anything, so a refusal is all it would do
                    let refusal = match layout {
                        Some(Err(error)) => Some(format!("{error:#}")),
                        Some(Ok(layout)) => layout
                            .before
                            .check_arrangement(
                                &layout.seen,
                                &layout.projected,
                                &effective.rules,
                                Path::new(UFW_RULES_DIR),
                            )
                            .err()
                            .map(|error| format!("{error:#}")),
                        None => None,
                    };
                    if let Some(refusal) = refusal {
                        return vec![vec![format!("{PREVIEW_NOTE}{refusal}")]];
                    }
                    if effective.exclusive {
                        commands.push(ufw(&UFW_RESET_ARGS));
                    }
                    for rule in &effective.rules {
                        let mut command = vec!["ufw".to_string()];
                        command.extend(render_ufw_rule(rule));
                        commands.push(command);
                    }
                    // the moves that put the rules in order, from the live layout
                    if let Some(Ok(layout)) = layout {
                        for family in 0..layout.projected.families.len() {
                            if layout.moves(family, &effective.rules) {
                                let path = Path::new(UFW_RULES_DIR).join(UFW_FAMILY_FILES[family]);
                                commands.push(vec![
                                    ["iptables-restore", "ip6tables-restore"][family].to_string(),
                                    "-n".to_string(),
                                    format!(
                                        "< {} with mise's rules in declared order",
                                        path.display()
                                    ),
                                ]);
                            }
                        }
                    }
                    commands.extend(ufw_finish_args(effective).iter().map(|args| ufw(args)));
                }
                FirewallBackend::Auto => unreachable!(),
            }
        }
    }
    let systemctl = |args: &[&str]| {
        std::iter::once("systemctl")
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    if effective.state == FirewallState::Enabled {
        match (backend, unit) {
            // the unit loads the published rules file last
            (FirewallBackend::Nftables, _) => {
                commands.push(systemctl(&["enable", NFT_UNIT]));
                commands.push(systemctl(&["reload-or-restart", NFT_UNIT]));
            }
            (_, Some(unit)) if !unit.running() || !unit.starts_at_boot() => {
                // firewalld has to run before firewall-cmd can configure it,
                // and is enabled at boot once its policies are in force
                if backend == FirewallBackend::Firewalld && !unit.running() {
                    commands.insert(0, systemctl(&["start", &unit.name]));
                }
                commands.push(systemctl(&["enable", "--now", &unit.name]));
            }
            _ => {}
        }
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

/// Starts firewalld if it is not running, and enables it if it would not start
/// at boot, which would drop mise's policies on the next boot.
fn ensure_firewalld_running() -> Result<PathBuf> {
    let firewall_cmd =
        mise_util::file::which("firewall-cmd").ok_or_else(|| err!("firewall-cmd not found"))?;
    if !backend_active(FirewallBackend::Firewalld) {
        let systemctl = mise_util::file::which("systemctl")
            .ok_or_else(|| err!("starting firewalld requires systemctl"))?;
        // only start it: an enabled apply enables it afterwards, and removing
        // mise's policies leaves its enablement as it was
        run(&systemctl, &["start", FIREWALLD_UNIT])?;
    }
    Ok(firewall_cmd)
}

fn read_state() -> Result<Option<FirewallStateFile>> {
    read_state_at(Path::new(STATE_PATH))
}

fn read_state_at(path: &Path) -> Result<Option<FirewallStateFile>> {
    let context = || format!("cannot read mise's firewall record {}", path.display());
    if !path.try_exists().wrap_err_with(context)? {
        return Ok(None);
    }
    let mut body = vec![];
    fs::File::open(path)
        .and_then(|mut file| file.read_to_end(&mut body))
        .wrap_err_with(context)?;
    Ok(Some(serde_json::from_slice(&body).wrap_err_with(context)?))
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
    stage_atomic(path, body, mode)?
        .persist(path)
        .map_err(|error| error.error)?;
    Ok(())
}

/// Writes `body` to a temporary file next to `path`, ready to be renamed
/// over it.
fn stage_atomic(path: &Path, body: &[u8], mode: u32) -> Result<tempfile::NamedTempFile> {
    let parent = path
        .parent()
        .ok_or_else(|| err!("{} has no parent", path.display()))?;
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
    Ok(temporary)
}

fn command_output(program: &str, args: &[&str]) -> Result<Output> {
    let path = mise_util::file::which(program).ok_or_else(|| err!("{program} not found"))?;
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

fn command_error(program: &str, args: &[&str], output: &Output) -> jdx_err::Report {
    err!(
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
        let rendered = render_nftables(&effective, "abc");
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

    /// A `user.rules` that UFW 0.36.2 wrote, with a rule mise does not
    /// manage and a limit rule that takes several iptables lines.
    const UFW_USER_RULES: &str = "*filter
:ufw-user-input - [0:0]
:ufw-user-output - [0:0]
:ufw-user-limit - [0:0]
:ufw-user-limit-accept - [0:0]
### RULES ###

### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in comment=6d6973653a737368
-A ufw-user-input -p tcp --dport 22 -j ACCEPT

### tuple ### allow tcp 25 0.0.0.0/0 any 0.0.0.0/0 in
-A ufw-user-input -p tcp --dport 25 -j ACCEPT

### tuple ### limit tcp 2222 0.0.0.0/0 any 10.0.0.0/8 in comment=6d6973653a6c696d
-A ufw-user-input -p tcp --dport 2222 -s 10.0.0.0/8 -m conntrack --ctstate NEW -m recent --set
-A ufw-user-input -p tcp --dport 2222 -s 10.0.0.0/8 -j ufw-user-limit-accept

### tuple ### deny any 53 0.0.0.0/0 any 0.0.0.0/0 out_eth0 comment=6d6973653a646e73
-A ufw-user-output -o eth0 -p tcp --dport 53 -j DROP

### tuple ### allow tcp 80 0.0.0.0/0 any 0.0.0.0/0 in comment=6d6973653a776562
-A ufw-user-input -p tcp --dport 80 -j ACCEPT

### END RULES ###

### RATE LIMITING ###
-A ufw-user-limit -j REJECT
-A ufw-user-limit-accept -j ACCEPT
### END RATE LIMITING ###
COMMIT
";

    #[test]
    fn ufw_rule_file_moves_only_mise_rules_into_their_own_places() {
        let file = UfwRulesFile::parse(UFW_USER_RULES);
        assert_eq!(file.render(), UFW_USER_RULES);
        let comments = |file: &UfwRulesFile| {
            file.rules
                .iter()
                .map(|rule| rule.comment.clone().unwrap_or_default())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            comments(&file),
            ["mise:ssh", "", "mise:lim", "mise:dns", "mise:web"]
        );
        let chains = file
            .entries()
            .into_iter()
            .map(|entry| entry.chain)
            .collect::<Vec<_>>();
        assert_eq!(
            chains,
            [
                "ufw-user-input",
                "ufw-user-input",
                "ufw-user-input",
                "ufw-user-output",
                "ufw-user-input"
            ]
        );
        let path = Path::new("user.rules");
        let arranged = |names: &[&str]| file.arranged(&file.entries(), names, path);
        assert!(arranged(&["ssh", "lim", "dns", "web"]).unwrap().is_none());
        // dns is an outgoing rule, so its place among the incoming ones does
        // not matter
        assert!(arranged(&["dns", "ssh", "lim", "web"]).unwrap().is_none());
        // lim would have to cross the rule mise does not manage
        let error = arranged(&["lim", "ssh", "dns", "web"]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("'lim' would have to move past rule 2 in user.rules"),
            "{error}"
        );

        let moved = arranged(&["ssh", "web", "lim", "dns"]).unwrap().unwrap();
        // the rule mise does not manage, and the outgoing rule, keep their
        // places
        assert_eq!(
            comments(&moved),
            ["mise:ssh", "", "mise:web", "mise:dns", "mise:lim"]
        );
        assert_eq!(moved.rules[1], file.rules[1]);
        assert_eq!(moved.rules[3], file.rules[3]);
        assert_eq!(moved.rules[4], file.rules[2]);
        assert_eq!(moved.head, file.head);
        assert_eq!(moved.tail, file.tail);
        let text = moved.render();
        assert!(text.starts_with("*filter\n") && text.ends_with("COMMIT\n"));
        assert_eq!(UfwRulesFile::parse(&text), moved);
    }

    /// A rule whose match changed is added again at the end; it goes back
    /// between the rules mise does not manage that it was between.
    #[test]
    fn ufw_rule_edited_ahead_of_another_rule_goes_back_to_its_place() {
        let file = UfwRulesFile::parse(UFW_USER_RULES);
        let mut after = file.clone();
        let ssh = after.rules.remove(0);
        after.rules.push(ssh);
        let moved = after
            .arranged(
                &file.entries(),
                &["ssh", "lim", "dns", "web"],
                Path::new("user.rules"),
            )
            .unwrap()
            .unwrap();
        let comments = moved
            .rules
            .iter()
            .map(|rule| rule.comment.clone().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(
            comments,
            ["mise:ssh", "", "mise:dns", "mise:lim", "mise:web"]
        );
    }

    /// An apply that stopped can leave a rule with its transition comment;
    /// the next apply's first steps give it back its `mise:` comment, and
    /// it keeps its place.
    #[test]
    fn ufw_rule_left_with_a_transition_comment_keeps_its_place() {
        let file = UfwRulesFile::parse(UFW_USER_RULES);
        let mut before = file.entries();
        before[0].comment = Some("mise-transition:a1B2c3D4:ssh".to_string());
        let names = ["ssh", "lim", "dns", "web"];
        let path = Path::new("user.rules");
        assert!(file.arranged(&before, &names, path).unwrap().is_none());
        // the preview projects it at the end
        let mut after = file.clone();
        let ssh = after.rules.remove(0);
        after.rules.push(ssh);
        let moved = after.arranged(&before, &names, path).unwrap().unwrap();
        // the incoming rules are back in their order; the outgoing rule's
        // place among them does not matter
        let incoming = |file: &UfwRulesFile| {
            file.rules
                .iter()
                .filter(|rule| rule.entry().chain == "ufw-user-input")
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(incoming(&moved), incoming(&file));
    }

    /// A rule that another `ufw` command adds while mise applies is not one
    /// mise's rules were behind, so none moves past it.
    #[test]
    fn ufw_rules_do_not_move_past_a_rule_added_meanwhile() {
        let file = UfwRulesFile::parse(UFW_USER_RULES);
        let added = UfwRuleBlock {
            comment: None,
            lines: vec![
                "### tuple ### deny tcp 80 0.0.0.0/0 any 0.0.0.0/0 in".to_string(),
                "-A ufw-user-input -p tcp --dport 80 -j DROP".to_string(),
            ],
        };
        // web was last; its match changed, so the first steps added it again
        // after the new rule
        let mut after = file.clone();
        after.rules.insert(4, added.clone());
        let names = ["ssh", "lim", "dns", "web"];
        let error = after
            .arranged(&file.entries(), &names, Path::new("user.rules"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("'web'") && error.contains("added or changed while"),
            "{error}"
        );

        // a rule `ufw insert` put ahead of one that did not change stays ahead
        // of it, even when mise's rules change places behind rule 25
        let mut after = file.clone();
        after.rules.insert(2, added.clone());
        let error = after
            .arranged(
                &file.entries(),
                &["ssh", "web", "lim", "dns"],
                Path::new("user.rules"),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("added or changed while"), "{error}");

        // appended after all of mise's rules, it stays there
        let mut after = file.clone();
        after.rules.push(added);
        assert_eq!(
            after
                .arranged(&file.entries(), &names, Path::new("user.rules"))
                .unwrap(),
            None
        );
    }

    fn ufw_entry(comment: Option<&str>) -> UfwEntry {
        UfwEntry {
            comment: comment.map(str::to_string),
            chain: "ufw-user-input".to_string(),
            tuple: format!("### tuple ### {comment:?}"),
        }
    }

    fn ufw_mise_entries(names: &[&str]) -> Vec<UfwEntry> {
        names
            .iter()
            .map(|name| ufw_entry(Some(&format!("mise:{name}"))))
            .collect()
    }

    /// `ufw show added` lists IPv6-only rules last, so each family's order
    /// comes from its own rule file.
    #[test]
    fn ufw_layout_checks_each_family_that_ufw_filters() {
        let ssh = request_with_ssh(None).rules.remove(0);
        let web = port_rule("web", FirewallAction::Allow, 8000, 8000);
        let mut deny_v6 = port_rule("deny-v6", FirewallAction::Deny, 8000, 8000);
        deny_v6.source = Some("2001:db8::/32".parse().unwrap());
        let mise = ufw_mise_entries;
        let rules = [ssh, web, deny_v6];
        let layout = UfwLayout {
            families: vec![mise(&["ssh", "web"]), mise(&["ssh", "deny-v6", "web"])],
        };
        assert!(layout.family_matches(0, &rules));
        assert!(!layout.family_matches(1, &rules));
        assert!(!layout.matches(&rules));
        // with IPV6=no UFW has no IPv6 rules to check
        let ipv4_only = UfwLayout {
            families: vec![mise(&["ssh", "web"])],
        };
        assert!(ipv4_only.matches(&rules));
        // a leftover rule of mise's is drift
        let mut leftover = ipv4_only.clone();
        leftover.families[0].push(ufw_entry(Some("mise-transition:a1B2c3D4:web")));
        assert!(!leftover.matches(&rules));
    }

    /// The preview projects where the apply's first steps leave each rule: a
    /// rule whose match changed is added again at the end.
    #[test]
    fn ufw_preview_lists_a_reorder_only_when_one_is_left() {
        let mut request = request_with_ssh(None);
        request.backend = FirewallBackend::Ufw;
        let deny = port_rule("deny-8000", FirewallAction::Deny, 8000, 8000);
        request.rules.insert(0, deny);
        let mut ipv4 = ufw_mise_entries(&["ssh", "deny-8000"]);
        ipv4.push(ufw_entry(None));
        let before = UfwLayout {
            families: vec![ipv4, ufw_mise_entries(&["ssh", "deny-8000"])],
        };
        let preview = |unchanged: &dyn Fn(&FirewallRule) -> bool| {
            let layout = Ok(UfwPreviewLayout {
                projected: before.projected(&request.rules, unchanged),
                seen: before.clone(),
                before: before.clone(),
            });
            effective_preview_commands(&request, FirewallBackend::Ufw, None, Some(&layout))
                .into_iter()
                .map(|command| command.join(" "))
                .filter(|command| command.contains("restore"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            preview(&|_| true),
            [
                "iptables-restore -n < /etc/ufw/user.rules with mise's rules in declared order",
                "ip6tables-restore -n < /etc/ufw/user6.rules with mise's rules in declared order",
            ]
        );
        // ssh changed, so the apply adds it again at the end, after the
        // IPv4 rule mise does not manage, and then moves it back ahead of
        // that rule; in IPv6 the end is already its place
        assert_eq!(
            preview(&|rule| rule.name != "ssh"),
            ["iptables-restore -n < /etc/ufw/user.rules with mise's rules in declared order"]
        );
    }

    /// When apply would refuse before changing anything, the dry run shows
    /// only that refusal.
    #[test]
    fn ufw_preview_shows_only_a_refusal() {
        let mut request = request_with_ssh(None);
        request.backend = FirewallBackend::Ufw;
        request
            .rules
            .push(port_rule("web", FirewallAction::Allow, 80, 80));
        let preview = |layout: Result<UfwPreviewLayout>| {
            effective_preview_commands(&request, FirewallBackend::Ufw, None, Some(&layout))
                .into_iter()
                .map(|command| command.join(" "))
                .collect::<Vec<_>>()
        };
        let unreadable = preview(Err(err!(
            "could not read UFW's rules from /etc/ufw/user.rules"
        )));
        assert_eq!(
            unreadable,
            ["# could not read UFW's rules from /etc/ufw/user.rules"]
        );

        // web is ahead of a rule mise does not manage, and ssh behind it
        let mut ipv4 = ufw_mise_entries(&["web"]);
        ipv4.push(ufw_entry(None));
        ipv4.extend(ufw_mise_entries(&["ssh"]));
        let before = UfwLayout {
            families: vec![ipv4, ufw_mise_entries(&["web", "ssh"])],
        };
        let crossing = preview(Ok(UfwPreviewLayout {
            projected: before.projected(&request.rules, |_| true),
            seen: before.clone(),
            before,
        }));
        assert_eq!(crossing.len(), 1, "{crossing:?}");
        assert!(
            crossing[0].starts_with("# UFW rule 'ssh' would have to move past rule 2"),
            "{crossing:?}"
        );
    }

    /// A stand-in for `ufw` that, like UFW 0.36, keeps one rule file per
    /// address family, reads the order back from it, knows a rule by
    /// everything but its comment, and ignores a delete whose comment
    /// differs. It logs every command, and every rule a delete removes, to
    /// `log`.
    const FAKE_UFW: &str = r#"#!/bin/sh
dir=$(dirname "$0"); echo "$*" >> "$dir/log"
for f in 4 6; do
  file=user.rules; [ $f = 6 ] && file=user6.rules
  touch "$dir/$file"; sed -n 's/^#cmd //p' "$dir/$file" > "$dir/v$f"
done
families() {
  addresses=$(printf '%s\n' "$1" | awk '{ for (i = 1; i < NF; i++) if ($i == "from" || $i == "to") print $(i + 1) }')
  case "$addresses" in *:*) echo 6 ;; *.*) echo 4 ;; *) echo 46 ;; esac
}
render() {
  for f in 4 6; do
    out=user.rules; [ $f = 6 ] && out=user6.rules
    { printf '*filter\n### RULES ###\n'
      while IFS= read -r l; do
        printf '\n### tuple ### fake comment=%s\n#cmd %s\n' "$(printf '%s' "${l##* comment }" | od -An -tx1 | tr -d ' \n')" "$l"
      done < "$dir/v$f"
      printf '\n### END RULES ###\nCOMMIT\n'; } > "$dir/$out"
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
      if grep -qxF -- "$line" "$dir/v$f"; then grep -vxF -- "$line" "$dir/v$f" > "$dir/t"; mv "$dir/t" "$dir/v$f"; found=1; echo "removed $line" >> "$dir/log"; fi
    done
    [ -n "$found" ] || echo "Could not delete non-existent rule"
  elif [ "$2" = reset ]; then : > "$dir/v4"; : > "$dir/v6"; fi
  render; exit 0 ;;
esac
line="$*"; spec="${line% comment *}"; updated=
for f in 4 6; do
  if awk -v s="$spec comment " 'index($0, s) == 1 { found = 1 } END { exit !found }' "$dir/v$f"; then
    awk -v s="$spec comment " -v l="$line" 'index($0, s) == 1 { print l; next } { print }' "$dir/v$f" > "$dir/t"; mv "$dir/t" "$dir/v$f"; updated=1
  fi
done
if [ -z "$updated" ]; then
  case "$(families "$line")" in *4*) echo "$line" >> "$dir/v4" ;; esac
  case "$(families "$line")" in *6*) echo "$line" >> "$dir/v6" ;; esac
fi
render
"#;

    /// A stand-in for `iptables-restore` that keeps what it loads, and fails
    /// while `fail-<name>` exists.
    fn fake_restore(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\n[ -f \"$(dirname \"$0\")/fail-{name}\" ] && exit 1\ncat > \"$(dirname \"$0\")/loaded-{name}\"\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn fake_ufw_files(dir: &Path) -> (PathBuf, UfwFiles) {
        let ufw = dir.join("ufw");
        fs::write(&ufw, FAKE_UFW).unwrap();
        fs::set_permissions(&ufw, fs::Permissions::from_mode(0o755)).unwrap();
        let files = UfwFiles {
            dir: dir.to_path_buf(),
            ipv6: true,
            restore: [
                fake_restore(dir, "iptables-restore"),
                fake_restore(dir, "ip6tables-restore"),
            ],
            lock: dir.join("ufw.lock"),
            pending: dir.join("ufw-order.json"),
        };
        (ufw, files)
    }

    /// An order that would move one of mise's rules past a rule mise does
    /// not manage is refused before the apply changes anything.
    #[test]
    fn ufw_refuses_to_move_a_rule_past_one_mise_does_not_manage() {
        let dir = tempfile::tempdir().unwrap();
        let (ufw, files) = fake_ufw_files(dir.path());
        let mut request = request_with_ssh(None);
        apply_ufw(&ufw, &files, &request).unwrap();
        run(
            &ufw,
            &[
                "deny", "proto", "tcp", "from", "any", "to", "any", "port", "8000",
            ],
        )
        .unwrap();
        request
            .rules
            .push(port_rule("allow-range", FirewallAction::Allow, 8000, 8010));
        apply_ufw(&ufw, &files, &request).unwrap();
        let before = fs::read_to_string(files.path(0)).unwrap();

        // moving allow-range ahead of ssh would put it ahead of the deny
        request.rules.reverse();
        fs::write(dir.path().join("log"), "").unwrap();
        let error = apply_ufw(&ufw, &files, &request).unwrap_err();
        assert!(
            error.to_string().contains("would have to move past rule 2"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(files.path(0)).unwrap(), before);
        assert_eq!(
            fs::read_to_string(dir.path().join("log")).unwrap(),
            "show added\n"
        );
    }

    /// When a file cannot be written, the families already loaded and the
    /// files already written go back to the previous order.
    #[test]
    fn ufw_reorder_puts_everything_back_when_a_file_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let (_, files) = fake_ufw_files(dir.path());
        let changes = (0..2)
            .map(|family| {
                let change = UfwFileChange {
                    family,
                    path: files.path(family),
                    previous: format!("previous {family}\n"),
                    text: format!("reordered {family}\n"),
                };
                fs::write(&change.path, &change.previous).unwrap();
                change
            })
            .collect::<Vec<_>>();
        let error = commit_ufw_reorder(&files, true, &changes, |path, body, mode| {
            if path.ends_with("user6.rules") {
                bail!("disk full");
            }
            write_atomic(path, body, mode)
        })
        .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("could not write"), "{error}");
        assert!(error.contains("the rules are unchanged"), "{error}");
        for (family, restore) in ["iptables-restore", "ip6tables-restore"].iter().enumerate() {
            let previous = format!("previous {family}\n");
            assert_eq!(fs::read_to_string(files.path(family)).unwrap(), previous);
            let loaded = fs::read_to_string(dir.path().join(format!("loaded-{restore}"))).unwrap();
            assert_eq!(loaded, previous);
        }
    }

    /// An apply moves all of mise's rules to the end before it puts them
    /// back, so if it fails in between, the next apply places them by the
    /// layout saved before it, and status reports drift until then.
    #[test]
    fn ufw_rules_left_at_the_end_go_back_by_the_saved_layout() {
        let dir = tempfile::tempdir().unwrap();
        let (_, files) = fake_ufw_files(dir.path());
        let file = UfwRulesFile::parse(UFW_USER_RULES);
        let saved = UfwLayout {
            families: vec![file.entries(), vec![]],
        };
        // mise's rules at the end, behind rule 25 that ssh was ahead of
        let mut left = file.clone();
        let ssh = left.rules.remove(0);
        left.rules.push(ssh);
        let current = UfwLayout {
            families: vec![left.entries(), vec![]],
        };
        assert_eq!(files.intended(&current).unwrap(), current);
        files.save_pending(&saved, current.clone(), None).unwrap();
        assert!(files.pending());
        let before = files.intended(&current).unwrap();
        assert_eq!(before, saved);
        let layout = |file: &UfwRulesFile| UfwLayout {
            families: vec![file.entries(), vec![]],
        };
        // rule 25 deleted since, or a rule added: nothing moved
        let mut deleted = left.clone();
        let rule_25 = deleted.rules.remove(0);
        // and it is gone from the order, so if it comes back after a retry
        // recorded its absence, it is a rule added since
        let without_25 = files.intended(&layout(&deleted)).unwrap();
        let mut expected = saved.clone();
        expected.families[0].retain(|entry| entry.tuple != rule_25.entry().tuple);
        assert_eq!(without_25, expected);
        files
            .save_pending(&without_25, layout(&deleted), None)
            .unwrap();
        let mut back = deleted.clone();
        back.rules.push(rule_25.clone());
        assert_eq!(files.intended(&layout(&back)).unwrap(), without_25);
        files.save_pending(&saved, current.clone(), None).unwrap();
        let mut added = left.clone();
        added.rules.insert(
            0,
            UfwRuleBlock {
                comment: None,
                lines: vec![
                    "### tuple ### deny tcp 99 0.0.0.0/0 any 0.0.0.0/0 in".to_string(),
                    "-A ufw-user-input -p tcp --dport 99 -j DROP".to_string(),
                ],
            },
        );
        assert_eq!(files.intended(&layout(&added)).unwrap(), saved);
        // a rule appended after the failed apply, behind mise's rules where
        // that apply left them, stays behind them, though the retry adds
        // them again after it
        let appended = UfwRuleBlock {
            comment: None,
            lines: vec![
                "### tuple ### allow tcp 27 0.0.0.0/0 any 0.0.0.0/0 in".to_string(),
                "-A ufw-user-input -p tcp --dport 27 -j ACCEPT".to_string(),
            ],
        };
        let mut seen = left.clone();
        seen.rules.push(appended.clone());
        let mut retried = file.clone();
        retried.rules.retain(|rule| rule.comment.is_none());
        retried.rules.push(appended.clone());
        retried.rules.extend(
            file.rules
                .iter()
                .filter(|rule| rule.comment.is_some())
                .cloned(),
        );
        let names = ["ssh", "lim", "dns", "web"];
        let placed = retried
            .arranged_seen(
                &saved.families[0],
                &seen.entries(),
                &names,
                Path::new("user.rules"),
            )
            .unwrap()
            .unwrap();
        let mut expected = file.clone();
        expected.rules.push(appended.clone());
        let incoming = |file: &UfwRulesFile| {
            file.rules
                .iter()
                .filter(|rule| rule.entry().chain == "ufw-user-input")
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(incoming(&placed), incoming(&expected));
        // inserted ahead of them instead, it stays ahead
        let mut seen = left.clone();
        seen.rules.insert(0, appended);
        let error = retried
            .arranged_seen(
                &saved.families[0],
                &seen.entries(),
                &names,
                Path::new("user.rules"),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("added or changed while"), "{error}");
        // rule 25 moved behind mise's rules since: mise does not guess
        let mut moved = deleted.clone();
        moved.rules.push(rule_25);
        let error = files.intended(&layout(&moved)).unwrap_err().to_string();
        assert!(error.contains("moved after an apply stopped"), "{error}");
        // an apply that stopped partway through its reorder left the order it
        // was putting in place: the retry finishes it
        let error = files.intended(&saved).unwrap_err().to_string();
        assert!(error.contains("moved after an apply stopped"), "{error}");
        files
            .save_pending(&saved, current.clone(), Some(saved.clone()))
            .unwrap();
        assert_eq!(files.intended(&saved).unwrap(), saved);
        files.save_pending(&saved, current.clone(), None).unwrap();
        let names = ["ssh", "lim", "dns", "web"];
        let moved = left
            .arranged(&before.families[0], &names, Path::new("user.rules"))
            .unwrap()
            .unwrap();
        assert_eq!(moved.entries()[0].comment.as_deref(), Some("mise:ssh"));
        // by where it is now, ssh would stay behind rule 25
        assert!(
            left.arranged(&current.families[0], &names, Path::new("user.rules"))
                .unwrap()
                .is_none_or(|file| file.entries()[0].comment.as_deref() != Some("mise:ssh"))
        );
        // a layout from before IPv6 was turned off no longer fits
        let ipv4_only = UfwLayout {
            families: vec![left.entries()],
        };
        assert_eq!(files.intended(&ipv4_only).unwrap(), ipv4_only);
        files.clear_pending().unwrap();
        files.clear_pending().unwrap();
        assert!(!files.pending());
    }

    #[test]
    fn ufw_reorder_keeps_a_file_it_cannot_write_back_in_force() {
        let dir = tempfile::tempdir().unwrap();
        let (_, files) = fake_ufw_files(dir.path());
        let changes = (0..2)
            .map(|family| {
                let change = UfwFileChange {
                    family,
                    path: files.path(family),
                    previous: format!("previous {family}\n"),
                    text: format!("reordered {family}\n"),
                };
                fs::write(&change.path, &change.previous).unwrap();
                change
            })
            .collect::<Vec<_>>();
        // IPv4's file is written, IPv6's fails, and so does writing IPv4's back
        let error = commit_ufw_reorder(&files, true, &changes, |path, body, mode| {
            if path.ends_with("user6.rules") || body.starts_with(b"previous") {
                bail!("disk full");
            }
            write_atomic(path, body, mode)
        })
        .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("run the apply again"), "{error}");
        // each family's live order is the one in its file
        for (family, restore, text) in [
            (0, "iptables-restore", "reordered 0\n"),
            (1, "ip6tables-restore", "previous 1\n"),
        ] {
            assert_eq!(fs::read_to_string(files.path(family)).unwrap(), text);
            let loaded = fs::read_to_string(dir.path().join(format!("loaded-{restore}"))).unwrap();
            assert_eq!(loaded, text);
        }
    }

    #[test]
    fn ufw_reorder_never_deletes_a_rule_and_a_failed_load_converges_next_time() {
        let dir = tempfile::tempdir().unwrap();
        let (ufw, files) = fake_ufw_files(dir.path());
        let names = |family: usize| {
            files.layout().unwrap().families[family]
                .iter()
                .filter_map(|entry| entry.comment.as_deref()?.strip_prefix("mise:"))
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        let mut request = request_with_ssh(None);
        request
            .rules
            .push(port_rule("deny-8000", FirewallAction::Deny, 8000, 8000));
        apply_ufw(&ufw, &files, &request).unwrap();
        assert_eq!(names(0), ["ssh", "deny-8000"]);

        // the IPv6 load fails: the IPv4 order is loaded back as it was, both
        // files keep it, and status sees the drift
        request.rules.reverse();
        fs::write(dir.path().join("log"), "").unwrap();
        fs::write(dir.path().join("fail-ip6tables-restore"), "").unwrap();
        let error = format!("{:#}", apply_ufw(&ufw, &files, &request).unwrap_err());
        assert!(
            error.contains("could not load") && error.contains("user6.rules"),
            "{error}"
        );
        assert!(error.contains("the rules are unchanged"), "{error}");
        assert_eq!(names(0), ["ssh", "deny-8000"]);
        assert_eq!(names(1), ["ssh", "deny-8000"]);
        assert!(!files.layout().unwrap().matches(&request.rules));
        let loaded = fs::read_to_string(dir.path().join("loaded-iptables-restore")).unwrap();
        assert!(
            loaded.find("mise:ssh").unwrap() < loaded.find("mise:deny-8000").unwrap(),
            "{loaded}"
        );
        // no rule was removed to move it
        let log = fs::read_to_string(dir.path().join("log")).unwrap();
        assert!(
            !log.lines().any(|line| line.starts_with("removed ")),
            "{log}"
        );

        fs::remove_file(dir.path().join("fail-ip6tables-restore")).unwrap();
        apply_ufw(&ufw, &files, &request).unwrap();
        assert_eq!(names(1), ["deny-8000", "ssh"]);
        assert!(files.layout().unwrap().matches(&request.rules));
    }

    #[test]
    fn nftables_rules_are_isolated_and_allow_before_default_policy() {
        let request = request_with_ssh(None);
        let rendered = render_nftables(&request, "abc");
        assert!(rendered.contains("add table inet mise_bootstrap"));
        assert!(rendered.contains("policy drop"));
        assert!(rendered.contains("tcp dport 22 accept comment \"mise:ssh\""));
        assert!(rendered.contains("mise-bootstrap:abc"));
    }

    #[test]
    fn nftables_rules_replace_the_table_in_one_transaction() {
        let rendered = render_nftables(&request_with_ssh(None), "abc");
        let lines = rendered.lines().take(3).collect::<Vec<_>>();
        assert_eq!(
            lines,
            [
                "add table inet mise_bootstrap",
                "delete table inet mise_bootstrap",
                "add table inet mise_bootstrap",
            ]
        );
    }

    #[test]
    fn nftables_unit_starts_before_the_network_without_default_dependencies() {
        let unit = render_nftables_unit(Path::new("/usr/sbin/nft"));
        for line in [
            "DefaultDependencies=no",
            "After=local-fs.target nftables.service",
            "Before=network-pre.target shutdown.target",
            "Conflicts=shutdown.target",
        ] {
            assert!(unit.lines().any(|candidate| candidate == line), "{line}");
        }
    }

    #[test]
    fn nftables_unit_never_deletes_the_table_before_loading_it() {
        let unit = render_nftables_unit(Path::new("/usr/sbin/nft"));
        let commands = unit
            .lines()
            .filter(|line| line.starts_with("ExecStart") || line.starts_with("ExecReload"))
            .collect::<Vec<_>>();
        assert_eq!(
            commands,
            [
                "ExecStart=/usr/sbin/nft -f /etc/mise/bootstrap/firewall.nft",
                "ExecReload=/usr/sbin/nft -f /etc/mise/bootstrap/firewall.nft",
            ]
        );
    }

    #[test]
    fn nftables_unit_follows_nftables_service_without_requiring_it() {
        let unit = render_nftables_unit(Path::new("/usr/sbin/nft"));
        assert!(unit.lines().any(|line| line == "PartOf=nftables.service"));
        assert!(
            unit.lines()
                .any(|line| line == "ReloadPropagatedFrom=nftables.service")
        );
        assert!(!unit.lines().any(|line| {
            ["Requires=", "Wants=", "BindsTo=", "Requisite="]
                .iter()
                .any(|key| line.starts_with(key) && line.contains("nftables.service"))
        }));
    }

    #[test]
    fn parses_boot_unit_state() {
        assert_eq!(
            parse_boot_unit_state(
                NFT_UNIT,
                "LoadState=loaded\nActiveState=inactive\nUnitFileState=enabled\n"
            ),
            Some(BootUnitState {
                name: NFT_UNIT.to_string(),
                active: "inactive".to_string(),
                enabled: "enabled".to_string(),
            })
        );
        assert_eq!(
            parse_boot_unit_state(
                UFW_UNIT,
                "LoadState=not-found\nActiveState=inactive\nUnitFileState=\n"
            ),
            None
        );
        // a masked unit can still be running, and never starts at boot
        let masked = parse_boot_unit_state(
            UFW_UNIT,
            "LoadState=masked\nActiveState=active\nUnitFileState=masked\n",
        )
        .unwrap();
        assert!(masked.running());
        assert!(!masked.starts_at_boot());
        assert!(!unit_matches(
            FirewallBackend::Ufw,
            FirewallState::Enabled,
            Some(&masked)
        ));
    }

    #[test]
    fn enabled_firewall_needs_its_boot_unit_active_and_enabled() {
        let unit = |active: &str, enabled: &str| BootUnitState {
            name: NFT_UNIT.to_string(),
            active: active.to_string(),
            enabled: enabled.to_string(),
        };
        for backend in [
            FirewallBackend::Nftables,
            FirewallBackend::Ufw,
            FirewallBackend::Firewalld,
        ] {
            assert!(unit_matches(
                backend,
                FirewallState::Enabled,
                Some(&unit("active", "enabled"))
            ));
            // rules loaded directly while the unit never ran
            assert!(!unit_matches(
                backend,
                FirewallState::Enabled,
                Some(&unit("inactive", "enabled"))
            ));
            assert!(!unit_matches(
                backend,
                FirewallState::Enabled,
                Some(&unit("active", "disabled"))
            ));
            // runtime enablement is gone after a reboot
            assert!(!unit_matches(
                backend,
                FirewallState::Enabled,
                Some(&unit("active", "enabled-runtime"))
            ));
        }
        assert!(!unit_matches(
            FirewallBackend::Nftables,
            FirewallState::Disabled,
            Some(&unit("active", "disabled"))
        ));
        assert!(unit_matches(
            FirewallBackend::Nftables,
            FirewallState::Disabled,
            Some(&unit("inactive", "disabled"))
        ));
        // an absent firewall removes even a stopped, disabled unit
        assert!(!unit_matches(
            FirewallBackend::Nftables,
            FirewallState::Absent,
            Some(&unit("inactive", "disabled"))
        ));
        assert!(unit_matches(
            FirewallBackend::Ufw,
            FirewallState::Absent,
            Some(&unit("active", "enabled"))
        ));
        // mise leaves UFW's own unit running when it disables its rules
        assert!(unit_matches(
            FirewallBackend::Ufw,
            FirewallState::Disabled,
            Some(&unit("active", "enabled"))
        ));
    }

    #[test]
    fn disabled_nftables_needs_a_unit_known_to_be_stopped() {
        let unit = |active: &str, enabled: &str| BootUnitState {
            name: NFT_UNIT.to_string(),
            active: active.to_string(),
            enabled: enabled.to_string(),
        };
        let matches = |unit: BootUnitState| {
            unit_matches(
                FirewallBackend::Nftables,
                FirewallState::Disabled,
                Some(&unit),
            )
        };
        assert!(matches(unit("inactive", "disabled")));
        assert!(!matches(unit("unknown", "unknown")));
        assert!(!matches(unit("active", "disabled")));
    }

    #[test]
    fn package_boot_unit_preflight_refuses_masked_and_missing_units() {
        let unit = |active: &str, enabled: &str| BootUnitState {
            name: FIREWALLD_UNIT.to_string(),
            active: active.to_string(),
            enabled: enabled.to_string(),
        };
        assert!(check_package_boot_unit(None, false, true).is_ok());
        assert!(check_package_boot_unit(Some(&unit("active", "enabled")), false, true).is_ok());
        assert!(check_package_boot_unit(Some(&unit("inactive", "disabled")), true, true).is_ok());
        assert!(check_package_boot_unit(Some(&unit("inactive", "disabled")), false, true).is_err());
        assert!(
            check_package_boot_unit(Some(&unit("active", "enabled-runtime")), false, true).is_err()
        );
        for masked in ["masked", "masked-runtime"] {
            let err = check_package_boot_unit(Some(&unit("inactive", masked)), true, true)
                .unwrap_err()
                .to_string();
            assert!(err.contains("is masked"), "{err}");
        }
        let err = check_package_boot_unit(Some(&unit("inactive", "not-found")), true, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("was not found"), "{err}");
        let err = check_package_boot_unit(Some(&unit("inactive", "bad-setting")), true, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot be loaded"), "{err}");
        for unknown in [
            unit("unknown", "unknown"),
            unit("active", "unknown"),
            unit("unknown", "enabled"),
        ] {
            let err = check_package_boot_unit(Some(&unknown), true, true)
                .unwrap_err()
                .to_string();
            assert!(err.contains("could not inspect"), "{err}");
        }

        // removing policies from a stopped firewalld only starts it
        assert!(check_package_boot_unit(Some(&unit("inactive", "disabled")), true, false).is_ok());
        assert!(check_package_boot_unit(Some(&unit("active", "masked")), false, false).is_ok());
        assert!(check_package_boot_unit(Some(&unit("active", "unknown")), false, false).is_ok());
        assert!(check_package_boot_unit(Some(&unit("unknown", "disabled")), true, false).is_err());
        assert!(check_package_boot_unit(Some(&unit("inactive", "masked")), true, false).is_err());
        assert!(
            check_package_boot_unit(Some(&unit("inactive", "not-found")), true, false).is_err()
        );
    }

    #[test]
    fn removal_disables_every_unit_mise_enabled_and_keeps_failures() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enabled");
        record_enabled_unit(&path, UFW_UNIT).unwrap();
        record_enabled_unit(&path, FIREWALLD_UNIT).unwrap();
        record_enabled_unit(&path, UFW_UNIT).unwrap();
        assert_eq!(enabled_units(&path).unwrap(), [UFW_UNIT, FIREWALLD_UNIT]);

        // a backend switch disables only the old backend's unit
        let disabled = std::cell::RefCell::new(vec![]);
        restore_boot_units_with(&path, Some(UFW_UNIT), |unit| {
            disabled.borrow_mut().push(unit.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(*disabled.borrow(), [UFW_UNIT]);
        assert_eq!(enabled_units(&path).unwrap(), [FIREWALLD_UNIT]);

        // a unit that cannot be disabled stays listed for the next removal
        record_enabled_unit(&path, UFW_UNIT).unwrap();
        restore_boot_units_with(&path, None, |unit| {
            if unit == FIREWALLD_UNIT {
                bail!("refused")
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(enabled_units(&path).unwrap(), [FIREWALLD_UNIT]);
        restore_boot_units_with(&path, None, |_| Ok(())).unwrap();
        assert!(!path.exists());

        // an unreadable record fails closed instead of reading as empty or
        // being overwritten
        fs::write(&path, [0xff]).unwrap();
        assert!(enabled_units(&path).is_err());
        assert!(record_enabled_unit(&path, UFW_UNIT).is_err());
        assert!(restore_boot_units_with(&path, None, |_| Ok(())).is_err());
        assert_eq!(fs::read(&path).unwrap(), [0xff]);
    }

    #[test]
    fn nftables_boot_unit_preflight_refuses_masked_symlinks_and_unknown_states() {
        let dir = tempfile::tempdir().unwrap();
        let unit_path = dir.path().join(NFT_UNIT);
        let unit = |active: &str, enabled: &str| BootUnitState {
            name: NFT_UNIT.to_string(),
            active: active.to_string(),
            enabled: enabled.to_string(),
        };
        assert!(check_nftables_boot_unit(&unit_path, None).is_ok());
        assert!(check_nftables_boot_unit(&unit_path, Some(&unit("inactive", "disabled"))).is_ok());
        assert!(check_nftables_boot_unit(&unit_path, Some(&unit("unknown", "unknown"))).is_err());

        std::os::unix::fs::symlink("/dev/null", &unit_path).unwrap();
        let err = check_nftables_boot_unit(&unit_path, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is masked"), "{err}");
        let err = check_nftables_boot_unit(&unit_path, Some(&unit("unknown", "unknown")))
            .unwrap_err()
            .to_string();
        assert!(err.contains("is masked"), "{err}");
    }

    #[test]
    fn absent_firewall_removes_a_leftover_boot_unit() {
        let mut request = request_with_ssh(None);
        request.state = FirewallState::Absent;
        let inspection = |unit: Option<BootUnitState>| FirewallInspection {
            backend: Some(FirewallBackend::Nftables),
            managed: false,
            exact: unit.is_none(),
            active: false,
            reason: None,
            current_rules: None,
            preview: None,
            unit,
            undeclared_rules: vec![],
        };
        request.inspection = Some(inspection(Some(BootUnitState {
            name: NFT_UNIT.to_string(),
            active: "inactive".to_string(),
            enabled: "enabled".to_string(),
        })));
        assert_eq!(request.plans()[0].action, ResourceAction::Remove);
        request.inspection = Some(inspection(None));
        assert_eq!(request.plans()[0].action, ResourceAction::Noop);
    }

    #[test]
    fn status_reports_the_boot_unit_state() {
        let mut request = request_with_ssh(None);
        request.inspection = Some(FirewallInspection {
            backend: Some(FirewallBackend::Nftables),
            managed: true,
            exact: false,
            active: true,
            reason: None,
            current_rules: None,
            preview: None,
            unit: Some(BootUnitState {
                name: NFT_UNIT.to_string(),
                active: "inactive".to_string(),
                enabled: "enabled".to_string(),
            }),
            undeclared_rules: vec![],
        });
        let plan = &request.plans()[0];
        assert_eq!(
            plan.current,
            "managed drift via nftables; mise-bootstrap-firewall.service inactive, enabled"
        );
        assert_eq!(plan.action, ResourceAction::Update);
    }

    #[test]
    fn preview_starts_the_boot_unit() {
        let request = request_with_ssh(None);
        let commands = effective_preview_commands(&request, FirewallBackend::Nftables, None, None);
        let tail = commands[commands.len() - 2..]
            .iter()
            .map(|command| command.join(" "))
            .collect::<Vec<_>>();
        assert_eq!(
            tail,
            [
                "systemctl enable mise-bootstrap-firewall.service",
                "systemctl reload-or-restart mise-bootstrap-firewall.service"
            ]
        );
        let stopped = BootUnitState {
            name: FIREWALLD_UNIT.to_string(),
            active: "active".to_string(),
            enabled: "disabled".to_string(),
        };
        let commands =
            effective_preview_commands(&request, FirewallBackend::Firewalld, Some(&stopped), None);
        // running firewalld is enabled at boot only after its policies
        assert!(commands[0][0] == "firewall-cmd", "{commands:?}");
        assert_eq!(
            commands.last().unwrap().join(" "),
            "systemctl enable --now firewalld.service"
        );
        let stopped = BootUnitState {
            active: "inactive".to_string(),
            ..stopped
        };
        let commands =
            effective_preview_commands(&request, FirewallBackend::Firewalld, Some(&stopped), None);
        assert_eq!(commands[0].join(" "), "systemctl start firewalld.service");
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
        let rendered = render_nftables(&request, "abc");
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
            unit: None,
            undeclared_rules: vec![],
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
            unit: None,
            undeclared_rules: vec![],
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
            unit: None,
            undeclared_rules: vec![],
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
            unit: None,
            undeclared_rules: vec![],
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
        let commands = effective_preview_commands(&request, FirewallBackend::Ufw, None, None)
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
        let commands = effective_preview_commands(&request, FirewallBackend::Ufw, None, None);
        assert!(!commands.contains(&vec![
            "ufw".to_string(),
            "--force".to_string(),
            "reset".to_string()
        ]));
    }

    fn inspected(request: &mut FirewallRequest, undeclared: Vec<FirewallRule>) {
        request.inspection = Some(FirewallInspection {
            backend: Some(FirewallBackend::Nftables),
            managed: true,
            exact: true,
            active: true,
            reason: None,
            current_rules: Some(request.rules.clone()),
            preview: None,
            unit: None,
            undeclared_rules: undeclared,
        });
    }

    fn tailscale_rule() -> FirewallRule {
        FirewallRule {
            name: "tailscale".to_string(),
            state: FirewallRuleState::Present,
            direction: FirewallDirection::Incoming,
            action: FirewallAction::Allow,
            port: Some(FirewallPort {
                start: 41641,
                end: 41641,
            }),
            protocol: Some(FirewallProtocol::Udp),
            source: None,
            destination: None,
            interface: None,
        }
    }

    #[test]
    fn undeclared_rules_are_the_recorded_ones_the_config_no_longer_names() {
        let mut recorded = request_with_ssh(None);
        recorded.rules.push(tailscale_rule());
        let mut gone = tailscale_rule();
        gone.name = "old".to_string();
        gone.state = FirewallRuleState::Absent;
        recorded.rules.push(gone);
        let state = FirewallStateFile {
            backend: FirewallBackend::Nftables,
            digest: "abc".to_string(),
            live_fingerprint: None,
            request: recorded,
        };
        let declared = request_with_ssh(None);
        let names = undeclared_rules(&declared, Some(&state))
            .into_iter()
            .map(|rule| rule.name)
            .collect::<Vec<_>>();
        assert_eq!(names, ["tailscale"]);
        assert!(undeclared_rules(&declared, None).is_empty());
    }

    #[test]
    fn status_lists_rules_kept_on_record_that_the_config_no_longer_declares() {
        let mut request = request_with_ssh(None);
        inspected(&mut request, vec![tailscale_rule()]);
        let plans = request.plans();
        let kept = plans
            .iter()
            .find(|plan| plan.id == ResourceId::new("firewall-rule", "tailscale"))
            .expect("the undeclared rule is listed");
        assert_eq!(kept.action, ResourceAction::Noop);
        assert_eq!(
            kept.current,
            "incoming allow udp port 41641; not declared, kept on record"
        );
        assert!(kept.desired.contains("not exclusive"), "{}", kept.desired);
        assert!(
            kept.desired
                .contains("name = \"tailscale\" and state = \"absent\""),
            "{}",
            kept.desired
        );
        assert!(
            kept.desired.contains("exclusive = true"),
            "{}",
            kept.desired
        );
    }

    #[test]
    fn exclusive_status_shows_undeclared_rules_being_removed() {
        let mut request = request_with_ssh(None);
        request.exclusive = true;
        inspected(&mut request, vec![tailscale_rule()]);
        let plans = request.plans();
        let removed = plans
            .iter()
            .find(|plan| plan.id == ResourceId::new("firewall-rule", "tailscale"))
            .expect("the undeclared rule is listed");
        assert_eq!(removed.action, ResourceAction::Remove);
        assert_eq!(removed.desired, "absent");
    }

    #[test]
    fn disabled_exclusive_status_says_undeclared_rules_are_only_forgotten() {
        for (backend, desired) in [
            (
                FirewallBackend::Ufw,
                "dropped from mise's record; disabled UFW keeps it in its own rules",
            ),
            (
                FirewallBackend::Nftables,
                "dropped from mise's record; the disabled firewall does not enforce it",
            ),
        ] {
            let mut request = request_with_ssh(None);
            request.exclusive = true;
            request.state = FirewallState::Disabled;
            inspected(&mut request, vec![tailscale_rule()]);
            request.inspection.as_mut().unwrap().backend = Some(backend);
            let plans = request.plans();
            let row = plans
                .iter()
                .find(|plan| plan.id == ResourceId::new("firewall-rule", "tailscale"))
                .unwrap();
            assert_eq!(row.action, ResourceAction::Remove);
            assert_eq!(row.desired, desired);
        }
    }

    /// A kept rule the live firewall cannot be checked against is applied
    /// again, so it must not turn a fixable plan into an unknown one.
    #[test]
    fn a_record_that_cannot_be_checked_is_unknown_not_absent() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("bootstrap").join("firewall.json");
        assert!(recorded_without_config_plans_at(&state).is_empty());
        fs::create_dir(state.parent().unwrap()).unwrap();
        fs::write(&state, "{}").unwrap();
        let plans = recorded_without_config_plans_at(&state);
        assert_eq!(plans[0].action, ResourceAction::Noop);
        // a directory the caller cannot enter, as a non-root status sees a
        // record root wrote with umask 077; root can enter it anyway
        let parent = state.parent().unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o000)).unwrap();
        let blocked = state.try_exists().is_err();
        let plans = recorded_without_config_plans_at(&state);
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
        if blocked {
            assert_eq!(plans[0].action, ResourceAction::Unknown);
            assert!(
                plans[0].current.contains("run status as root"),
                "{}",
                plans[0].current
            );
        }
    }

    #[test]
    fn an_unreadable_record_is_an_error_not_no_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("firewall.json");
        assert!(read_state_at(&path).unwrap().is_none());
        fs::write(&path, "{ not json").unwrap();
        let error = read_state_at(&path).unwrap_err();
        assert!(
            format!("{error:#}").contains("cannot read mise's firewall record"),
            "{error:#}"
        );
    }

    #[test]
    fn a_failed_inspection_makes_the_firewall_unknown() {
        let mut request = request_with_ssh(None);
        request.inspection = Some(FirewallInspection {
            backend: None,
            managed: true,
            exact: false,
            active: false,
            reason: Some("cannot read mise's firewall record".to_string()),
            current_rules: None,
            preview: None,
            unit: None,
            undeclared_rules: vec![],
        });
        let plans = request.plans();
        assert_eq!(plans[0].action, ResourceAction::Unknown);
        assert!(firewall_change_is_unsafe(&plans));
    }

    #[test]
    fn unverified_kept_rules_stay_actionable() {
        let mut request = request_with_ssh(None);
        request.rules.clear();
        inspected(&mut request, vec![tailscale_rule()]);
        let inspection = request.inspection.as_mut().unwrap();
        inspection.exact = false;
        inspection.current_rules = None;
        let plans = request.plans();
        assert!(
            plans
                .iter()
                .all(|plan| plan.action != ResourceAction::Unknown),
            "{plans:?}"
        );
        assert_eq!(plans[1].action, ResourceAction::Update);
        // a disabled apply leaves a kept rule alone
        request.state = FirewallState::Disabled;
        let row = request.plans().remove(1);
        assert_eq!(row.action, ResourceAction::Noop);
        assert!(
            row.desired.starts_with("kept on record, not enforced"),
            "{}",
            row.desired
        );
        request.state = FirewallState::Enabled;
        // a firewall found in force verified the kept rule with it
        request.inspection.as_mut().unwrap().exact = true;
        assert_eq!(request.plans()[1].action, ResourceAction::Noop);
        request.inspection.as_mut().unwrap().exact = false;
        // an inspection that failed shows the kept rule, as unknown
        request.inspection.as_mut().unwrap().reason = Some("backend unavailable".to_string());
        let row = request.plans().remove(1);
        assert_eq!(row.action, ResourceAction::Unknown);
        assert!(
            row.current.contains("backend unavailable"),
            "{}",
            row.current
        );
        request.inspection.as_mut().unwrap().reason = None;
        request.exclusive = true;
        assert_eq!(request.plans()[1].action, ResourceAction::Remove);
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
            unit: None,
            undeclared_rules: vec![],
        });
        assert_eq!(preview_commands(&request).unwrap(), preview.as_slice());
        apply(&request, true, true).unwrap();

        request.inspection.as_mut().unwrap().preview = None;
        assert!(preview_commands(&request).is_err());
    }
}
