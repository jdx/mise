//! The host firewall on macOS, and on systems where mise manages none. On macOS this is `[bootstrap.macos.firewall]`, the
//! Application Firewall (see `macos_firewall`); `[bootstrap.linux.firewall]` is skipped with a
//! warning so one config can be shared across hosts. Windows has `firewall_windows.rs`.

use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::host::Config;
use crate::macos_firewall::{self, MacosFirewallRequest};
use crate::resources::{ResourceAction, ResourceId, ResourcePlan};
pub use mise_config::firewall::FirewallTomlConfig;

/// A macOS Application Firewall request, or `None` for a `[bootstrap.linux.firewall]` that
/// status reports as unsupported here.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FirewallRequest {
    macos: Option<MacosFirewallRequest>,
}

/// `mise bootstrap` and `mise bootstrap plan` skip the firewall section of another platform,
/// so one config can be shared across hosts.
pub fn prepare_request_from_config(config: &Config) -> Result<Option<FirewallRequest>> {
    if linux_configured(config) {
        warn_once!("ignoring [bootstrap.linux.firewall] on non-Linux host");
    }
    if windows_configured(config) {
        warn_once!("ignoring [bootstrap.windows.firewall] on non-Windows host");
    }
    macos_request(config)
}

#[cfg(target_os = "macos")]
fn macos_request(config: &Config) -> Result<Option<FirewallRequest>> {
    let Some(toml) = macos_config(config, Some(&mise_util::dirs::HOME))? else {
        return Ok(None);
    };
    let request = MacosFirewallRequest::from_toml(toml, Some(&mise_util::dirs::HOME), over_ssh())?;
    Ok(Some(FirewallRequest {
        macos: Some(request),
    }))
}

#[cfg(not(target_os = "macos"))]
fn macos_request(config: &Config) -> Result<Option<FirewallRequest>> {
    if macos_configured(config) {
        warn_once!("ignoring [bootstrap.macos.firewall] on non-macOS host");
    }
    Ok(None)
}

/// The explicit `mise bootstrap firewall apply` refuses a firewall it cannot manage here.
pub fn request_from_config(config: &Config) -> Result<Option<FirewallRequest>> {
    let Some(mut request) = prepare_request_from_config(config)? else {
        if linux_configured(config) {
            if cfg!(target_os = "macos") {
                bail!(
                    "[bootstrap.linux.firewall] is only supported on Linux; use [bootstrap.macos.firewall] on macOS"
                );
            }
            bail!("bootstrap firewall management is only supported on Linux and macOS");
        }
        if !cfg!(target_os = "macos") && macos_configured(config) {
            bail!("[bootstrap.macos.firewall] is only supported on macOS");
        }
        if windows_configured(config) {
            bail!("[bootstrap.windows.firewall] is only supported on Windows");
        }
        return Ok(None);
    };
    inspect_request(&mut request)?;
    Ok(Some(request))
}

pub fn status_request_from_config(config: &Config) -> Result<Option<FirewallRequest>> {
    if let Some(mut request) = prepare_request_from_config(config)? {
        inspect_request(&mut request)?;
        return Ok(Some(request));
    }
    Ok(linux_configured(config).then_some(FirewallRequest { macos: None }))
}

/// Only a Linux firewall is kept on record without a declaration.
pub fn recorded_without_config_plans() -> Vec<ResourcePlan> {
    vec![]
}

pub fn validate_request(request: &FirewallRequest) -> Result<()> {
    match &request.macos {
        // Reading the firewall needs no elevation, and lets an sshd entry it already allows
        // count; when it cannot be read, only the config is checked.
        Some(macos) => macos.validate_safety(inspect_live().ok().as_ref()),
        None => Ok(()),
    }
}

/// Reads the Application Firewall without elevation: every `socketfilterfw --get*` option and
/// `--listapps` work for any user, so status and dry runs never prompt for a password.
pub fn inspect_request(request: &mut FirewallRequest) -> Result<()> {
    if let Some(macos) = &mut request.macos {
        // A lockout-prone declaration is reported as unknown so read-only commands still work,
        // and apply refuses it.
        // Read first, so the lockout check weighs what the firewall already allows. A firewall
        // that cannot be read is reported as unknown, and apply refuses it.
        macos.inspection = Some(
            inspect_live()
                .and_then(|live| macos.validate_safety(Some(&live)).map(|()| live))
                .map_err(|error| error.to_string()),
        );
    }
    Ok(())
}

impl FirewallRequest {
    pub fn policy_id(&self) -> ResourceId {
        match &self.macos {
            Some(_) => macos_firewall::policy_id(),
            None => ResourceId::new("firewall", "linux"),
        }
    }

