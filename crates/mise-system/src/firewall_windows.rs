//! `[bootstrap.windows.firewall]`: rules in the Windows firewall. mise marks its own rules with a
//! group, and changes no others. Whether the firewall is on, and what it does with traffic that no
//! rule matches, stays as it is, with a warning when that makes mise's rules useless.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use ipnet::IpNet;
use jdx_err::{Result, WrapErr, bail};

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourcePlan};
use crate::windows_firewall::{self as windows, Firewall, Rule};
use crate::windows_lock::Lock;
use crate::windows_security::{ELEVATION_HINT, is_elevated};

use mise_config::firewall::{
    FirewallDirection, FirewallPortToml, FirewallRuleState, WindowsFirewallAction,
    WindowsFirewallProfile, WindowsFirewallProtocol, WindowsFirewallRuleTomlConfig,
    WindowsFirewallTomlConfig,
};

/// The group of every rule that mise made.
const GROUP: &str = "mise bootstrap";

/// The rules for the Windows firewall, or `None` for a `[bootstrap.linux.firewall]` that status
/// reports as unsupported here.
#[derive(Clone, Debug)]
pub struct FirewallRequest {
    windows: Option<WindowsRequest>,
}

#[derive(Clone, Debug)]
struct WindowsRequest {
    allow_lockout: bool,
    rules: Vec<DeclaredRule>,
    ssh: Ssh,
    /// What the firewall is now, or why mise refuses to change it.
    inspection: Option<std::result::Result<Firewall, String>>,
}

#[derive(Clone, Debug)]
struct DeclaredRule {
    name: String,
    present: bool,
    description: String,
    rule: Rule,
}

/// How mise was started.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Ssh {
    No,
    /// Through SSH, or possibly so. What could not be found out is `None`.
    Session {
        connection: Option<SshConnection>,
        /// The path of the SSH server's program, in lower case.
        program: Option<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SshConnection {
    peer: IpAddr,
    server: IpAddr,
    server_port: u16,
}

/// Whether a rule matches the SSH connection. mise protects a rule that maybe does, but relies
/// only on one that does.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Coverage {
    No,
    Maybe,
    Yes,
}

/// What one declared rule needs.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Change {
    None,
    Create,
    /// Replace these rules, which are mise's own.
    Replace(Vec<String>),
    Remove(Vec<String>),
    /// Another rule has the name, and Windows finds rules by name.
    Refused,
}

pub fn prepare_request_from_config(config: &Config) -> Result<Option<FirewallRequest>> {
    if configured(config, |bootstrap| bootstrap.linux.firewall.is_some()) {
        warn_once!("ignoring [bootstrap.linux.firewall] on non-Linux host");
    }
    if configured(config, |bootstrap| bootstrap.macos.firewall.is_some()) {
        warn_once!("ignoring [bootstrap.macos.firewall] on non-macOS host");
    }
    // From the most global file to the most local one.
    let merged = config
        .config_files()
        .values()
        .rev()
        .filter_map(|cf| cf.bootstrap_config()?.windows.firewall)
        .reduce(WindowsFirewallTomlConfig::merge);
    Ok(match merged {
        Some(toml) => Some(FirewallRequest {
            windows: Some(WindowsRequest::from_toml(toml, Ssh::detect())?),
        }),
        None => None,
    })
}

fn configured(
    config: &Config,
    has: impl Fn(&mise_config::bootstrap::BootstrapTomlConfig) -> bool,
) -> bool {
    config
        .config_files()
        .values()
        .any(|cf| cf.bootstrap_config().is_some_and(|config| has(&config)))
}

/// The explicit `mise bootstrap firewall apply` refuses a firewall it cannot manage here.
pub fn request_from_config(config: &Config) -> Result<Option<FirewallRequest>> {
    if let Some(mut request) = prepare_request_from_config(config)? {
        inspect_request(&mut request)?;
        return Ok(Some(request));
    }
    for (key, set) in [
        (
            "linux",
            configured(config, |bootstrap| bootstrap.linux.firewall.is_some()),
        ),
        (
            "macos",
            configured(config, |bootstrap| bootstrap.macos.firewall.is_some()),
        ),
    ] {
        if set {
            bail!(
                "[bootstrap.{key}.firewall] does not apply to Windows; use [bootstrap.windows.firewall]"
            );
        }
    }
    Ok(None)
}

pub fn status_request_from_config(config: &Config) -> Result<Option<FirewallRequest>> {
    if let Some(mut request) = prepare_request_from_config(config)? {
        inspect_request(&mut request)?;
        return Ok(Some(request));
    }
    Ok(
        configured(config, |bootstrap| bootstrap.linux.firewall.is_some())
            .then_some(FirewallRequest { windows: None }),
    )
}

/// Only a Linux firewall is kept on record without a declaration.
pub fn recorded_without_config_plans() -> Vec<ResourcePlan> {
    vec![]
}

pub fn validate_request(request: &FirewallRequest) -> Result<()> {
    match &request.windows {
        Some(request) => request.check_lockout(&windows::inspect()?),
        None => Ok(()),
    }
}

/// Read the firewall. A change that mise refuses is reported as unknown, so that commands that
/// only read still work.
pub fn inspect_request(request: &mut FirewallRequest) -> Result<()> {
    if let Some(request) = &mut request.windows {
        let firewall = windows::inspect();
        if let Ok(firewall) = &firewall {
            for warning in warnings(firewall) {
                warn_once!("firewall: {warning}");
            }
        }
        request.inspection = Some(
            firewall
                .and_then(|firewall| request.check_lockout(&firewall).map(|()| firewall))
                .map_err(|error| error.to_string()),
        );
    }
    Ok(())
}

