//! `[bootstrap.macos.firewall]`: the macOS Application Firewall, driven through
//! `socketfilterfw`.
//!
//! The Application Firewall filters incoming connections by application, not by
//! port or address, so this is a separate table from `[bootstrap.linux.firewall]`.
//! Everything it manages can be read back from `socketfilterfw`, so mise keeps no
//! state file: status compares the config with the live settings. `state`
//! defaults to `enabled`, as on Linux; every other key the config leaves unset,
//! like applications it does not list, is left alone.
//!
//! The parsing, planning and lockout check here are platform-independent so they
//! are tested on every host; only the `firewall` module on macOS runs them.

use std::collections::HashSet;
use std::path::Path;

use indexmap::IndexMap;
use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::resources::{ResourceAction, ResourceId, ResourcePlan};
pub use mise_config::firewall::{MacosFirewallApp, MacosFirewallState, MacosFirewallTomlConfig};

pub const SOCKETFILTERFW: &str = "/usr/libexec/ApplicationFirewall/socketfilterfw";

/// The executables behind Remote Login. Blocking or removing one of them can
/// cut off SSH, so the lockout check refuses it over SSH.
pub const SSHD_PATHS: [&str; 3] = [
    "/usr/sbin/sshd",
    "/usr/libexec/sshd-keygen-wrapper",
    "/usr/libexec/sshd-session",
];

/// Whether the process runs over SSH: `Some(true)` when it does, `Some(false)`
/// when it does not, and `None` when that could not be determined.
pub type OverSsh = Option<bool>;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppRule {
    Allow,
    Block,
}

impl AppRule {
    fn label(self) -> &'static str {
        match self {
            Self::Allow => "allow incoming",
            Self::Block => "block incoming",
        }
    }
}

/// The Application Firewall as `socketfilterfw` reports it.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct MacosFirewallLive {
    pub enabled: bool,
    pub block_all: bool,
    pub stealth_mode: bool,
    pub allow_signed: bool,
    /// `None` on macOS versions that report a single signed-software setting.
    pub allow_signed_downloaded: Option<bool>,
    pub apps: IndexMap<String, AppRule>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MacosFirewallRequest {
    pub state: MacosFirewallState,
    pub block_all: Option<bool>,
    pub stealth_mode: Option<bool>,
    pub allow_signed: Option<bool>,
    pub allow_signed_downloaded: Option<bool>,
    pub allow_lockout: bool,
    pub apps: IndexMap<String, MacosFirewallApp>,
    /// Decided by the unprivileged process, which still has `SSH_CONNECTION`
    /// and the user's process ancestry, and checked again by the root helper.
    pub over_ssh: OverSsh,
    #[serde(skip)]
    pub inspection: Option<std::result::Result<MacosFirewallLive, String>>,
}

/// Merge `[bootstrap.macos.firewall]` tables, given from the most global to the
/// most local file: a more local key replaces the inherited one, and apps merge
/// by path.
pub fn merge_toml_config(
    mut inherited: MacosFirewallTomlConfig,
    local: MacosFirewallTomlConfig,
    home: Option<&Path>,
) -> MacosFirewallTomlConfig {
    fn or<T>(inherited: &mut Option<T>, local: Option<T>) {
        if local.is_some() {
            *inherited = local;
        }
    }
    or(&mut inherited.state, local.state);
    or(&mut inherited.block_all, local.block_all);
    or(&mut inherited.stealth_mode, local.stealth_mode);
    or(&mut inherited.allow_signed, local.allow_signed);
    or(
        &mut inherited.allow_signed_downloaded,
        local.allow_signed_downloaded,
    );
    or(&mut inherited.allow_lockout, local.allow_lockout);
    // A local rule replaces an inherited rule for the same application, however either spells
    // its path; `from_toml` reports a path that cannot be expanded. Only inherited rules are
    // replaced, so two spellings of one path in the local table still fail as a duplicate.
    let key = |path: &str| expand_app_path(path, home).unwrap_or_else(|_| path.to_string());
    let local_keys = local
        .apps
        .keys()
        .map(|path| key(path))
        .collect::<HashSet<_>>();
    // Keep an inherited path that its own table also lists under another spelling, so that
    // duplicate is still reported rather than hidden by the local override.
    let mut inherited_counts = std::collections::HashMap::new();
    for path in inherited.apps.keys() {
        *inherited_counts.entry(key(path)).or_insert(0) += 1;
    }
    inherited.apps.retain(|inherited_path, _| {
        let inherited_key = key(inherited_path);
        !local_keys.contains(&inherited_key) || inherited_counts[&inherited_key] > 1
    });
    inherited.apps.extend(local.apps);
    inherited
}

/// Expand and normalize the app paths of one file's table, so a later file overrides an
/// inherited rule for the same application however either spells its path. Two spellings of one
/// path in the same file are an error.
pub fn normalize_toml_apps(
    mut config: MacosFirewallTomlConfig,
    home: Option<&Path>,
) -> Result<MacosFirewallTomlConfig> {
    let mut apps = IndexMap::new();
    for (path, app) in config.apps {
        let path = expand_app_path(&path, home)?;
        if apps.insert(path.clone(), app).is_some() {
            bail!("[bootstrap.macos.firewall] lists application '{path}' more than once");
        }
    }
    config.apps = apps;
    Ok(config)
}

