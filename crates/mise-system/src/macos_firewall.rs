//! `[bootstrap.macos.firewall]`: the macOS Application Firewall, driven through
//! `socketfilterfw`.
//!
//! The Application Firewall filters incoming connections by application, not by
//! port or address, so this is a separate table from `[bootstrap.linux.firewall]`.
//! Everything it manages can be read back from `socketfilterfw`, so mise keeps no
//! state file: status compares the config with the live settings, and keys the
//! config leaves unset, like applications it does not list, are left alone.
//!
//! The parsing, planning and lockout check here are platform-independent so they
//! are tested on every host; only the `firewall` module on macOS runs them.

use std::collections::HashSet;
use std::path::Path;

use eyre::{Result, bail};
use indexmap::IndexMap;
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
    for (path, app) in local.apps {
        inherited.apps.insert(path, app);
    }
    inherited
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
    /// when it cannot tell whether it does.
    pub fn validate_safety(&self) -> Result<()> {
        if self.allow_lockout || self.over_ssh == Some(false) {
            return Ok(());
        }
        let Some(risk) = self.lockout_risk() else {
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

    fn lockout_risk(&self) -> Option<String> {
        if self.state == MacosFirewallState::Disabled {
            // An off firewall blocks nothing, whatever else is set.
            return None;
        }
        if self.block_all == Some(true) {
            return Some(
                "block_all = true blocks Remote Login (SSH) along with every other sharing service"
                    .to_string(),
            );
        }
        for path in SSHD_PATHS {
            match self.apps.get(path) {
                Some(MacosFirewallApp::Block) => {
                    return Some(format!("blocking '{path}' blocks Remote Login (SSH)"));
                }
                Some(MacosFirewallApp::Absent) => {
                    return Some(format!(
                        "removing '{path}' from the firewall can block Remote Login (SSH)"
                    ));
                }
                _ => {}
            }
        }
        let sshd_allowed = SSHD_PATHS
            .iter()
            .any(|path| self.apps.get(*path) == Some(&MacosFirewallApp::Allow));
        if self.allow_signed == Some(false) && !sshd_allowed {
            return Some(format!(
                "allow_signed = false stops allowing sshd automatically; also allow \"{}\" in apps",
                SSHD_PATHS[1]
            ));
        }
        None
    }

    fn desired_description(&self) -> String {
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
        flag("allow downloaded signed", self.allow_signed_downloaded);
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

    fn app_commands(&self, live: &MacosFirewallLive) -> Vec<Vec<String>> {
        let mut commands = vec![];
        for (path, app) in &self.apps {
            match (app, live.apps.get(path)) {
                (MacosFirewallApp::Absent, Some(_)) => commands.push(args(&["--remove", path])),
                (MacosFirewallApp::Allow, None) => {
                    commands.push(args(&["--add", path]));
                    commands.push(args(&["--unblockapp", path]));
                }
                (MacosFirewallApp::Allow, Some(AppRule::Block)) => {
                    commands.push(args(&["--unblockapp", path]));
                }
                (MacosFirewallApp::Block, None) => {
                    commands.push(args(&["--add", path]));
                    commands.push(args(&["--blockapp", path]));
                }
                (MacosFirewallApp::Block, Some(AppRule::Allow)) => {
                    commands.push(args(&["--blockapp", path]));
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
            let desired = desired?;
            (current != Some(desired)).then(|| args(&[option, on_off(desired)]))
        })
        .collect()
    }

    pub fn plans(&self) -> Vec<ResourcePlan> {
        let desired = self.desired_description();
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
            let current = live.apps.get(path).copied();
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
    let expanded = match path.strip_prefix("~/") {
        Some(rest) => match home {
            Some(home) => home.join(rest).to_string_lossy().into_owned(),
            None => bail!(
                "[bootstrap.macos.firewall] app '{path}': cannot expand ~ without a home directory"
            ),
        },
        None => path.to_string(),
    };
    if !expanded.starts_with('/') {
        bail!("[bootstrap.macos.firewall] app '{path}' must be an absolute path");
    }
    // `socketfilterfw --listapps` reports a bundle without a trailing slash.
    let trimmed = expanded.trim_end_matches('/');
    Ok(if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    })
}

/// Parse `socketfilterfw --getglobalstate`: "Firewall is enabled. (State = 1)".
/// State 2 is the "block all" state of older macOS versions, which is also on.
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

/// Parse `--getblockall`: "Firewall has block all state set to disabled."
pub fn parse_block_all(output: &str) -> Result<bool> {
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
                request(toml, Some(true)).validate_safety().is_err(),
                "{toml}"
            );
            assert!(request(toml, None).validate_safety().is_err(), "{toml}");
            assert!(
                request(toml, Some(false)).validate_safety().is_ok(),
                "{toml}"
            );
            let lockout = format!("allow_lockout = true\n{toml}");
            assert!(
                request(&lockout, Some(true)).validate_safety().is_ok(),
                "{toml}"
            );
            let disabled = format!("state = \"disabled\"\n{toml}");
            assert!(
                request(&disabled, Some(true)).validate_safety().is_ok(),
                "{toml}"
            );
        }
        let allowed = [
            "stealth_mode = true",
            "block_all = false",
            "allow_signed = false\napps = { \"/usr/libexec/sshd-keygen-wrapper\" = \"allow\" }",
            "apps = { \"/opt/homebrew/bin/node\" = \"block\" }",
        ];
        for toml in allowed {
            assert!(
                request(toml, Some(true)).validate_safety().is_ok(),
                "{toml}"
            );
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
        let merged = merge_toml_config(global, local);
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
    fn detects_sshd_ancestor() {
        let ps = "    1     0 /sbin/launchd\n  400     1 /usr/sbin/sshd\n  500   400 /usr/libexec/sshd-session\n  600   500 -zsh\n  700   600 /usr/local/bin/mise\n  800     1 /System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal\n  900   800 -zsh\n";
        assert_eq!(ssh_ancestor_in_ps(ps, 700), Some(true));
        assert_eq!(ssh_ancestor_in_ps(ps, 900), Some(false));
        assert_eq!(ssh_ancestor_in_ps(ps, 12345), None);
    }
}