/// Why the active profiles can make mise's rules useless.
fn warnings(firewall: &Firewall) -> Vec<String> {
    let mut warnings = vec![];
    for profile in &firewall.profiles {
        let name = profile.name;
        if !profile.enabled {
            warnings.push(format!(
                "the active {name} profile of the Windows firewall is off, so no rule protects this computer there"
            ));
        } else if profile.blocks_all_incoming {
            warnings.push(format!(
                "the active {name} profile of the Windows firewall blocks all incoming connections, also those that a rule allows"
            ));
        } else if profile.allows_incoming {
            warnings.push(format!(
                "the active {name} profile of the Windows firewall allows incoming traffic by default, so rules that allow some protect nothing"
            ));
        }
    }
    if firewall.group_policy {
        warnings.push(
            "Group Policy manages the Windows firewall, so these rules can have no effect"
                .to_string(),
        );
    }
    warnings
}

impl FirewallRequest {
    pub fn policy_id(&self) -> ResourceId {
        let platform = if self.windows.is_some() {
            "windows"
        } else {
            "linux"
        };
        ResourceId::new("firewall", platform)
    }

    pub fn plans(&self) -> Vec<ResourcePlan> {
        match &self.windows {
            Some(request) => request.plans(self.policy_id()),
            None => vec![ResourcePlan::new(
                self.policy_id(),
                "unsupported platform",
                "configured Linux firewall",
                ResourceAction::Unknown,
            )],
        }
    }
}

pub fn apply(request: &FirewallRequest, dry_run: bool, yes: bool) -> Result<()> {
    let Some(windows_request) = &request.windows else {
        bail!("[bootstrap.linux.firewall] is only supported on Linux");
    };
    let plans = request.plans();
    let unknown = plans
        .iter()
        .filter(|plan| plan.action == ResourceAction::Unknown)
        .collect::<Vec<_>>();
    if !unknown.is_empty() {
        if let (false, Some(plan)) = (dry_run, unknown.first()) {
            bail!("refusing to change the firewall: {}", plan.current);
        }
        for plan in unknown {
            warn!(
                "would not change {}: current {}, desired {} (manual action required)",
                plan.id, plan.current, plan.desired
            );
        }
        return Ok(());
    }
    let changes = plans
        .iter()
        .filter(|plan| plan.action != ResourceAction::Noop)
        .collect::<Vec<_>>();
    if changes.is_empty() {
        info!("firewall: already converged");
        return Ok(());
    }
    if dry_run {
        for plan in changes {
            let (name, desired) = (&plan.id.name, &plan.desired);
            miseprintln!(
                "{}",
                match plan.action {
                    ResourceAction::Create => format!("would add firewall rule {name}: {desired}"),
                    ResourceAction::Remove => format!("would remove firewall rule {name}"),
                    _ => format!("would change firewall rule {name}: {desired}"),
                }
            );
        }
        return Ok(());
    }
    if !is_elevated() {
        bail!("cannot change the firewall: {ELEVATION_HINT}");
    }
    let removes = changes
        .iter()
        .any(|plan| plan.action == ResourceAction::Remove);
    if mise_ui::prompt::should_ask(yes)
        && !mise_ui::prompt::confirm(format!(
            "firewall: apply {} change(s){}?",
            changes.len(),
            if removes { ", including removals" } else { "" }
        ))?
        .is_yes()
    {
        info!("firewall: skipped");
        return Ok(());
    }
    let _lock = Lock::take("firewall").wrap_err("failed to lock the firewall")?;
    windows::with_policy(|policy| windows_request.apply(policy))?;
    info!("firewall: applied changes");
    Ok(())
}

pub fn inspect_privileged_plan_from_stdin() -> Result<()> {
    bail!("the elevated firewall inspection is only used on Linux")
}

pub fn apply_privileged_plan_from_stdin() -> Result<()> {
    bail!("mise does not ask for administrator rights on Windows")
}

impl WindowsRequest {
    fn from_toml(config: WindowsFirewallTomlConfig, ssh: Ssh) -> Result<Self> {
        for (key, set) in [
            ("backend", config.backend.is_some()),
            ("state", config.state.is_some()),
            ("default_incoming", config.default_incoming.is_some()),
            ("default_outgoing", config.default_outgoing.is_some()),
            ("exclusive", config.exclusive.is_some()),
        ] {
            if set {
                bail!(
                    "[bootstrap.windows.firewall] does not support {key}: on Windows mise manages only its own rules. It does not turn the firewall on or off, change what happens to traffic that no rule matches, or remove other rules"
                );
            }
        }
        let mut names = HashSet::new();
        let rules = config
            .rules
            .into_iter()
            .map(|rule| {
                if !names.insert(rule.name.to_ascii_lowercase()) {
                    bail!("firewall rule '{}' is declared more than once", rule.name);
                }
                let name = rule.name.clone();
                DeclaredRule::from_toml(rule).wrap_err_with(|| format!("firewall rule '{name}'"))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            allow_lockout: config.allow_lockout.unwrap_or_default(),
            rules,
            ssh,
            inspection: None,
        })
    }

    fn plans(&self, policy_id: ResourceId) -> Vec<ResourcePlan> {
        let desired = "left as it is";
        let firewall = match &self.inspection {
            Some(Ok(firewall)) => firewall,
            inspection => {
                let reason = match inspection {
                    Some(Err(reason)) => reason,
                    _ => "not inspected",
                };
                return vec![ResourcePlan::new(
                    policy_id,
                    reason,
                    desired,
                    ResourceAction::Unknown,
                )];
            }
        };
        let mut plans = vec![ResourcePlan::new(
            policy_id,
            describe_profiles(firewall),
            desired,
            ResourceAction::Noop,
        )];
        for declared in &self.rules {
            let (current, action) = match declared.change(firewall) {
                Change::None if declared.present => ("present", ResourceAction::Noop),
                Change::None => ("absent", ResourceAction::Noop),
                Change::Create => ("absent", ResourceAction::Create),
                Change::Replace(_) => ("differs", ResourceAction::Update),
                Change::Remove(_) => ("present", ResourceAction::Remove),
                Change::Refused => (
                    "a rule that mise did not make has the name",
                    ResourceAction::Unknown,
                ),
            };
            let mut plan = ResourcePlan::new(
                ResourceId::new("firewall-rule", &declared.name),
                current,
                if declared.present {
                    declared.description.as_str()
                } else {
                    "absent"
                },
                action,
            );
            plan.needs_sudo =
                !is_elevated() && !matches!(action, ResourceAction::Noop | ResourceAction::Unknown);
            plans.push(plan);
        }
        plans
    }