impl MacosFirewallRequest {
    pub fn from_toml(
        config: MacosFirewallTomlConfig,
        home: Option<&Path>,
        over_ssh: OverSsh,
    ) -> Result<Self> {
        let mut apps = IndexMap::new();
        for (path, app) in config.apps {
            let path = expand_app_path(&path, home)?;
            if apps.insert(path.clone(), app).is_some() {
                bail!("[bootstrap.macos.firewall] lists application '{path}' more than once");
            }
        }
        Ok(Self {
            state: config.state.unwrap_or_default(),
            block_all: config.block_all,
            stealth_mode: config.stealth_mode,
            allow_signed: config.allow_signed,
            allow_signed_downloaded: config.allow_signed_downloaded,
            allow_lockout: config.allow_lockout.unwrap_or_default(),
            apps,
            over_ssh,
            inspection: None,
        })
    }

    /// Refuse settings that block incoming SSH while mise runs over SSH, or
    /// when it cannot tell whether it does. `live` is the firewall as it is
    /// now, when it has been read: turning the firewall on keeps the settings
    /// this config does not declare, so those count too.
    pub fn validate_safety(&self, live: Option<&MacosFirewallLive>) -> Result<()> {
        self.check_app_conflicts(live)?;
        if self.allow_lockout || self.over_ssh == Some(false) {
            return Ok(());
        }
        let Some(risk) = self.lockout_risk(live) else {
            return Ok(());
        };
        match self.over_ssh {
            Some(true) => bail!(
                "refusing [bootstrap.macos.firewall] over SSH: {risk}; set allow_lockout = true if you have another way into this Mac"
            ),
            _ => bail!(
                "refusing [bootstrap.macos.firewall]: {risk}, and mise could not tell whether it runs over SSH; set allow_lockout = true to acknowledge the lockout risk"
            ),
        }
    }

    /// Refuse two rules that disagree about one application: two paths to the same file, or two
    /// paths the firewall lists as one entry. Each apply would undo the other's change.
    fn check_app_conflicts(&self, live: Option<&MacosFirewallLive>) -> Result<()> {
        let apps = self.apps.iter().collect::<Vec<_>>();
        for (i, (a, rule_a)) in apps.iter().enumerate() {
            for (b, rule_b) in &apps[i + 1..] {
                if rule_a == rule_b {
                    continue;
                }
                let same_entry = live.is_some_and(|live| {
                    matches!(
                        (live_rule(live, a), live_rule(live, b)),
                        (Some((x, _)), Some((y, _))) if x == y
                    )
                });
                if same_entry || same_file(a, b) {
                    bail!(
                        "[bootstrap.macos.firewall] lists '{a}' and '{b}', which are the same application, with different rules"
                    );
                }
            }
        }
        Ok(())
    }

    fn lockout_risk(&self, live: Option<&MacosFirewallLive>) -> Option<String> {
        if self.state == MacosFirewallState::Disabled {
            // An off firewall blocks nothing, whatever else is set, except that turning block all
            // on turns the firewall back on in older macOS versions.
            if self.block_all == Some(true) && !live.is_some_and(|live| live.block_all) {
                return Some(
                    "block_all = true can turn the firewall back on in older macOS versions, and blocks Remote Login (SSH) when it does"
                        .to_string(),
                );
            }
            return None;
        }
        // The host's own settings count only when this run turns the firewall on: while it is
        // already on, the SSH session running mise shows that they let SSH through.
        let kept = live.filter(|live| !live.enabled);
        match (self.block_all, kept.map(|live| live.block_all)) {
            (Some(true), _) => {
                return Some(
                    "block_all = true blocks Remote Login (SSH) along with every other sharing service"
                        .to_string(),
                );
            }
            (None, Some(true)) => {
                return Some(
                    "turning the firewall on keeps block all, which blocks Remote Login (SSH); set block_all = false"
                        .to_string(),
                );
            }
            _ => {}
        }
        let mut sshd_allowed = false;
        for (path, app) in self.apps.iter().filter(|(path, _)| is_sshd(path)) {
            match app {
                MacosFirewallApp::Block => {
                    return Some(format!("blocking '{path}' blocks Remote Login (SSH)"));
                }
                MacosFirewallApp::Absent => {
                    return Some(format!(
                        "removing '{path}' from the firewall can block Remote Login (SSH)"
                    ));
                }
                MacosFirewallApp::Allow => sshd_allowed = true,
            }
        }
        // An sshd entry the config does not declare stays in the list. An allow keeps SSH open
        // either way; a block matters only once this run turns the firewall on.
        for (path, rule) in live.iter().flat_map(|live| &live.apps).filter(|(path, _)| {
            is_sshd(path) && !self.apps.keys().any(|declared| same_file(declared, path))
        }) {
            match rule {
                AppRule::Block if kept.is_some() => {
                    return Some(format!(
                        "turning the firewall on keeps '{path}' blocked, which blocks Remote Login (SSH); allow it in apps"
                    ));
                }
                AppRule::Block => {}
                AppRule::Allow => sshd_allowed = true,
            }
        }
        let allow_signed_off = match (self.allow_signed, kept.map(|live| live.allow_signed)) {
            (Some(false), _) => Some("allow_signed = false stops allowing sshd automatically"),
            (None, Some(false)) => Some(
                "turning the firewall on keeps built-in signed software from being allowed automatically",
            ),
            _ => None,
        };
        if let Some(reason) = allow_signed_off
            && !sshd_allowed
        {
            return Some(format!(
                "{reason}, so nothing allows sshd; allow \"{}\" in apps",
                SSHD_PATHS[1]
            ));
        }
        None
    }