    pub fn plans(&self) -> Vec<ResourcePlan> {
        match &self.macos {
            Some(macos) => macos.plans(),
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
    let Some(macos) = &request.macos else {
        bail!("[bootstrap.linux.firewall] is only supported on Linux");
    };
    if !dry_run {
        let live = match &macos.inspection {
            Some(Ok(live)) => Some(live),
            _ => None,
        };
        macos.validate_safety(live)?;
    }
    let plan = macos.plans();
    let changes = plan
        .iter()
        .filter(|resource| resource.action != ResourceAction::Noop)
        .count();
    if changes == 0 {
        info!("firewall: already converged");
        return Ok(());
    }
    let live = match &macos.inspection {
        Some(Ok(live)) => live,
        _ => {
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
    };
    if dry_run {
        for args in macos.commands(live) {
            let mut command = vec![macos_firewall::SOCKETFILTERFW.to_string()];
            command.extend(args);
            miseprintln!("would run {}", shell_words::join(command));
        }
        return Ok(());
    }
    let destructive = plan.iter().any(|resource| {
        resource.action == ResourceAction::Remove
            || resource.id == macos_firewall::policy_id()
                && live.enabled
                && macos.state == macos_firewall::MacosFirewallState::Disabled
    });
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

pub fn inspect_privileged_plan_from_stdin() -> Result<()> {
    bail!("the elevated firewall inspection is only used on Linux")
}

#[cfg(target_os = "macos")]
pub fn apply_privileged_plan_from_stdin() -> Result<()> {
    use std::path::Path;

    let request: FirewallRequest = serde_json::from_reader(std::io::stdin().lock())?;
    let Some(macos) = request.macos else {
        bail!("[bootstrap.linux.firewall] is only supported on Linux");
    };
    for (path, app) in &macos.apps {
        if *app != macos_firewall::MacosFirewallApp::Absent && !Path::new(path).exists() {
            bail!("[bootstrap.macos.firewall] app '{path}' does not exist");
        }
    }
    let live = inspect_live()?;
    macos.validate_safety(Some(&live))?;
    // socketfilterfw reports some refusals, such as a setting a configuration profile manages,
    // only on stdout, so read the result back: before turning the firewall on, so a refused
    // `--setblockall off` or `--unblockapp` cannot leave SSH blocked, and again at the end.
    if macos.state == macos_firewall::MacosFirewallState::Disabled {
        return apply_disabled(&macos, &live);
    }
    // Application rules run first and are read back before any option changes: an sshd allow
    // that did not take must not be followed by `--setallowsigned off` or `--setblockall on`.
    let apps = macos.app_commands(&live);
    let live = if apps.is_empty() {
        live
    } else {
        for args in &apps {
            socketfilterfw(args)?;
        }
        let live = inspect_live()?;
        let remaining = macos.app_commands(&live);
        if !remaining.is_empty() {
            bail!(
                "the Application Firewall did not take these application changes, so no option was changed; a configuration profile may manage it: {}",
                remaining
                    .iter()
                    .map(shell_words::join)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        macos.validate_safety(Some(&live))?;
        live
    };
    let turn_on = macos_firewall::turn_on_command();
    let commands = macos.commands(&live);
    let enabling = commands.last() == Some(&turn_on);
    for args in commands
        .iter()
        .filter(|args| !enabling || **args != turn_on)
    {
        socketfilterfw(args)?;
    }
    if enabling {
        let before = inspect_live()?;
        let remaining = macos.commands(&before);
        // Empty means the firewall came on with the other changes, as `--setblockall on` does
        // on older macOS versions.
        if !remaining.is_empty() && remaining != [turn_on.clone()] {
            bail!(
                "not turning the Application Firewall on: it did not take these changes; a configuration profile may manage it: {}",
                remaining
                    .iter()
                    .filter(|args| **args != turn_on)
                    .map(shell_words::join)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if !remaining.is_empty() {
            macos.validate_safety(Some(&before))?;
            socketfilterfw(&turn_on)?;
        }
    }
    let remaining = macos.commands(&inspect_live()?);
    if !remaining.is_empty() {
        bail!(
            "the Application Firewall did not take these changes; a configuration profile may manage it: {}",
            remaining
                .iter()
                .map(shell_words::join)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

/// Turn the firewall off and confirm it is off before any other change: the lockout check lets a
/// disabled config block sshd because an off firewall filters nothing. Changes then run, and the
/// firewall is turned off again if one of them, such as `--setblockall on` in older macOS
/// versions, turned it back on.
#[cfg(target_os = "macos")]
fn apply_disabled(
    macos: &macos_firewall::MacosFirewallRequest,
    live: &macos_firewall::MacosFirewallLive,
) -> Result<()> {
    let turn_off = ["--setglobalstate", "off"];
    let mut live = live.clone();
    if live.enabled {
        socketfilterfw(&turn_off)?;
        live = inspect_live()?;
        if live.enabled {
            bail!(
                "the Application Firewall stayed on after --setglobalstate off, so no other change was made; a configuration profile may manage it"
            );
        }
        // Turning the firewall off can clear block all on older macOS versions, where it is a
        // global state. Setting it again would turn the firewall back on, so check again.
        macos.validate_safety(Some(&live))?;
    }
    let mut result = Ok(());
    for args in macos.commands(&live) {
        if let Err(err) = socketfilterfw(&args) {
            result = Err(err);
            break;
        }
    }
    // Read only the global state to decide whether to turn the firewall off again, and turn it
    // off when even that cannot be read: an extra `--setglobalstate off` is harmless.
    let state = socketfilterfw(&["--getglobalstate"])
        .and_then(|output| macos_firewall::parse_global_state(&output));
    let turned_back_on = state.as_ref().map_or(true, |on| *on);
    if turned_back_on && let Err(off_err) = socketfilterfw(&turn_off) {
        let mut errors = vec![];
        if let Err(err) = &result {
            errors.push(err.to_string());
        }
        if let Err(err) = &state {
            errors.push(format!("reading the firewall state failed: {err}"));
        }
        errors.push(format!(
            "turning the Application Firewall off again failed: {off_err}"
        ));
        bail!("{}", errors.join("; "));
    }
    result?;
    let after = inspect_live()?;
    if after.enabled {
        bail!(
            "the Application Firewall stayed on after --setglobalstate off; a configuration profile may manage it"
        );
    }
    let remaining = macos.commands(&after);
    if turned_back_on && remaining == [vec!["--setblockall".to_string(), "on".to_string()]] {
        bail!(
            "this macOS keeps block all as a firewall state, which turning the firewall off clears: block_all = true cannot hold while state = \"disabled\"; remove block_all or enable the firewall"
        );
    }
    if !remaining.is_empty() {
        bail!(
            "the Application Firewall did not take these changes; a configuration profile may manage it: {}",
            remaining
                .iter()
                .map(shell_words::join)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn apply_privileged_plan_from_stdin() -> Result<()> {
    bail!("bootstrap firewall management is only supported on Linux and macOS")
}

#[cfg(target_os = "macos")]
fn inspect_live() -> Result<macos_firewall::MacosFirewallLive> {
    let (allow_signed, allow_signed_downloaded) =
        macos_firewall::parse_allow_signed(&socketfilterfw(&["--getallowsigned"])?)?;
    Ok(macos_firewall::MacosFirewallLive {
        enabled: macos_firewall::parse_global_state(&socketfilterfw(&["--getglobalstate"])?)?,
        block_all: macos_firewall::parse_block_all(&socketfilterfw(&["--getblockall"])?)?,
        stealth_mode: macos_firewall::parse_stealth_mode(&socketfilterfw(&["--getstealthmode"])?)?,
        allow_signed,
        allow_signed_downloaded,
        apps: macos_firewall::parse_list_apps(&socketfilterfw(&["--listapps"])?)?,
    })
}

#[cfg(not(target_os = "macos"))]
fn inspect_live() -> Result<macos_firewall::MacosFirewallLive> {
    bail!("the Application Firewall exists only on macOS")
}

#[cfg(target_os = "macos")]
fn socketfilterfw<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Result<String> {
    use jdx_err::WrapErr;

    let output = std::process::Command::new(macos_firewall::SOCKETFILTERFW)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .wrap_err_with(|| format!("running {}", macos_firewall::SOCKETFILTERFW))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let shown = args
            .iter()
            .map(|arg| arg.as_ref().to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        bail!(
            "{} {shown} failed with {}: {}{}",
            macos_firewall::SOCKETFILTERFW,
            output.status,
            stdout.trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(stdout)
}

/// Whether mise runs over SSH. `sudo` strips `SSH_CONNECTION`, so fall back to looking for an
/// sshd ancestor; `None` when neither answers, which the lockout check treats as SSH.
#[cfg(target_os = "macos")]
fn over_ssh() -> macos_firewall::OverSsh {
    if ["SSH_CONNECTION", "SSH_CLIENT"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
    {
        return Some(true);
    }
    let output = std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,comm="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    macos_firewall::ssh_ancestor_in_ps(&String::from_utf8_lossy(&output.stdout), std::process::id())
}

fn linux_configured(config: &Config) -> bool {
    config.config_files().values().any(|cf| {
        cf.bootstrap_config()
            .is_some_and(|bootstrap| bootstrap.linux.firewall.is_some())
    })
}

fn windows_configured(config: &Config) -> bool {
    config.config_files().values().any(|cf| {
        cf.bootstrap_config()
            .is_some_and(|bootstrap| bootstrap.windows.firewall.is_some())
    })
}

fn macos_configured(config: &Config) -> bool {
    config.config_files().values().any(|cf| {
        cf.bootstrap_config()
            .is_some_and(|bootstrap| bootstrap.macos.firewall.is_some())
    })
}

/// `[bootstrap.macos.firewall]` merged from the most global file to the most local one.
#[cfg(target_os = "macos")]
fn macos_config(
    config: &Config,
    home: Option<&std::path::Path>,
) -> Result<Option<macos_firewall::MacosFirewallTomlConfig>> {
    let mut merged: Option<macos_firewall::MacosFirewallTomlConfig> = None;
    for cf in config.config_files().values().rev() {
        if let Some(local) = cf.bootstrap_config().and_then(|b| b.macos.firewall) {
            let local = macos_firewall::normalize_toml_apps(local, home)?;
            merged = Some(macos_firewall::merge_toml_config(
                merged.unwrap_or_default(),
                local,
                home,
            ));
        }
    }
    Ok(merged)
}