    /// Refuse changes that can end the SSH session that mise runs in.
    fn check_lockout(&self, firewall: &Firewall) -> Result<()> {
        if self.allow_lockout || self.ssh == Ssh::No {
            return Ok(());
        }
        let active = |only_blocking: bool| {
            firewall
                .profiles
                .iter()
                .filter(|profile| profile.enabled && !(only_blocking && profile.allows_incoming))
                .fold(0, |bits, profile| bits | profile.bit)
        };
        // Where a deny rule has an effect, and where traffic needs an allow rule.
        let (filtered, blocking) = (active(false), active(true));
        let mut after = firewall.rules.clone();
        let mut lost = None;
        let (mut needed, mut needed_from_edge) = (0, 0);
        for declared in &self.rules {
            let replaced = match declared.change(firewall) {
                Change::None | Change::Refused => continue,
                Change::Create => vec![],
                Change::Replace(names) | Change::Remove(names) => names,
            };
            after.retain(|rule| !is_one_of(rule, &replaced));
            let allows = || {
                firewall
                    .rules
                    .iter()
                    .filter(|rule| is_one_of(rule, &replaced))
                    .filter(|rule| rule.allow && self.ssh.coverage(rule) != Coverage::No)
            };
            let profiles = allows().fold(0, |bits, rule| bits | rule.profiles) & blocking;
            // Traffic from a tunnel needs such a rule also where incoming traffic is allowed.
            let from_edge = if self.ssh.may_use_edge() {
                allows()
                    .filter(|rule| rule.edge_traversal)
                    .fold(0, |bits, rule| bits | rule.profiles)
                    & filtered
            } else {
                0
            };
            needed_from_edge |= from_edge;
            if profiles | from_edge != 0 {
                needed |= profiles;
                lost.get_or_insert(declared);
            }
            if !declared.present {
                continue;
            }
            let rule = &declared.rule;
            if !rule.allow
                && rule.profiles & filtered != 0
                && self.ssh.coverage(rule) != Coverage::No
            {
                bail!(
                    "firewall rule '{}' can block the SSH connection that mise runs in; narrow it, or set allow_lockout = true if you have another way in",
                    declared.name
                );
            }
            after.push(rule.clone());
        }
        let allowed = |from_edge: bool| {
            after
                .iter()
                .filter(|rule| rule.allow && self.ssh.coverage(rule) == Coverage::Yes)
                .filter(|rule| rule.edge_traversal || !from_edge)
                .fold(0, |bits, rule| bits | rule.profiles)
        };
        let uncovered = (needed & !allowed(false)) | (needed_from_edge & !allowed(true));
        match lost {
            Some(lost) if uncovered != 0 => bail!(
                "changing firewall rule '{}' can block the SSH connection that mise runs in, which no other rule is known to allow; allow it with another rule, or set allow_lockout = true if you have another way in",
                lost.name
            ),
            _ => Ok(()),
        }
    }

    fn apply(&self, policy: &windows::Policy) -> Result<()> {
        // Another run can have changed it since.
        let firewall = policy.read()?;
        self.check_lockout(&firewall)?;
        for step in self.steps(&firewall)? {
            match step {
                Step::Add(rule) => policy.add(&rule)?,
                Step::Remove(name) => policy.remove(&name)?,
                Step::Rename(name, new_name) => policy.rename(&name, &new_name)?,
            }
        }
        let firewall = policy.read()?;
        if let Some(declared) = self
            .rules
            .iter()
            .find(|declared| declared.change(&firewall) != Change::None)
        {
            bail!(
                "Windows did not take firewall rule '{}' as declared",
                declared.name
            );
        }
        Ok(())
    }

    /// What to do, in an order that first adds every new rule. So traffic that a rule allows
    /// before and after stays allowed in between, also when it is another rule afterwards, and
    /// when adding one fails.
    fn steps(&self, firewall: &Firewall) -> Result<Vec<Step>> {
        let (mut allows, mut denies, mut rest) = (vec![], vec![], vec![]);
        // A rule with a name that exists would take the place of that rule.
        let mut taken: HashSet<_> = firewall
            .rules
            .iter()
            .map(|rule| rule.name.to_lowercase())
            .collect();
        for declared in &self.rules {
            let mut new = declared.rule.clone();
            let change = declared.change(firewall);
            match &change {
                Change::None => continue,
                Change::Refused => {
                    bail!("a rule that mise did not make has the name '{}'", new.name)
                }
                Change::Create => {}
                Change::Replace(names) => {
                    let free = (std::process::id()..)
                        .map(|number| format!("{} (new {number})", declared.rule.name))
                        .find(|name| taken.insert(name.to_lowercase()));
                    let Some(free) = free else {
                        bail!("no free name for the new firewall rule '{}'", declared.name);
                    };
                    new.name = free;
                    rest.extend(names.iter().cloned().map(Step::Remove));
                    rest.push(Step::Rename(new.name.clone(), declared.rule.name.clone()));
                }
                Change::Remove(names) => {
                    rest.extend(names.iter().cloned().map(Step::Remove));
                    continue;
                }
            }
            if new.allow { &mut allows } else { &mut denies }.push(Step::Add(new));
        }
        allows.append(&mut denies);
        allows.append(&mut rest);
        Ok(allows)
    }
}