    /// `downloaded_unreported` is set when this macOS reports no downloaded-signed setting, which
    /// apply then leaves alone; both sides of the plan say so rather than show a lasting change.
    fn desired_description(&self, downloaded_unreported: bool) -> String {
        let mut parts = vec![
            match self.state {
                MacosFirewallState::Enabled => "enabled",
                MacosFirewallState::Disabled => "disabled",
            }
            .to_string(),
        ];
        let mut flag = |name: &str, value: Option<bool>| {
            if let Some(value) = value {
                parts.push(format!("{name} {}", on_off(value)));
            }
        };
        flag("block all", self.block_all);
        flag("stealth", self.stealth_mode);
        flag("allow signed", self.allow_signed);
        if downloaded_unreported && self.allow_signed_downloaded.is_some() {
            parts.push(DOWNLOADED_UNREPORTED.to_string());
        } else {
            flag("allow downloaded signed", self.allow_signed_downloaded);
        }
        parts.join("; ")
    }

    /// The `socketfilterfw` arguments that bring `live` to this request, one
    /// invocation each, in the order they must run: applications first, then
    /// the options, and turning the firewall on last so the rules are in place
    /// before it filters anything. Turning it off comes first.
    pub fn commands(&self, live: &MacosFirewallLive) -> Vec<Vec<String>> {
        let state = self.state_command(live);
        let mut commands = vec![];
        if self.state == MacosFirewallState::Disabled {
            commands.extend(state.clone());
        }
        commands.extend(self.app_commands(live));
        commands.extend(self.option_commands(live));
        if self.state == MacosFirewallState::Enabled {
            commands.extend(state);
        }
        commands
    }

    fn state_command(&self, live: &MacosFirewallLive) -> Option<Vec<String>> {
        let enabled = self.state == MacosFirewallState::Enabled;
        (enabled != live.enabled).then(|| args(&["--setglobalstate", on_off(enabled)]))
    }

    pub fn app_commands(&self, live: &MacosFirewallLive) -> Vec<Vec<String>> {
        let mut commands = vec![];
        for (path, app) in &self.apps {
            // A rule the firewall lists under another path for the same file, such as the target
            // of a Homebrew symlink, is changed under the path the firewall uses.
            let (listed, rule) = match live_rule(live, path) {
                Some((listed, rule)) => (listed, Some(rule)),
                None => (path.as_str(), None),
            };
            match (app, rule) {
                (MacosFirewallApp::Absent, Some(_)) => commands.push(args(&["--remove", listed])),
                (MacosFirewallApp::Allow, None) => {
                    commands.push(args(&["--add", path]));
                    commands.push(args(&["--unblockapp", path]));
                }
                (MacosFirewallApp::Allow, Some(AppRule::Block)) => {
                    commands.push(args(&["--unblockapp", listed]));
                }
                (MacosFirewallApp::Block, None) => {
                    commands.push(args(&["--add", path]));
                    commands.push(args(&["--blockapp", path]));
                }
                (MacosFirewallApp::Block, Some(AppRule::Allow)) => {
                    commands.push(args(&["--blockapp", listed]));
                }
                _ => {}
            }
        }
        commands
    }

    fn option_commands(&self, live: &MacosFirewallLive) -> Vec<Vec<String>> {
        [
            (
                "--setallowsigned",
                self.allow_signed,
                Some(live.allow_signed),
            ),
            (
                "--setallowsignedapp",
                self.allow_signed_downloaded,
                live.allow_signed_downloaded,
            ),
            (
                "--setstealthmode",
                self.stealth_mode,
                Some(live.stealth_mode),
            ),
            ("--setblockall", self.block_all, Some(live.block_all)),
        ]
        .into_iter()
        .filter_map(|(option, desired, current)| {
            // A setting this macOS version does not report cannot be read back, so mise leaves
            // it alone rather than set it again on every run.
            let (desired, current) = (desired?, current?);
            (current != desired).then(|| args(&[option, on_off(desired)]))
        })
        .collect()
    }

    pub fn plans(&self) -> Vec<ResourcePlan> {
        let downloaded_unreported = matches!(
            &self.inspection,
            Some(Ok(live)) if live.allow_signed_downloaded.is_none()
        );
        let desired = self.desired_description(downloaded_unreported);
        let live = match &self.inspection {
            None => Err("not inspected".to_string()),
            Some(Err(reason)) => Err(format!("unavailable: {reason}")),
            Some(Ok(live)) => Ok(live),
        };
        let live = match live {
            Ok(live) => live,
            Err(reason) => {
                let mut plans = vec![ResourcePlan::new(
                    policy_id(),
                    reason.clone(),
                    desired,
                    ResourceAction::Unknown,
                )];
                for (path, app) in &self.apps {
                    plans.push(ResourcePlan::new(
                        app_id(path),
                        format!("unknown: {reason}"),
                        describe_app(Some(*app)),
                        ResourceAction::Unknown,
                    ));
                }
                return plans;
            }
        };
        let policy_changes =
            self.state_command(live).is_some() || !self.option_commands(live).is_empty();
        let mut current = vec![if live.enabled { "enabled" } else { "disabled" }.to_string()];
        let mut flag = |name: &str, desired: Option<bool>, value: Option<bool>| {
            if desired.is_some()
                && let Some(value) = value
            {
                current.push(format!("{name} {}", on_off(value)));
            }
        };
        flag("block all", self.block_all, Some(live.block_all));
        flag("stealth", self.stealth_mode, Some(live.stealth_mode));
        flag("allow signed", self.allow_signed, Some(live.allow_signed));
        flag(
            "allow downloaded signed",
            self.allow_signed_downloaded,
            live.allow_signed_downloaded,
        );
        if downloaded_unreported && self.allow_signed_downloaded.is_some() {
            current.push(DOWNLOADED_UNREPORTED.to_string());
        }
        let mut plans = vec![ResourcePlan::new(
            policy_id(),
            current.join("; "),
            desired,
            if policy_changes {
                ResourceAction::Update
            } else {
                ResourceAction::Noop
            },
        )];
        for (path, app) in &self.apps {
            let current = live_rule(live, path).map(|(_, rule)| rule);
            let action = match (app, current) {
                (MacosFirewallApp::Absent, None) => ResourceAction::Noop,
                (MacosFirewallApp::Absent, Some(_)) => ResourceAction::Remove,
                (_, None) => ResourceAction::Create,
                (MacosFirewallApp::Allow, Some(AppRule::Allow))
                | (MacosFirewallApp::Block, Some(AppRule::Block)) => ResourceAction::Noop,
                _ => ResourceAction::Update,
            };
            plans.push(ResourcePlan::new(
                app_id(path),
                current.map_or_else(|| "absent".to_string(), |rule| rule.label().to_string()),
                describe_app(Some(*app)),
                action,
            ));
        }
        plans
    }
}