/// One change to the firewall.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Step {
    Add(Rule),
    Remove(String),
    Rename(String, String),
}

fn describe_profiles(firewall: &Firewall) -> String {
    if firewall.profiles.is_empty() {
        return "no active profile".to_string();
    }
    firewall
        .profiles
        .iter()
        .map(|profile| {
            format!(
                "{} {}",
                profile.name,
                if !profile.enabled {
                    "off"
                } else if profile.blocks_all_incoming {
                    "on, all incoming blocked"
                } else if profile.allows_incoming {
                    "on, incoming allowed by default"
                } else {
                    "on, incoming blocked by default"
                }
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Whether the rule is mise's own and has one of the names.
fn is_one_of(rule: &Rule, names: &[String]) -> bool {
    rule.group == GROUP && names.contains(&rule.name)
}

impl DeclaredRule {
    fn from_toml(config: WindowsFirewallRuleTomlConfig) -> Result<Self> {
        let name = config.name;
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            bail!("the name must contain only ASCII letters, numbers, '-' or '_'");
        }
        if config.interface.is_some() {
            bail!("interface is not supported on Windows; use profiles");
        }
        let network = |key: &str, value: Option<String>| -> Result<Option<IpNet>> {
            let Some(value) = value else {
                return Ok(None);
            };
            let network = value
                .parse::<IpNet>()
                .wrap_err_with(|| format!("{key} is not a network such as 192.0.2.0/24"))?
                .trunc();
            if network.prefix_len() == 0 {
                bail!("{key} '{value}' is every address; leave {key} out");
            }
            Ok(Some(network))
        };
        let source = network("source", config.source)?;
        let destination = network("destination", config.destination)?;
        if let (Some(source), Some(destination)) = (source, destination)
            && source.addr().is_ipv4() != destination.addr().is_ipv4()
        {
            bail!("source and destination mix IPv4 and IPv6");
        }
        let port = config.port.map(port).transpose()?;
        if port.is_some() && config.protocol.is_none() {
            bail!("port needs protocol");
        }
        let program = config
            .program
            .map(|program| {
                let program = program.replace('/', "\\");
                if !matches!(program.as_bytes(), [drive, b':', b'\\', _, ..] if drive.is_ascii_alphabetic())
                {
                    bail!("program '{program}' must be an absolute path, such as C:\\tools\\app.exe");
                }
                Ok(program)
            })
            .transpose()?;
        let profiles = config.profiles.unwrap_or_else(|| {
            vec![
                WindowsFirewallProfile::Domain,
                WindowsFirewallProfile::Private,
                WindowsFirewallProfile::Public,
            ]
        });
        if profiles.is_empty() {
            bail!("profiles must name at least one profile");
        }
        let profile_names = windows::PROFILES
            .into_iter()
            .filter(|(name, _)| {
                profiles.iter().any(|profile| {
                    *name
                        == match profile {
                            WindowsFirewallProfile::Domain => "domain",
                            WindowsFirewallProfile::Private => "private",
                            WindowsFirewallProfile::Public => "public",
                        }
                })
            })
            .collect::<Vec<_>>();

        let incoming = config.direction == FirewallDirection::Incoming;
        let allow = config.action == WindowsFirewallAction::Allow;
        let (protocol, protocol_name) = match config.protocol {
            Some(WindowsFirewallProtocol::Tcp) => (windows::PROTOCOL_TCP, " tcp"),
            Some(WindowsFirewallProtocol::Udp) => (windows::PROTOCOL_UDP, " udp"),
            None => (windows::PROTOCOL_ANY, ""),
        };
        let mut description = format!(
            "{} {}{protocol_name}",
            if incoming { "incoming" } else { "outgoing" },
            if allow { "allow" } else { "deny" },
        );
        for (word, value) in [
            ("port", port.clone()),
            ("from", source.map(|network| network.to_string())),
            ("to", destination.map(|network| network.to_string())),
            ("for", program.clone()),
        ] {
            if let Some(value) = value {
                description.push_str(&format!(" {word} {value}"));
            }
        }
        if profile_names.len() < windows::PROFILES.len() {
            let names = profile_names.iter().map(|(name, _)| *name);
            description.push_str(&format!(" on {}", names.collect::<Vec<_>>().join(", ")));
        }

        let address = |network: Option<IpNet>| network.map(|n| n.to_string()).unwrap_or_default();
        let (local, remote) = if incoming {
            (destination, source)
        } else {
            (source, destination)
        };
        let (local_ports, remote_ports) = if incoming { (port, None) } else { (None, port) };
        Ok(Self {
            present: config.state == FirewallRuleState::Present,
            description,
            rule: Rule {
                name: format!("mise: {name}"),
                group: GROUP.to_string(),
                enabled: true,
                incoming,
                allow,
                protocol,
                local_ports: local_ports.unwrap_or_default(),
                remote_ports: remote_ports.unwrap_or_default(),
                local_addresses: address(local),
                remote_addresses: address(remote),
                program: program.unwrap_or_default(),
                service: String::new(),
                profiles: if profile_names.len() == windows::PROFILES.len() {
                    windows::ALL_PROFILES
                } else {
                    profile_names.iter().fold(0, |bits, (_, bit)| bits | bit)
                },
                other_limits: false,
                edge_traversal: false,
            },
            name,
        })
    }

    fn change(&self, firewall: &Firewall) -> Change {
        let name = &self.rule.name;
        let unfinished = format!("{name} (new ").to_lowercase();
        let named = firewall.rules.iter().filter(|rule| {
            rule.name.eq_ignore_ascii_case(name)
                // What a run left that ended in the middle of a change.
                || rule.group == GROUP && rule.name.to_lowercase().starts_with(&unfinished)
        });
        let (own, others): (Vec<_>, Vec<_>) = named.partition(|rule| rule.group == GROUP);
        if !others.is_empty() {
            return Change::Refused;
        }
        let names = || own.iter().map(|rule| rule.name.clone()).collect();
        match (self.present, own.as_slice()) {
            (true, []) => Change::Create,
            (true, [only]) if same(only, &self.rule) => Change::None,
            (true, _) => Change::Replace(names()),
            (false, []) => Change::None,
            (false, _) => Change::Remove(names()),
        }
    }
}

/// The port or range, as Windows writes it.
fn port(port: FirewallPortToml) -> Result<String> {
    let (start, end) = match port {
        FirewallPortToml::Single(port) => (port, port),
        FirewallPortToml::Range(range) => {
            let Some((start, end)) = range.split_once(['-', ':']) else {
                bail!("port '{range}' must be a number or an inclusive range");
            };
            (start.parse()?, end.parse()?)
        }
    };
    if start == 0 || start > end {
        bail!("port range {start}-{end} is invalid");
    }
    Ok(if start == end {
        start.to_string()
    } else {
        format!("{start}-{end}")
    })
}

/// Whether two rules do the same.
fn same(a: &Rule, b: &Rule) -> bool {
    let normal = |rule: &Rule| {
        let any = |text: &str| {
            if text == "*" {
                String::new()
            } else {
                text.to_lowercase()
            }
        };
        let profiles = windows::PROFILES
            .into_iter()
            .fold(0, |bits, (_, bit)| bits | bit);
        Rule {
            name: rule.name.to_lowercase(),
            local_ports: any(&rule.local_ports),
            remote_ports: any(&rule.remote_ports),
            local_addresses: addresses(&rule.local_addresses),
            remote_addresses: addresses(&rule.remote_addresses),
            program: any(&rule.program),
            service: any(&rule.service),
            profiles: rule.profiles & profiles,
            ..rule.clone()
        }
    };
    normal(a) == normal(b)
}

/// A list of addresses in one form: Windows writes the mask of a network as an address.
fn addresses(list: &str) -> String {
    if list == "*" {
        return String::new();
    }
    let mut list = list
        .split(',')
        .map(|entry| match network(entry) {
            Some(network) => network.to_string(),
            None => entry.trim().to_lowercase(),
        })
        .collect::<Vec<_>>();
    list.sort();
    list.join(",")
}

fn network(entry: &str) -> Option<IpNet> {
    let entry = entry.trim();
    if let Some((start, end)) = entry.split_once('-') {
        // One address can be written as a range.
        return (start == end).then(|| network(start)).flatten();
    }
    let Some((address, mask)) = entry.split_once('/') else {
        return entry.parse::<IpAddr>().ok().map(IpNet::from);
    };
    match mask.parse::<IpAddr>() {
        Ok(mask) => IpNet::with_netmask(address.parse().ok()?, mask).ok(),
        Err(_) => entry.parse().ok(),
    }
    .map(|network| network.trunc())
}

impl Ssh {
    fn detect() -> Self {
        let connection = std::env::var("SSH_CONNECTION").ok();
        let server = ssh_server();
        if connection.is_none() && server == Some(None) {
            return Self::No;
        }
        Self::Session {
            connection: connection.as_deref().and_then(SshConnection::parse),
            program: server.flatten().and_then(program_of),
        }
    }

    /// Whether the connection possibly comes through a tunnel such as Teredo, which needs a rule
    /// with edge traversal. Those carry only IPv6.
    fn may_use_edge(&self) -> bool {
        match self {
            Self::No => false,
            Self::Session { connection, .. } => connection
                .as_ref()
                .is_none_or(|connection| connection.server.is_ipv6()),
        }
    }

    fn coverage(&self, rule: &Rule) -> Coverage {
        let Self::Session {
            connection,
            program,
        } = self
        else {
            return Coverage::No;
        };
        if !rule.enabled
            || !rule.incoming
            || ![windows::PROTOCOL_TCP, windows::PROTOCOL_ANY].contains(&rule.protocol)
        {
            return Coverage::No;
        }
        let connection = connection.as_ref();
        [
            program_coverage(&rule.program, program.as_deref()),
            one_of(&rule.local_ports, |entry| {
                port_coverage(entry, connection?.server_port)
            }),
            one_of(&rule.remote_addresses, |entry| {
                address_coverage(entry, connection?.peer)
            }),
            one_of(&rule.local_addresses, |entry| {
                address_coverage(entry, connection?.server)
            }),
            // mise does not look up these.
            one_of(&rule.remote_ports, |_| None),
            one_of(&rule.service, |_| None),
            if rule.other_limits {
                Coverage::Maybe
            } else {
                Coverage::Yes
            },
        ]
        .into_iter()
        .min()
        .unwrap_or(Coverage::Maybe)
    }
}

impl SshConnection {
    fn parse(connection: &str) -> Option<Self> {
        let fields = connection.split_ascii_whitespace().collect::<Vec<_>>();
        let [peer, _, server, server_port] = fields[..] else {
            return None;
        };
        // A link-local address names its interface after a '%'.
        let address = |text: &str| {
            let text = text.split('%').next().unwrap_or(text);
            text.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
        };
        Some(Self {
            peer: address(peer)?,
            server: address(server)?,
            server_port: server_port.parse().ok()?,
        })
    }
}

/// Whether a list in a rule has a matching entry. No list matches everything, and an entry that
/// `matches` cannot tell about maybe does.
fn one_of(list: &str, matches: impl Fn(&str) -> Option<bool>) -> Coverage {
    if list.is_empty() || list == "*" {
        return Coverage::Yes;
    }
    list.split(',')
        .map(|entry| match matches(entry.trim()) {
            Some(true) => Coverage::Yes,
            Some(false) => Coverage::No,
            None => Coverage::Maybe,
        })
        .max()
        .unwrap_or(Coverage::Maybe)
}

fn port_coverage(entry: &str, port: u16) -> Option<bool> {
    let (start, end) = entry.split_once('-').unwrap_or((entry, entry));
    Some((start.trim().parse().ok()?..=end.trim().parse().ok()?).contains(&port))
}

fn address_coverage(entry: &str, address: IpAddr) -> Option<bool> {
    if let Some(network) = network(entry) {
        return Some(network.contains(&address));
    }
    let (start, end) = entry.split_once('-')?;
    let (start, end) = (
        start.trim().parse::<IpAddr>().ok()?,
        end.trim().parse().ok()?,
    );
    Some((start..=end).contains(&address))
}

fn program_coverage(rule: &str, server: Option<&str>) -> Coverage {
    if rule.is_empty() {
        return Coverage::Yes;
    }
    let Some(server) = server else {
        return Coverage::Maybe;
    };
    let rule = rule.to_lowercase();
    let file = |path: &str| {
        path.rsplit(['\\', '/'])
            .next()
            .unwrap_or_default()
            .to_string()
    };
    if rule == server {
        Coverage::Yes
    } else if file(&rule) == file(server) {
        // The path can lead to the same file in another way, such as through a variable.
        Coverage::Maybe
    } else {
        Coverage::No
    }
}

/// The process of the SSH server that started this one: `Some(None)` when none did, and `None`
/// when that cannot be read.
fn ssh_server() -> Option<Option<u32>> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let mut processes = HashMap::new();
    // SAFETY: the snapshot is closed once, and the entry has its size set
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = Process32FirstW(snapshot, &mut entry);
        while found != 0 {
            let name = entry.szExeFile.split(|unit| *unit == 0).next();
            let name = String::from_utf16_lossy(name.unwrap_or_default()).to_lowercase();
            processes.insert(entry.th32ProcessID, (entry.th32ParentProcessID, name));
            found = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
    }
    let mut id = std::process::id();
    processes.get(&id)?;
    // The server starts a process for each connection, which can be another program. The first
    // one of them listens, so the firewall rules are about that one.
    let mut server = None;
    // The number of a parent that ended can be used again, also by a descendant.
    let mut seen = HashSet::new();
    while seen.insert(id) {
        let Some((parent, name)) = processes.get(&id) else {
            break;
        };
        if name.starts_with("sshd") {
            server = Some(id);
        }
        id = *parent;
    }
    Some(server)
}

/// The path of a process's program, in lower case.
fn program_of(process: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    let mut path = vec![0u16; 32768];
    let mut length = path.len() as u32;
    // SAFETY: the handle is closed once, and the buffer has the given length
    let found = unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process);
        if handle.is_null() {
            return None;
        }
        let found = QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut length);
        CloseHandle(handle);
        found
    };
    (found != 0).then(|| String::from_utf16_lossy(&path[..length as usize]).to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows_firewall::ActiveProfile;

    // These only look at the firewall.

    fn request(toml: &str) -> WindowsRequest {
        WindowsRequest::from_toml(toml::from_str(toml).unwrap(), Ssh::No).unwrap()
    }

    fn rule(toml: &str) -> DeclaredRule {
        request(&format!("[[rules]]\nname = \"ssh\"\n{toml}"))
            .rules
            .remove(0)
    }

    fn error(toml: &str) -> String {
        let config = toml::from_str(toml).unwrap();
        let error = WindowsRequest::from_toml(config, Ssh::No).unwrap_err();
        format!("{error:#}")
    }

    fn firewall(rules: &[&Rule]) -> Firewall {
        Firewall {
            profiles: vec![ActiveProfile {
                name: "public",
                bit: 4,
                enabled: true,
                allows_incoming: false,
                blocks_all_incoming: false,
            }],
            group_policy: false,
            rules: rules.iter().map(|rule| (*rule).clone()).collect(),
        }
    }

    #[test]
    fn windows_reads_rules_back_as_the_same() {
        for toml in [
            "",
            "protocol = \"tcp\"\nport = 22\nsource = \"192.168.0.0/24\"",
            "protocol = \"tcp\"\nport = 22\nsource = \"192.168.0.7/32\"\nprofiles = [\"private\"]",
            "protocol = \"udp\"\nport = \"5000-5010\"\nsource = \"fd00::/8\"",
            "source = \"fd00::7/128\"\ndestination = \"fd00::8/128\"",
            "direction = \"outgoing\"\naction = \"deny\"\nprotocol = \"tcp\"\nport = 25\ndestination = \"10.0.0.0/8\"",
            "program = \"C:/Windows/System32/OpenSSH/sshd.exe\"\nprofiles = [\"public\", \"domain\", \"private\"]",
        ] {
            let declared = rule(toml).rule;
            let read = windows::as_windows_reads(&declared).unwrap();
            assert!(same(&declared, &read), "{declared:?}\n{read:?}");
        }
        let (one, other) = (
            rule("source = \"10.0.0.0/8\""),
            rule("source = \"10.0.0.0/9\""),
        );
        assert!(!same(&one.rule, &other.rule));
    }

    #[test]
    fn reads_the_firewall_of_this_computer() {
        // What it contains is up to the administrator.
        windows::inspect().unwrap();
    }

    #[test]
    fn says_what_does_not_apply_to_windows() {
        for key in [
            "backend = \"auto\"",
            "state = \"enabled\"",
            "default_incoming = \"deny\"",
            "default_outgoing = \"allow\"",
            "exclusive = true",
        ] {
            let message = error(key);
            assert!(message.contains("only its own rules"), "{message}");
        }
        for (toml, expected) in [
            ("interface = \"eth0\"", "use profiles"),
            ("port = 22", "needs protocol"),
            ("port = \"9-8\"\nprotocol = \"tcp\"", "invalid"),
            ("source = \"0.0.0.0/0\"", "leave source out"),
            (
                "source = \"10.0.0.1/32\"\ndestination = \"fd00::1/128\"",
                "mix",
            ),
            ("program = \"app.exe\"", "absolute"),
            ("profiles = []", "at least one"),
        ] {
            let message = error(&format!("[[rules]]\nname = \"x\"\n{toml}"));
            assert!(message.contains(expected), "{message}");
        }
        assert!(
            error("[[rules]]\nname = \"x\"\n[[rules]]\nname = \"X\"").contains("more than once")
        );
    }

    #[test]
    fn plans_only_what_differs() {
        let declared = rule("protocol = \"tcp\"\nport = 22");
        let own = &declared.rule;
        let changed = Rule {
            enabled: false,
            ..own.clone()
        };
        let unfinished = Rule {
            name: format!("{} (new 12)", own.name),
            ..own.clone()
        };
        let foreign = Rule {
            group: String::new(),
            ..own.clone()
        };
        let absent = rule("state = \"absent\"");
        let name = own.name.clone();
        for (rules, present, removed) in [
            (vec![], Change::Create, Change::None),
            (vec![own], Change::None, Change::Remove(vec![name.clone()])),
            (
                vec![&changed],
                Change::Replace(vec![name.clone()]),
                Change::Remove(vec![name.clone()]),
            ),
            (
                vec![own, &unfinished],
                Change::Replace(vec![name.clone(), unfinished.name.clone()]),
                Change::Remove(vec![name.clone(), unfinished.name.clone()]),
            ),
            (vec![own, &foreign], Change::Refused, Change::Refused),
        ] {
            let firewall = firewall(&rules);
            assert_eq!(declared.change(&firewall), present);
            assert_eq!(absent.change(&firewall), removed);
        }
    }

    #[test]
    fn keeps_the_ssh_connection() {
        let server = "c:\\windows\\system32\\openssh\\sshd.exe";
        let session = |program: Option<&str>| Ssh::Session {
            connection: SshConnection::parse("192.168.0.7 50000 192.168.0.18 22"),
            program: program.map(str::to_string),
        };
        let ssh = session(Some(server));
        let unknown = Ssh::Session {
            connection: None,
            program: None,
        };
        let check = |toml: &str, rules: &[&Rule], ssh: &Ssh| {
            let mut request = request(toml);
            request.ssh = ssh.clone();
            request.check_lockout(&firewall(rules)).is_ok()
        };
        let allow = rule("protocol = \"tcp\"\nport = 22\nsource = \"192.168.0.0/24\"").rule;
        let windows_own = Rule {
            name: "OpenSSH SSH Server (sshd)".to_string(),
            group: "OpenSSH Server".to_string(),
            remote_addresses: "*".to_string(),
            program: "C:\\Windows\\System32\\OpenSSH\\sshd.exe".to_string(),
            ..allow.clone()
        };
        let on_private = Rule {
            profiles: 2,
            ..windows_own.clone()
        };
        let deny = "[[rules]]\nname = \"all\"\naction = \"deny\"";
        assert!(!check(deny, &[&windows_own], &ssh));
        assert!(check(deny, &[&windows_own], &Ssh::No));
        assert!(!check(deny, &[&windows_own], &unknown));
        assert!(check(&format!("allow_lockout = true\n{deny}"), &[], &ssh));
        for harmless in [
            "protocol = \"udp\"",
            "protocol = \"tcp\"\nport = 80",
            "source = \"10.0.0.0/8\"",
            "profiles = [\"private\"]",
            "program = \"C:/app.exe\"",
            "direction = \"outgoing\"",
        ] {
            assert!(
                check(&format!("{deny}\n{harmless}"), &[], &ssh),
                "{harmless}"
            );
        }

        let remove = "[[rules]]\nname = \"ssh\"\nstate = \"absent\"";
        assert!(!check(remove, &[&allow], &ssh));
        assert!(!check(remove, &[&allow, &on_private], &ssh));
        assert!(check(remove, &[&allow, &windows_own], &ssh));
        assert!(!check(remove, &[&allow, &windows_own], &unknown));
        let replaced = "[[rules]]\nname = \"ssh-lan\"\nsource = \"192.168.0.0/16\"";
        assert!(check(&format!("{remove}\n{replaced}"), &[&allow], &ssh));
        let narrowed = "[[rules]]\nname = \"ssh\"\nsource = \"10.0.0.0/8\"";
        assert!(!check(narrowed, &[&allow], &ssh));
        // Only the server itself counts, and what mise cannot tell counts for neither side.
        let other_sshd = "[[rules]]\nname = \"ssh\"\nprogram = \"C:/other/sshd.exe\"";
        assert!(!check(other_sshd, &[&allow], &ssh));
        let this_sshd =
            "[[rules]]\nname = \"ssh\"\nprogram = \"C:/Windows/System32/OpenSSH/sshd.exe\"";
        assert!(check(this_sshd, &[&allow], &ssh));
        assert!(!check(this_sshd, &[&allow], &session(None)));
        for edited in [
            Rule {
                other_limits: true,
                ..allow.clone()
            },
            Rule {
                remote_addresses: "192.168.0.1-192.168.0.9".to_string(),
                ..allow.clone()
            },
            Rule {
                remote_addresses: "LocalSubnet".to_string(),
                ..allow.clone()
            },
            Rule {
                program: server.replace('\\', "/"),
                ..allow.clone()
            },
        ] {
            assert!(!check(remove, &[&edited], &ssh), "{edited:?}");
        }
        let with_ipsec = windows::with_ipsec_as_windows_reads(&windows_own).unwrap();
        assert!(with_ipsec.other_limits);
        assert!(!check(remove, &[&allow, &with_ipsec], &ssh));
        let local_subnet = Rule {
            remote_addresses: "LocalSubnet".to_string(),
            ..windows_own.clone()
        };
        assert!(!check(remove, &[&allow, &local_subnet], &ssh));
        let with_slashes = Rule {
            program: server.replace('\\', "/"),
            ..windows_own.clone()
        };
        assert!(!check(remove, &[&allow, &with_slashes], &ssh));
        let elsewhere = Rule {
            remote_addresses: "192.168.0.100-192.168.0.200".to_string(),
            ..allow.clone()
        };
        assert!(check(remove, &[&elsewhere], &ssh));
        let widened = "[[rules]]\nname = \"ssh\"\nprotocol = \"tcp\"\nport = 22";
        assert!(check(widened, &[&allow], &ssh));

        // A rule for IPv6 through a tunnel, which mise replaces by one without edge traversal
        let from_edge = Rule {
            remote_addresses: "*".to_string(),
            edge_traversal: true,
            ..allow.clone()
        };
        let other = Rule {
            edge_traversal: true,
            ..windows_own.clone()
        };
        let over_ipv6 = Ssh::Session {
            connection: SshConnection::parse("2001:0:1::7 50000 2001:0:2::18 22"),
            program: Some(server.to_string()),
        };
        assert!(!check(widened, &[&from_edge], &over_ipv6));
        assert!(!check(remove, &[&from_edge, &windows_own], &over_ipv6));
        assert!(check(remove, &[&from_edge, &other], &over_ipv6));
        assert!(check(widened, &[&from_edge], &ssh));
        // also where the firewall allows incoming traffic by default
        for (ssh, kept) in [(&over_ipv6, false), (&ssh, true)] {
            let mut firewall = firewall(&[&from_edge]);
            for profile in &mut firewall.profiles {
                profile.allows_incoming = true;
            }
            let mut request = request(widened);
            request.ssh = ssh.clone();
            assert_eq!(request.check_lockout(&firewall).is_ok(), kept);
        }
    }

    #[test]
    fn adds_every_rule_before_it_removes_one() {
        // SSH moves from one rule to the other.
        let rules = |a: u16, b: u16| {
            request(&format!(
                "[[rules]]\nname = \"a\"\nprotocol = \"tcp\"\nport = {a}\n[[rules]]\nname = \"b\"\nprotocol = \"tcp\"\nport = {b}\n[[rules]]\nname = \"c\"\naction = \"deny\"\nprotocol = \"udp\""
            ))
        };
        let old = rules(22, 80);
        let live = firewall(&[&old.rules[0].rule, &old.rules[1].rule]);
        let steps = rules(443, 22).steps(&live).unwrap();
        let (adds, rest) = steps.split_at(3);
        assert!(
            adds.iter().all(|step| matches!(step, Step::Add(_))),
            "{steps:?}"
        );
        assert!(matches!(&adds[2], Step::Add(rule) if !rule.allow));
        let old_name = |index: usize| old.rules[index].rule.name.clone();
        let temporary = |index: usize| match &adds[index] {
            Step::Add(rule) => rule.name.clone(),
            _ => unreachable!(),
        };
        assert_eq!(
            rest,
            [
                Step::Remove(old_name(0)),
                Step::Rename(temporary(0), old_name(0)),
                Step::Remove(old_name(1)),
                Step::Rename(temporary(1), old_name(1)),
            ]
        );
    }

    #[test]
    fn does_not_reuse_the_name_of_a_rule_that_a_run_left() {
        let old = rule("protocol = \"tcp\"\nport = 80").rule;
        let left = Rule {
            name: format!("{} (NEW {})", old.name, std::process::id()),
            ..old.clone()
        };
        let request = request("[[rules]]\nname = \"ssh\"\nprotocol = \"tcp\"\nport = 22");
        let steps = request.steps(&firewall(&[&old, &left])).unwrap();
        let Step::Add(new) = &steps[0] else {
            panic!("{steps:?}");
        };
        assert!(!new.name.eq_ignore_ascii_case(&left.name));
        assert_eq!(
            steps[1..],
            [
                Step::Remove(old.name.clone()),
                Step::Remove(left.name),
                Step::Rename(new.name.clone(), old.name),
            ]
        );
    }

    #[test]
    fn reads_the_ssh_connection() {
        assert_eq!(
            SshConnection::parse("fe80::1%12 50000 ::ffff:192.0.2.1 2222"),
            Some(SshConnection {
                peer: "fe80::1".parse().unwrap(),
                server: "192.0.2.1".parse().unwrap(),
                server_port: 2222,
            })
        );
        assert_eq!(SshConnection::parse("192.0.2.1 22"), None);
        assert!(ssh_server().is_some());
        // Windows gives the real path, which the build cache can link to.
        let own = program_of(std::process::id()).unwrap();
        let current = std::env::current_exe().unwrap();
        let file = current.file_name().unwrap().to_string_lossy();
        assert!(
            own.ends_with(&format!("\\{}", file.to_lowercase())),
            "{own}"
        );
    }

    #[test]
    fn warns_when_rules_are_useless() {
        let mut firewall = firewall(&[]);
        assert!(warnings(&firewall).is_empty());
        firewall.profiles[0].allows_incoming = true;
        assert!(warnings(&firewall)[0].contains("public profile of the Windows firewall allows"));
        firewall.profiles[0].blocks_all_incoming = true;
        assert!(warnings(&firewall)[0].contains("blocks all"));
        firewall.profiles[0].enabled = false;
        firewall.group_policy = true;
        let warnings = warnings(&firewall);
        assert!(warnings[0].contains("public profile of the Windows firewall is off"));
        assert!(warnings[1].contains("Group Policy"));
    }

    #[test]
    fn a_refused_change_is_unknown_and_changes_nothing() {
        let mut request = request("[[rules]]\nname = \"a\"");
        request.inspection = Some(Err("because".to_string()));
        let request = FirewallRequest {
            windows: Some(request),
        };
        assert_eq!(request.plans()[0].action, ResourceAction::Unknown);
        assert!(apply(&request, false, true).is_err());
        assert!(apply(&request, true, true).is_ok());
    }
}