const DOWNLOADED_UNREPORTED: &str = "allow downloaded signed not reported by this macOS";

/// The command that turns the firewall on, which apply runs last and only after reading back
/// that every other change took.
pub fn turn_on_command() -> Vec<String> {
    args(&["--setglobalstate", "on"])
}

pub fn policy_id() -> ResourceId {
    ResourceId::new("firewall", "macos")
}

fn app_id(path: &str) -> ResourceId {
    ResourceId::new("firewall-rule", path)
}

fn describe_app(app: Option<MacosFirewallApp>) -> String {
    match app {
        Some(MacosFirewallApp::Allow) => AppRule::Allow.label().to_string(),
        Some(MacosFirewallApp::Block) => AppRule::Block.label().to_string(),
        Some(MacosFirewallApp::Absent) | None => "absent".to_string(),
    }
}

fn args(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

fn expand_app_path(path: &str, home: Option<&Path>) -> Result<String> {
    let path = path.trim();
    // These are macOS paths, joined with `/` on every host so tests read the same everywhere.
    let expanded = match path.strip_prefix("~/") {
        Some(rest) => match home {
            Some(home) => format!("{}/{rest}", home.to_string_lossy().trim_end_matches('/')),
            None => bail!(
                "[bootstrap.macos.firewall] app '{path}': cannot expand ~ without a home directory"
            ),
        },
        None => path.to_string(),
    };
    if !expanded.starts_with('/') {
        bail!("[bootstrap.macos.firewall] app '{path}' must be an absolute path");
    }
    // Drop `.` and repeated slashes so one application has one key, and the lockout check sees
    // an sshd path however it is spelled. `socketfilterfw --listapps` reports a bundle without a
    // trailing slash, which this also drops. `..` is refused rather than resolved: removing it
    // without following symlinks could name a different file.
    let mut parts: Vec<&str> = vec![];
    for part in expanded.split('/') {
        match part {
            "" | "." => {}
            ".." => bail!(
                "[bootstrap.macos.firewall] app '{path}' must not contain '..'; write the path without it"
            ),
            part => parts.push(part),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

/// The firewall's rule for `path`: listed under that path, or under another path to the same
/// file. Returns the path the firewall lists it under.
fn live_rule<'a>(live: &'a MacosFirewallLive, path: &str) -> Option<(&'a str, AppRule)> {
    if let Some((listed, rule)) = live.apps.get_key_value(path) {
        return Some((listed.as_str(), *rule));
    }
    live.apps
        .iter()
        .find(|(listed, _)| same_file(listed, path))
        .map(|(listed, rule)| (listed.as_str(), *rule))
}

/// Whether `path` is one of the executables behind Remote Login.
fn is_sshd(path: &str) -> bool {
    SSHD_PATHS.iter().any(|sshd| same_file(path, sshd))
}

/// The same path, or two paths that resolve to the same file, such as through a symlink.
fn same_file(a: &str, b: &str) -> bool {
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// Parse `socketfilterfw --getglobalstate`: "Firewall is enabled. (State = 1)".
/// State 2 is on with block all: "Firewall is blocking all non-essential incoming
/// connections. (State = 2)".
pub fn parse_global_state(output: &str) -> Result<bool> {
    if let Some((_, rest)) = output.split_once("State = ") {
        match rest.trim_start().chars().next() {
            Some('0') => return Ok(false),
            Some('1' | '2') => return Ok(true),
            _ => {}
        }
    }
    parse_switch(output, "global state")
}

/// Parse `--getblockall`: "Firewall has block all state set to disabled.", or
/// "Firewall is blocking all non-essential incoming connections." while it is on.
pub fn parse_block_all(output: &str) -> Result<bool> {
    if output
        .to_ascii_lowercase()
        .contains("is blocking all non-essential incoming connections")
    {
        return Ok(true);
    }
    parse_switch(output, "block all")
}

/// Parse `--getstealthmode`: "Firewall stealth mode is off", or "Stealth mode
/// enabled" on older macOS versions.
pub fn parse_stealth_mode(output: &str) -> Result<bool> {
    parse_switch(output, "stealth mode")
}

/// Parse `--getallowsigned`: one line for built-in and one for downloaded
/// signed software, or one line on older macOS versions.
pub fn parse_allow_signed(output: &str) -> Result<(bool, Option<bool>)> {
    let mut built_in = None;
    let mut downloaded = None;
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let lower = line.to_ascii_lowercase();
        if lower.contains("downloaded") {
            downloaded = Some(parse_switch(line, "allow downloaded signed")?);
        } else if lower.contains("signed") {
            built_in = Some(parse_switch(line, "allow signed")?);
        }
    }
    match built_in {
        Some(built_in) => Ok((built_in, downloaded)),
        None => bail!(
            "unrecognized socketfilterfw allow signed output: {}",
            output.trim()
        ),
    }
}

/// Parse `--listapps`:
///
/// ```text
/// Total number of apps = 2
/// 1 : /usr/libexec/sshd-keygen-wrapper
///              (Allow incoming connections)
/// 2 : /Applications/Example.app
///              (Block incoming connections)
/// ```
pub fn parse_list_apps(output: &str) -> Result<IndexMap<String, AppRule>> {
    let mut apps = IndexMap::new();
    let mut current: Option<String> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some((index, path)) = trimmed.split_once(" : ")
            && !index.is_empty()
            && index.bytes().all(|b| b.is_ascii_digit())
        {
            if let Some(path) = current.take() {
                bail!("socketfilterfw lists '{path}' without saying whether it is allowed");
            }
            current = Some(path.trim().to_string());
            continue;
        }
        let words = trimmed
            .to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        let rule = match words.as_slice() {
            [first, second, ..] if first == "allow" && second == "incoming" => AppRule::Allow,
            [first, second, ..] if first == "block" && second == "incoming" => AppRule::Block,
            _ => continue,
        };
        match current.take() {
            Some(path) => {
                apps.insert(path, rule);
            }
            None => bail!("socketfilterfw listed a rule without an application: {trimmed}"),
        }
    }
    if let Some(path) = current {
        bail!("socketfilterfw lists '{path}' without saying whether it is allowed");
    }
    Ok(apps)
}

fn parse_switch(output: &str, what: &str) -> Result<bool> {
    let words = output
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect::<HashSet<_>>();
    let on = words.contains("enabled") || words.contains("on");
    let off = words.contains("disabled") || words.contains("off");
    match (on, off) {
        (true, false) => Ok(true),
        (false, true) => Ok(false),
        _ => bail!(
            "unrecognized socketfilterfw {what} output: {}",
            output.trim()
        ),
    }
}

/// Whether `pid` descends from sshd, from `ps -axo pid=,ppid=,comm=` output.
/// `None` when the ancestry is incomplete, which callers treat as unknown.
pub fn ssh_ancestor_in_ps(ps: &str, pid: u32) -> Option<bool> {
    let mut processes = std::collections::HashMap::new();
    for line in ps.lines() {
        let mut fields = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (fields.next(), fields.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) else {
            continue;
        };
        let comm = fields.collect::<Vec<_>>().join(" ");
        processes.insert(pid, (ppid, comm));
    }
    let mut pid = pid;
    let mut visited = HashSet::new();
    for _ in 0..64 {
        if !visited.insert(pid) {
            return None;
        }
        let (ppid, comm) = processes.get(&pid)?;
        let name = comm.rsplit('/').next().unwrap_or(comm);
        if name == "sshd" || name == "sshd-session" || name.starts_with("sshd:") {
            return Some(true);
        }
        if *ppid == 0 || pid <= 1 {
            return Some(false);
        }
        pid = *ppid;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured from macOS 27.2.1.
    const LIST_APPS: &str = "Total number of apps = 3 \n\
1 : /usr/libexec/sshd-keygen-wrapper \n\
             (Allow incoming connections)\n\
2 : /usr/sbin/cupsd \n\
             (Allow incoming connections)\n\
3 : /Applications/Some App.app \n\
             (Block incoming connections)\n";

    // Older macOS versions prefix the count and space out the parentheses.
    const LIST_APPS_OLD: &str = "ALF: total number of apps = 1 \n\n\
1 : /Applications/Example.app \n\
 \t ( Allow incoming connections ) \n";

    fn live() -> MacosFirewallLive {
        MacosFirewallLive {
            enabled: false,
            block_all: false,
            stealth_mode: false,
            allow_signed: true,
            allow_signed_downloaded: Some(true),
            apps: parse_list_apps(LIST_APPS).unwrap(),
        }
    }

    fn request(toml: &str, over_ssh: OverSsh) -> MacosFirewallRequest {
        let config: MacosFirewallTomlConfig = toml::from_str(toml).unwrap();
        MacosFirewallRequest::from_toml(config, Some(Path::new("/Users/ci")), over_ssh).unwrap()
    }

    #[test]
    fn parses_global_state() {
        assert!(!parse_global_state("Firewall is disabled. (State = 0)\n").unwrap());
        assert!(parse_global_state("Firewall is enabled. (State = 1)\n").unwrap());
        assert!(
            parse_global_state(
                "Firewall is blocking all non-essential incoming connections. (State = 2)\n"
            )
            .unwrap()
        );
        assert!(parse_global_state("Firewall is enabled.\n").unwrap());
        assert!(parse_global_state("usage: socketfilterfw").is_err());
    }

    #[test]
    fn block_all_on_is_converged() {
        // What macOS 27.3.1 prints while block all is on.
        let blocking = "Firewall is blocking all non-essential incoming connections.\n";
        let live = MacosFirewallLive {
            enabled: parse_global_state(
                "Firewall is blocking all non-essential incoming connections. (State = 2)\n",
            )
            .unwrap(),
            block_all: parse_block_all(blocking).unwrap(),
            ..Default::default()
        };
        assert!(live.enabled && live.block_all);
        for toml in [
            "state = \"enabled\"",
            "state = \"enabled\"\nblock_all = true",
        ] {
            let mut request = request(toml, Some(false));
            assert!(request.commands(&live).is_empty());
            request.inspection = Some(Ok(live.clone()));
            let plans = request.plans();
            assert_eq!(plans.len(), 1);
            assert_eq!(plans[0].action, ResourceAction::Noop);
        }
        for unknown in [
            "",
            "Firewall has unknown block all state.\n",
            "Firewall is in undefined block all state.\n",
        ] {
            let err = parse_block_all(unknown).unwrap_err().to_string();
            assert!(err.contains("unrecognized socketfilterfw block all output"));
        }
    }

    #[test]
    fn parses_switches() {
        assert!(!parse_block_all("Firewall has block all state set to disabled.\n").unwrap());
        assert!(parse_block_all("Firewall has block all state set to enabled.\n").unwrap());
        assert!(parse_block_all("Block all ENABLED!\n").unwrap());
        assert!(!parse_stealth_mode("Firewall stealth mode is off\n").unwrap());
        assert!(parse_stealth_mode("Firewall stealth mode is on\n").unwrap());
        assert!(parse_stealth_mode("Stealth mode enabled\n").unwrap());
        assert!(parse_stealth_mode("").is_err());
    }

    #[test]
    fn parses_allow_signed() {
        let output = "Automatically allow built-in signed software ENABLED.\n\
Automatically allow downloaded signed software DISABLED.\n";
        assert_eq!(parse_allow_signed(output).unwrap(), (true, Some(false)));
        assert_eq!(
            parse_allow_signed("Automatically allow signed software DISABLED.\n").unwrap(),
            (false, None)
        );
        assert!(parse_allow_signed("nothing").is_err());
    }

    #[test]
    fn parses_list_apps() {
        let apps = parse_list_apps(LIST_APPS).unwrap();
        assert_eq!(
            apps.into_iter().collect::<Vec<_>>(),
            vec![
                (
                    "/usr/libexec/sshd-keygen-wrapper".to_string(),
                    AppRule::Allow
                ),
                ("/usr/sbin/cupsd".to_string(), AppRule::Allow),
                ("/Applications/Some App.app".to_string(), AppRule::Block),
            ]
        );
        let old = parse_list_apps(LIST_APPS_OLD).unwrap();
        assert_eq!(old.get("/Applications/Example.app"), Some(&AppRule::Allow));
        assert!(
            parse_list_apps("Total number of apps = 0 \n")
                .unwrap()
                .is_empty()
        );
        assert!(parse_list_apps("1 : /bin/x\n").is_err());
    }

    #[test]
    fn commands_add_apps_then_options_then_turn_on() {
        let request = request(
            r#"
            stealth_mode = true
            allow_signed_downloaded = false
            [apps]
            "/opt/homebrew/bin/node" = "allow"
            "/usr/sbin/cupsd" = "block"
            "/Applications/Some App.app" = "absent"
            "/usr/libexec/sshd-keygen-wrapper" = "allow"
            "#,
            Some(true),
        );
        let commands = request.commands(&live());
        // Apply holds this one back until it has read back every other change.
        assert_eq!(commands.last(), Some(&turn_on_command()));
        assert_eq!(
            commands
                .iter()
                .map(|args| args.join(" "))
                .collect::<Vec<_>>(),
            vec![
                "--add /opt/homebrew/bin/node",
                "--unblockapp /opt/homebrew/bin/node",
                "--blockapp /usr/sbin/cupsd",
                "--remove /Applications/Some App.app",
                "--setallowsignedapp off",
                "--setstealthmode on",
                "--setglobalstate on",
            ]
        );
    }

    #[test]
    fn converged_request_has_no_commands_and_noop_plans() {
        let mut current = live();
        current.enabled = true;
        let mut request = request(
            r#"
            block_all = false
            [apps]
            "/usr/sbin/cupsd" = "allow"
            "/bin/missing" = "absent"
            "#,
            Some(false),
        );
        assert!(request.commands(&current).is_empty());
        request.inspection = Some(Ok(current));
        let plans = request.plans();
        assert_eq!(plans.len(), 3);
        assert!(plans.iter().all(|plan| plan.action == ResourceAction::Noop));
        assert_eq!(plans[0].id, policy_id());
        assert_eq!(plans[0].current, "enabled; block all off");
    }

    #[test]
    fn plans_report_changes() {
        let mut request = request(
            r#"
            state = "disabled"
            [apps]
            "~/bin/server" = "block"
            "/usr/sbin/cupsd" = "absent"
            "#,
            Some(false),
        );
        let mut current = live();
        current.enabled = true;
        request.inspection = Some(Ok(current.clone()));
        let plans = request.plans();
        assert_eq!(plans[0].action, ResourceAction::Update);
        assert_eq!(plans[0].desired, "disabled");
        assert_eq!(plans[1].id, app_id("/Users/ci/bin/server"));
        assert_eq!(plans[1].action, ResourceAction::Create);
        assert_eq!(plans[2].action, ResourceAction::Remove);
        assert_eq!(
            request.commands(&current)[0],
            vec!["--setglobalstate".to_string(), "off".to_string()]
        );

        request.inspection = Some(Err("socketfilterfw is missing".to_string()));
        assert!(
            request
                .plans()
                .iter()
                .all(|plan| plan.action == ResourceAction::Unknown)
        );
    }

    #[test]
    fn refuses_lockouts_over_ssh() {
        let refused = [
            "block_all = true",
            "allow_signed = false",
            "apps = { \"/usr/libexec/sshd-keygen-wrapper\" = \"block\" }",
            "apps = { \"/usr/sbin/sshd\" = \"absent\" }",
        ];
        for toml in refused {
            assert!(
                request(toml, Some(true)).validate_safety(None).is_err(),
                "{toml}"
            );
            assert!(request(toml, None).validate_safety(None).is_err(), "{toml}");
            assert!(
                request(toml, Some(false)).validate_safety(None).is_ok(),
                "{toml}"
            );
            let lockout = format!("allow_lockout = true\n{toml}");
            assert!(
                request(&lockout, Some(true)).validate_safety(None).is_ok(),
                "{toml}"
            );
            // Block all can turn an old macOS firewall back on, so it stays refused.
            let disabled = format!("state = \"disabled\"\n{toml}");
            assert_eq!(
                request(&disabled, Some(true)).validate_safety(None).is_ok(),
                toml != "block_all = true",
                "{toml}"
            );
        }
        // Block all that is already set issues no command, so it cannot turn the firewall on.
        let disabled = request("state = \"disabled\"\nblock_all = true", Some(true));
        let mut set = live();
        set.block_all = true;
        assert!(disabled.validate_safety(Some(&set)).is_ok());
        assert!(disabled.validate_safety(Some(&live())).is_err());
        let allowed = [
            "stealth_mode = true",
            "block_all = false",
            "allow_signed = false\napps = { \"/usr/libexec/sshd-keygen-wrapper\" = \"allow\" }",
            "apps = { \"/opt/homebrew/bin/node\" = \"block\" }",
        ];
        for toml in allowed {
            assert!(
                request(toml, Some(true)).validate_safety(None).is_ok(),
                "{toml}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_conflicting_rules_for_one_application() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("node");
        std::fs::write(&target, "").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let (target, link) = (target.to_str().unwrap(), link.to_str().unwrap());
        let conflict = request(
            &format!("apps = {{ \"{target}\" = \"allow\", \"{link}\" = \"block\" }}"),
            Some(false),
        );
        let err = conflict.validate_safety(None).unwrap_err().to_string();
        assert!(err.contains("same application"), "{err}");
        let agree = request(
            &format!("apps = {{ \"{target}\" = \"allow\", \"{link}\" = \"allow\" }}"),
            Some(false),
        );
        assert!(agree.validate_safety(None).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn matches_a_live_rule_listed_under_the_symlink_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Cellar-node");
        std::fs::write(&target, "").unwrap();
        let link = dir.path().join("node");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let target = std::fs::canonicalize(&target).unwrap();
        let target = target.to_str().unwrap();
        let link = link.to_str().unwrap();
        let mut live = live();
        live.enabled = true;
        live.apps.insert(target.to_string(), AppRule::Allow);

        let mut allow = request(&format!("apps = {{ \"{link}\" = \"allow\" }}"), Some(false));
        assert!(allow.commands(&live).is_empty());
        allow.inspection = Some(Ok(live.clone()));
        assert_eq!(allow.plans()[1].action, ResourceAction::Noop);

        let block = request(&format!("apps = {{ \"{link}\" = \"block\" }}"), Some(false));
        assert_eq!(block.commands(&live), vec![args(&["--blockapp", target])]);
        let absent = request(
            &format!("apps = {{ \"{link}\" = \"absent\" }}"),
            Some(false),
        );
        assert_eq!(absent.commands(&live), vec![args(&["--remove", target])]);
    }

    #[test]
    fn refuses_host_settings_that_turning_the_firewall_on_keeps() {
        let refused_live = [
            MacosFirewallLive {
                block_all: true,
                ..live()
            },
            MacosFirewallLive {
                allow_signed: false,
                apps: IndexMap::new(),
                ..live()
            },
            MacosFirewallLive {
                apps: [(SSHD_PATHS[1].to_string(), AppRule::Block)].into(),
                ..live()
            },
        ];
        for host in refused_live {
            let request = request("state = \"enabled\"", Some(true));
            assert!(request.validate_safety(Some(&host)).is_err(), "{host:?}");
            assert!(request.validate_safety(None).is_ok(), "{host:?}");
            // Already on: the SSH session running mise shows SSH gets through.
            let on = MacosFirewallLive {
                enabled: true,
                ..host.clone()
            };
            assert!(request.validate_safety(Some(&on)).is_ok(), "{host:?}");
        }
        // Declared settings override the ones the host would keep.
        let host = MacosFirewallLive {
            block_all: true,
            allow_signed: false,
            apps: [(SSHD_PATHS[1].to_string(), AppRule::Block)].into(),
            ..live()
        };
        let fixed = request(
            "block_all = false\napps = { \"/usr/libexec/sshd-keygen-wrapper\" = \"allow\" }",
            Some(true),
        );
        assert!(fixed.validate_safety(Some(&host)).is_ok());
        // The host's sshd entry still allows SSH when allow_signed goes off.
        let off = request("allow_signed = false", Some(true));
        assert!(off.validate_safety(Some(&live())).is_ok());
        assert!(off.validate_safety(None).is_err());
    }

    #[test]
    fn refuses_parent_directory_components() {
        let config: MacosFirewallTomlConfig = toml::from_str(
            "apps = { \"/usr/libexec/../libexec/sshd-keygen-wrapper\" = \"block\" }",
        )
        .unwrap();
        assert!(MacosFirewallRequest::from_toml(config, None, Some(true)).is_err());
    }

    #[test]
    fn live_sshd_allow_counts_while_the_firewall_is_on() {
        let on = MacosFirewallLive {
            enabled: true,
            ..live()
        };
        let request = request("allow_signed = false", Some(true));
        assert!(request.validate_safety(Some(&on)).is_ok());
        let no_sshd = MacosFirewallLive {
            apps: IndexMap::new(),
            ..on
        };
        assert!(request.validate_safety(Some(&no_sshd)).is_err());
    }

    #[test]
    fn sshd_paths_match_however_they_are_spelled() {
        for spelling in [
            "/usr/libexec/./sshd-keygen-wrapper",
            "//usr/libexec/sshd-keygen-wrapper/",
        ] {
            let toml = format!("apps = {{ \"{spelling}\" = \"block\" }}");
            let request = request(&toml, Some(true));
            assert_eq!(
                request.apps.keys().collect::<Vec<_>>(),
                vec![SSHD_PATHS[1]],
                "{spelling}"
            );
            assert!(request.validate_safety(None).is_err(), "{spelling}");
        }
    }

    #[test]
    fn app_paths_must_be_absolute() {
        let config: MacosFirewallTomlConfig =
            toml::from_str("apps = { \"bin/node\" = \"allow\" }").unwrap();
        assert!(MacosFirewallRequest::from_toml(config, None, Some(false)).is_err());
        let config: MacosFirewallTomlConfig = toml::from_str(
            "apps = { \"/Applications/A.app/\" = \"allow\", \"/Applications/A.app\" = \"block\" }",
        )
        .unwrap();
        assert!(MacosFirewallRequest::from_toml(config, None, Some(false)).is_err());
    }

    #[test]
    fn merges_local_over_inherited() {
        let global: MacosFirewallTomlConfig = toml::from_str(
            "stealth_mode = true\nblock_all = false\napps = { \"/a\" = \"allow\", \"/b\" = \"allow\" }",
        )
        .unwrap();
        let local: MacosFirewallTomlConfig =
            toml::from_str("block_all = true\napps = { \"/b\" = \"block\", \"/c\" = \"allow\" }")
                .unwrap();
        let merged = merge_toml_config(global, local, None);
        assert_eq!(merged.stealth_mode, Some(true));
        assert_eq!(merged.block_all, Some(true));
        assert_eq!(
            merged.apps.into_iter().collect::<Vec<_>>(),
            vec![
                ("/a".to_string(), MacosFirewallApp::Allow),
                ("/b".to_string(), MacosFirewallApp::Block),
                ("/c".to_string(), MacosFirewallApp::Allow),
            ]
        );
    }

    #[test]
    fn local_rule_overrides_an_inherited_spelling_of_the_same_app() {
        let home = Some(Path::new("/Users/ci"));
        let global: MacosFirewallTomlConfig =
            toml::from_str("apps = { \"~/Applications/Example.app\" = \"allow\" }").unwrap();
        let local: MacosFirewallTomlConfig =
            toml::from_str("apps = { \"/Users/ci/Applications/Example.app/\" = \"block\" }")
                .unwrap();
        // Both orders: normalized per file first, or raw as an include merges them.
        let raw = merge_toml_config(global.clone(), local.clone(), home);
        assert_eq!(raw.apps.len(), 1);
        let merged = merge_toml_config(
            normalize_toml_apps(global, home).unwrap(),
            normalize_toml_apps(local, home).unwrap(),
            home,
        );
        let request = MacosFirewallRequest::from_toml(merged, home, Some(false)).unwrap();
        assert_eq!(
            request.apps.into_iter().collect::<Vec<_>>(),
            vec![(
                "/Users/ci/Applications/Example.app".to_string(),
                MacosFirewallApp::Block
            )]
        );
    }

    #[test]
    fn merging_keeps_duplicates_within_one_table() {
        let included: MacosFirewallTomlConfig =
            toml::from_str("apps = { \"/Applications/B.app\" = \"allow\" }").unwrap();
        let own: MacosFirewallTomlConfig = toml::from_str(
            "apps = { \"/Applications/A.app\" = \"allow\", \"/Applications/A.app/\" = \"block\" }",
        )
        .unwrap();
        let merged = merge_toml_config(included, own, None);
        assert!(MacosFirewallRequest::from_toml(merged, None, Some(false)).is_err());

        // A duplicate in the included table is not hidden by a local rule for that app.
        let included: MacosFirewallTomlConfig = toml::from_str(
            "apps = { \"/Applications/A.app\" = \"allow\", \"/Applications/A.app/\" = \"block\" }",
        )
        .unwrap();
        let own: MacosFirewallTomlConfig =
            toml::from_str("apps = { \"/Applications/A.app\" = \"block\" }").unwrap();
        let merged = merge_toml_config(included, own, None);
        assert!(MacosFirewallRequest::from_toml(merged, None, Some(false)).is_err());
    }

    #[test]
    fn leaves_a_setting_this_macos_does_not_report() {
        let mut request = request("allow_signed_downloaded = false", Some(false));
        let old = MacosFirewallLive {
            enabled: true,
            allow_signed_downloaded: None,
            ..live()
        };
        assert!(request.commands(&old).is_empty());
        request.inspection = Some(Ok(old));
        let plan = &request.plans()[0];
        assert_eq!(plan.action, ResourceAction::Noop);
        assert_eq!(plan.current, plan.desired);
        assert!(
            plan.desired.contains(DOWNLOADED_UNREPORTED),
            "{}",
            plan.desired
        );
    }

    #[test]
    fn detects_sshd_ancestor() {
        let ps = "    1     0 /sbin/launchd\n  400     1 /usr/sbin/sshd\n  500   400 /usr/libexec/sshd-session\n  600   500 -zsh\n  700   600 /usr/local/bin/mise\n  800     1 /System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal\n  900   800 -zsh\n";
        assert_eq!(ssh_ancestor_in_ps(ps, 700), Some(true));
        assert_eq!(ssh_ancestor_in_ps(ps, 900), Some(false));
        assert_eq!(ssh_ancestor_in_ps(ps, 12345), None);
    }
}
