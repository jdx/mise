//! The machine's hostname and timezone, from `[bootstrap.settings.host]`.
//!
//! Reading needs no root: the hostname comes from `/etc/hostname`, the running kernel and
//! `/etc/hosts` on Linux, and from `scutil --get` on macOS; the timezone from the
//! `/etc/localtime` link. Writing needs root, so it goes through the
//! `bootstrap __apply-system-plan` helper, which runs `hostnamectl` and `timedatectl` on Linux,
//! and `scutil --set` and `systemsetup -settimezone` on macOS.

use std::path::Path;

use eyre::{Result, bail, eyre};
use serde::Deserialize;

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourcePlan};
use crate::templating::{Templated, TemplatedExt};
use mise_config::bootstrap::{HostSettingsTomlConfig, plugin_identity};

/// The section's name under `[bootstrap.settings]`; it is built in, not a plugin.
pub const NAME: &str = "host";

/// The address Debian and its derivatives give the machine's own name in `/etc/hosts` when it
/// has no permanent address of its own there.
#[cfg(any(target_os = "linux", test))]
const LOOPBACK_NAME_ADDRESS: &str = "127.0.1.1";

const ZONEINFO: &str = "/usr/share/zoneinfo";

/// The hostname and timezone `[bootstrap.settings.host]` declares, rendered and merged across
/// config files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostSettings {
    pub hostname: Option<String>,
    pub timezone: Option<String>,
}

impl HostSettings {
    pub fn is_empty(&self) -> bool {
        self.hostname.is_none() && self.timezone.is_none()
    }

    /// Each declared key with its value, hostname first.
    pub fn entries(&self) -> Vec<(&'static str, &str)> {
        [
            ("hostname", self.hostname.as_deref()),
            ("timezone", self.timezone.as_deref()),
        ]
        .into_iter()
        .filter_map(|(key, value)| Some((key, value?)))
        .collect()
    }

    /// Fills each key this one leaves unset from `lower`.
    fn fill(&mut self, lower: Self) {
        if self.hostname.is_none() {
            self.hostname = lower.hostname;
        }
        if self.timezone.is_none() {
            self.timezone = lower.timezone;
        }
    }
}

pub fn is_available() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos"))
}

pub fn unavailable_reason() -> String {
    "only available on Linux and macOS".to_string()
}

/// The merged `[bootstrap.settings.host]`. Within one config hierarchy the most local config that
/// sets a key wins; independent bootstrap roots must not set a key to different values.
///
/// String values are Tera templates, rendered against the declaring file's context, so
/// `hostname = "{{ bootstrap.host.name }}"` names a remote host after its inventory entry.
pub fn from_config(config: &Config) -> Result<HostSettings> {
    let mut merged = HostSettings::default();
    for config_files in config.bootstrap_config_maps() {
        let mut root = HostSettings::default();
        // config_files is ordered local -> global
        for cf in config_files.values() {
            let Some(bootstrap) = cf.bootstrap_config() else {
                continue;
            };
            for (name, table) in bootstrap.settings {
                if plugin_identity(&name) == NAME {
                    root.fill(declared(config, cf.get_path(), table)?);
                }
            }
        }
        for (key, value) in root.entries() {
            let slot = match key {
                "hostname" => &mut merged.hostname,
                _ => &mut merged.timezone,
            };
            match slot {
                Some(other) if other != value => bail!(
                    "[bootstrap.settings.host]: {key} is {other:?} in one bootstrap config root \
                     and {value:?} in another; set it in one root only"
                ),
                Some(_) => {}
                None => *slot = Some(value.to_string()),
            }
        }
    }
    Ok(merged)
}

/// One config file's `[bootstrap.settings.host]`, rendered and checked.
fn declared(config: &Config, path: &Path, table: toml::Table) -> Result<HostSettings> {
    let section: Templated<HostSettingsTomlConfig> =
        Templated::deserialize(toml::Value::Table(table)).map_err(|err| {
            eyre!(
                "invalid [bootstrap.settings.host] in {}: {err}",
                path.display()
            )
        })?;
    for field in section.ignored_fields() {
        warn!(
            "unknown key in {}: bootstrap.settings.host.{field}",
            path.display()
        );
    }
    let section = section.render(config, path)?;
    let settings = HostSettings {
        hostname: section.hostname.map(|name| name.trim().to_string()),
        timezone: section.timezone.map(|zone| zone.trim().to_string()),
    };
    if let Some(hostname) = &settings.hostname {
        validate_hostname(hostname)
            .map_err(|err| eyre!("[bootstrap.settings.host] in {}: {err}", path.display()))?;
    }
    if let Some(timezone) = &settings.timezone {
        validate_timezone(timezone)
            .map_err(|err| eyre!("[bootstrap.settings.host] in {}: {err}", path.display()))?;
    }
    Ok(settings)
}

/// A hostname of DNS labels: letters, digits and hyphens, at most 63 characters each and 64 in
/// all, which is what the kernel and `hostnamectl` hold.
pub fn validate_hostname(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("hostname is empty");
    }
    if name.len() > 64 {
        bail!("hostname {name:?} is longer than 64 characters");
    }
    for label in name.split('.') {
        let valid = !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !valid {
            bail!(
                "hostname {name:?} is not a valid hostname: each dot-separated part must be 1 to 63 \
                 letters, digits or hyphens, and not start or end with a hyphen"
            );
        }
    }
    Ok(())
}

/// An IANA timezone name, such as `UTC` or `Europe/Berlin`: a path under the zoneinfo database.
pub fn validate_timezone(zone: &str) -> Result<()> {
    let valid = !zone.is_empty()
        && !zone.starts_with('/')
        && zone
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && zone
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+'));
    if !valid {
        bail!("timezone {zone:?} is not a timezone name such as UTC or Europe/Berlin");
    }
    Ok(())
}

/// How a declared key compares with the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyState {
    Set,
    Differs,
    /// mise could not read the current value, or cannot set the declared one.
    Unknown(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyStatus {
    pub key: &'static str,
    pub desired: String,
    /// The current value, with any part that disagrees, such as the running hostname or the
    /// `/etc/hosts` entry.
    pub current: String,
    pub state: KeyState,
}

impl KeyStatus {
    pub fn is_set(&self) -> bool {
        self.state == KeyState::Set
    }

    pub fn state_str(&self) -> String {
        match &self.state {
            KeyState::Set => "set".to_string(),
            KeyState::Differs => "differs".to_string(),
            KeyState::Unknown(reason) => format!("unknown ({reason})"),
        }
    }

    pub fn resource_id(&self) -> ResourceId {
        ResourceId::new(NAME, self.key)
    }

    pub fn plan(&self) -> ResourcePlan {
        ResourcePlan::new(
            self.resource_id(),
            self.current.clone(),
            self.desired.clone(),
            match self.state {
                KeyState::Set => ResourceAction::Noop,
                KeyState::Differs => ResourceAction::Update,
                KeyState::Unknown(_) => ResourceAction::Unknown,
            },
        )
    }
}

/// Compares each declared key with the machine. Side-effect free, and needs no root.
pub fn status(settings: &HostSettings) -> Vec<KeyStatus> {
    settings
        .entries()
        .into_iter()
        .map(|(key, desired)| {
            let read = if !is_available() {
                Err(eyre!(unavailable_reason()))
            } else if key == "hostname" {
                hostname_status(desired)
            } else {
                timezone_status(desired)
            };
            match read {
                Ok((current, state)) => KeyStatus {
                    key,
                    desired: desired.to_string(),
                    current,
                    state,
                },
                Err(err) => KeyStatus {
                    key,
                    desired: desired.to_string(),
                    current: String::new(),
                    state: KeyState::Unknown(format!("{err:#}")),
                },
            }
        })
        .collect()
}

/// Sets each declared key that differs, as root. A dry run only reports them. Returns the keys
/// that changed, or would change.
pub fn apply(settings: &HostSettings, dry_run: bool) -> Result<Vec<KeyStatus>> {
    if settings.is_empty() {
        return Ok(vec![]);
    }
    if !is_available() {
        bail!(
            "[bootstrap.settings.host] cannot be applied here: {}",
            unavailable_reason()
        );
    }
    let mut changed = vec![];
    for status in status(settings) {
        match &status.state {
            KeyState::Set => info!("host: {} already {}", status.key, status.desired),
            KeyState::Unknown(reason) if !dry_run => {
                bail!("[bootstrap.settings.host] {}: {reason}", status.key)
            }
            KeyState::Unknown(reason) => warn!(
                "host: would not set {} to {}: {reason}",
                status.key, status.desired
            ),
            KeyState::Differs => {
                info!(
                    "host: {}{} {} -> {}",
                    if dry_run { "would set " } else { "" },
                    status.key,
                    status.current,
                    status.desired
                );
                changed.push(status);
            }
        }
    }
    if dry_run || changed.is_empty() {
        return Ok(changed);
    }
    write(&changed_settings(&changed))?;
    for status in status(&changed_settings(&changed)) {
        if !status.is_set() {
            bail!(
                "[bootstrap.settings.host] {} is {} after setting it to {}",
                status.key,
                if status.current.is_empty() {
                    status.state_str()
                } else {
                    status.current
                },
                status.desired
            );
        }
    }
    Ok(changed)
}

fn changed_settings(changed: &[KeyStatus]) -> HostSettings {
    let value = |key| {
        changed
            .iter()
            .find(|status| status.key == key)
            .map(|status| status.desired.clone())
    };
    HostSettings {
        hostname: value("hostname"),
        timezone: value("timezone"),
    }
}

/// Sets every key in `settings`, as root, without comparing first.
pub fn write(settings: &HostSettings) -> Result<()> {
    let mut actions = vec![];
    if let Some(hostname) = &settings.hostname {
        actions.push(crate::managed_files::PrivilegedAction::SetHostname {
            hostname: hostname.clone(),
        });
    }
    if let Some(timezone) = &settings.timezone {
        actions.push(crate::managed_files::PrivilegedAction::SetTimezone {
            timezone: timezone.clone(),
        });
    }
    if actions.is_empty() {
        return Ok(());
    }
    crate::managed_files::PrivilegedPlan { actions }.run()
}

// --- hostname ---------------------------------------------------------------------------------

/// The hostname parts that disagree with `desired`, for status.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
#[derive(Debug, Default, PartialEq, Eq)]
struct HostnameParts {
    /// The configured hostname: `/etc/hostname` on Linux, `HostName` on macOS.
    configured: Option<String>,
    /// Other parts that disagree, as "name: value".
    notes: Vec<String>,
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
impl HostnameParts {
    fn status(self, desired: &str) -> (String, KeyState) {
        let configured = self.configured.unwrap_or_else(|| "(unset)".to_string());
        if configured == desired && self.notes.is_empty() {
            return (configured, KeyState::Set);
        }
        let current = if self.notes.is_empty() {
            configured
        } else {
            format!("{configured} ({})", self.notes.join("; "))
        };
        (current, KeyState::Differs)
    }
}

#[cfg(target_os = "linux")]
fn hostname_status(desired: &str) -> Result<(String, KeyState)> {
    let configured = match std::fs::read_to_string("/etc/hostname") {
        Ok(content) => parse_etc_hostname(&content),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(eyre!("cannot read /etc/hostname: {err}")),
    };
    let running = nix::unistd::gethostname()
        .map(|name| name.to_string_lossy().into_owned())
        .map_err(|err| eyre!("cannot read the running hostname: {err}"))?;
    let hosts = match std::fs::read_to_string("/etc/hosts") {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(eyre!("cannot read /etc/hosts: {err}")),
    };
    Ok(linux_hostname_parts(configured, &running, &hosts, desired).status(desired))
}

#[cfg(any(target_os = "linux", test))]
fn linux_hostname_parts(
    configured: Option<String>,
    running: &str,
    hosts: &str,
    desired: &str,
) -> HostnameParts {
    let mut notes = vec![];
    if configured.as_deref() != Some(running) {
        notes.push(format!("running: {running}"));
    }
    if hosts_edit(hosts, desired).is_some() {
        notes.push(match loopback_names(hosts) {
            Some(names) => format!("/etc/hosts {LOOPBACK_NAME_ADDRESS}: {}", names.join(" ")),
            None => format!("/etc/hosts: no {desired}"),
        });
    }
    HostnameParts { configured, notes }
}

/// The hostname in `/etc/hostname`: its first line that is not blank or a comment.
fn parse_etc_hostname(content: &str) -> Option<String> {
    content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
}

/// The names on the first `127.0.1.1` line of `/etc/hosts`.
#[cfg(any(target_os = "linux", test))]
fn loopback_names(hosts: &str) -> Option<Vec<String>> {
    hosts.lines().find_map(|line| {
        let mut fields = line.split('#').next().unwrap_or("").split_whitespace();
        (fields.next() == Some(LOOPBACK_NAME_ADDRESS)).then(|| fields.map(str::to_string).collect())
    })
}

/// `/etc/hosts` with `hostname` on its `127.0.1.1` line, or `None` when it needs no change.
///
/// A `127.0.1.1` line that does not name `hostname` gets it in place of its names, with the
/// short name after a fully qualified one, as Debian writes it. Without such a line, one is
/// added, unless another line already names `hostname`, such as one for the machine's address.
/// Other lines are kept as they are.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn hosts_edit(hosts: &str, hostname: &str) -> Option<String> {
    let names = match hostname.split_once('.') {
        Some((short, _)) => format!("{hostname} {short}"),
        None => hostname.to_string(),
    };
    let names_hostname = |line: &str| {
        line.split('#')
            .next()
            .unwrap_or("")
            .split_whitespace()
            .skip(1)
            .any(|name| name.eq_ignore_ascii_case(hostname))
    };
    let mut lines = vec![];
    let mut found = false;
    let mut changed = false;
    for line in hosts.lines() {
        let (data, comment) = match line.split_once('#') {
            Some((data, comment)) => (data, Some(comment)),
            None => (line, None),
        };
        let is_loopback_name =
            data.split_whitespace().next() == Some(LOOPBACK_NAME_ADDRESS) && !found;
        if !is_loopback_name {
            lines.push(line.to_string());
            continue;
        }
        found = true;
        if names_hostname(line) {
            lines.push(line.to_string());
        } else {
            changed = true;
            lines.push(match comment {
                Some(comment) => format!("{LOOPBACK_NAME_ADDRESS}\t{names} #{comment}"),
                None => format!("{LOOPBACK_NAME_ADDRESS}\t{names}"),
            });
        }
    }
    if !found && !hosts.lines().any(names_hostname) {
        changed = true;
        lines.push(format!("{LOOPBACK_NAME_ADDRESS}\t{names}"));
    }
    changed.then(|| {
        let mut content = lines.join("\n");
        content.push('\n');
        content
    })
}

#[cfg(target_os = "macos")]
fn hostname_status(desired: &str) -> Result<(String, KeyState)> {
    let configured = scutil_get("HostName")?;
    let mut notes = vec![];
    let local = local_host_name(desired);
    match scutil_get("LocalHostName")? {
        Some(name) if name == local => {}
        name => notes.push(format!(
            "LocalHostName: {}",
            name.unwrap_or_else(|| "(unset)".to_string())
        )),
    }
    match scutil_get("ComputerName")? {
        Some(name) if name == desired => {}
        name => notes.push(format!(
            "ComputerName: {}",
            name.unwrap_or_else(|| "(unset)".to_string())
        )),
    }
    Ok(HostnameParts { configured, notes }.status(desired))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn hostname_status(_desired: &str) -> Result<(String, KeyState)> {
    Err(eyre!(unavailable_reason()))
}

/// The Bonjour name macOS gives a hostname: its first label, since `LocalHostName` holds no dots.
#[cfg(any(target_os = "macos", test))]
fn local_host_name(hostname: &str) -> &str {
    hostname.split('.').next().unwrap_or(hostname)
}

/// `scutil --get <key>`, or `None` when the key is not set.
#[cfg(target_os = "macos")]
fn scutil_get(key: &str) -> Result<Option<String>> {
    let output = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", key])
        .output()
        .map_err(|err| eyre!("cannot run scutil: {err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() {
        return Ok(Some(stdout).filter(|name| !name.is_empty()));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stdout.contains("not set") || stderr.contains("not set") {
        return Ok(None);
    }
    bail!(
        "scutil --get {key} failed with {}: {}",
        output.status,
        stderr.trim()
    )
}

// --- timezone ---------------------------------------------------------------------------------

fn timezone_status(desired: &str) -> Result<(String, KeyState)> {
    let current = current_timezone()?;
    if current.as_deref() == Some(desired) {
        return Ok((desired.to_string(), KeyState::Set));
    }
    let current = current.unwrap_or_else(|| "(unset)".to_string());
    if !Path::new(ZONEINFO).join(desired).is_file() {
        return Ok((
            current,
            KeyState::Unknown(format!(
                "{ZONEINFO}/{desired} does not exist; check the name, or install the tzdata package"
            )),
        ));
    }
    Ok((current, KeyState::Differs))
}

/// The zone `/etc/localtime` links to, such as `Europe/Berlin`, or `None` when it is missing.
fn current_timezone() -> Result<Option<String>> {
    match std::fs::read_link("/etc/localtime") {
        Ok(target) => zone_from_link(&target).map(Some).ok_or_else(|| {
            eyre!(
                "/etc/localtime links to {}, which is not in a zoneinfo directory",
                target.display()
            )
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        // a copy rather than a link: Debian also records the name in /etc/timezone
        Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {
            std::fs::read_to_string("/etc/timezone")
                .ok()
                .and_then(|content| parse_etc_hostname(&content))
                .map(Some)
                .ok_or_else(|| {
                    eyre!("/etc/localtime is not a link, so mise cannot tell which zone it holds")
                })
        }
        Err(err) => Err(eyre!("cannot read /etc/localtime: {err}")),
    }
}

/// `Europe/Berlin` from `/usr/share/zoneinfo/Europe/Berlin`, `../usr/share/zoneinfo/Europe/Berlin`
/// or macOS's `/var/db/timezone/zoneinfo/Europe/Berlin`.
fn zone_from_link(target: &Path) -> Option<String> {
    let target = target.to_string_lossy();
    let (_, zone) = target.rsplit_once("zoneinfo/")?;
    let zone = zone
        .strip_prefix("posix/")
        .unwrap_or(zone)
        .trim_end_matches('/');
    (!zone.is_empty()).then(|| zone.to_string())
}

// --- writing, as root ---------------------------------------------------------------------------

/// Sets the hostname. Runs in the privileged helper, as root.
#[cfg(target_os = "linux")]
pub(crate) fn set_hostname(hostname: &str) -> Result<()> {
    validate_hostname(hostname)?;
    run_tool("hostnamectl", &["set-hostname", hostname])?;
    let hosts_path = Path::new("/etc/hosts");
    let hosts = match std::fs::read_to_string(hosts_path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(eyre!("cannot read /etc/hosts: {err}")),
    };
    if let Some(content) = hosts_edit(&hosts, hostname) {
        write_in_place(hosts_path, &content)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn set_hostname(hostname: &str) -> Result<()> {
    validate_hostname(hostname)?;
    for (key, value) in [
        ("HostName", hostname),
        ("LocalHostName", local_host_name(hostname)),
        ("ComputerName", hostname),
    ] {
        run_tool("/usr/sbin/scutil", &["--set", key, value])?;
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn set_hostname(_hostname: &str) -> Result<()> {
    bail!(
        "[bootstrap.settings.host] cannot set the hostname here: {}",
        unavailable_reason()
    )
}

/// Sets the timezone. Runs in the privileged helper, as root.
#[cfg(target_os = "linux")]
pub(crate) fn set_timezone(timezone: &str) -> Result<()> {
    validate_timezone(timezone)?;
    run_tool("timedatectl", &["set-timezone", timezone])
}

#[cfg(target_os = "macos")]
pub(crate) fn set_timezone(timezone: &str) -> Result<()> {
    validate_timezone(timezone)?;
    run_tool("/usr/sbin/systemsetup", &["-settimezone", timezone])
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn set_timezone(_timezone: &str) -> Result<()> {
    bail!(
        "[bootstrap.settings.host] cannot set the timezone here: {}",
        unavailable_reason()
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_tool(program: &str, args: &[&str]) -> Result<()> {
    let output = match std::process::Command::new(program).args(args).output() {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => bail!(
            "{program} was not found; on Linux, [bootstrap.settings.host] needs systemd's \
             hostnamectl and timedatectl"
        ),
        Err(err) => bail!("cannot run {program}: {err}"),
    };
    if !output.status.success() {
        bail!(
            "{program} {} failed with {}: {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Replaces `path`'s content, keeping its inode, owner and mode. `/etc/hosts` is often a bind
/// mount, as in a container, which a rename cannot replace.
#[cfg(target_os = "linux")]
fn write_in_place(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|err| eyre!("cannot write {}: {err}", path.display()))?;
    file.write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|err| eyre!("cannot write {}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostnames_are_dns_labels() {
        for name in ["elm", "mini-1", "elm.example.com", "a", "x1"] {
            assert!(validate_hostname(name).is_ok(), "{name}");
        }
        let long = "a".repeat(65);
        for name in [
            "",
            "-elm",
            "elm-",
            "mini_1",
            "elm..com",
            "elm.",
            "has space",
            &long,
        ] {
            assert!(validate_hostname(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn timezones_are_zoneinfo_paths() {
        for zone in [
            "UTC",
            "Etc/UTC",
            "Europe/Berlin",
            "America/Port-au-Prince",
            "Etc/GMT+5",
        ] {
            assert!(validate_timezone(zone).is_ok(), "{zone}");
        }
        for zone in [
            "",
            "/etc/passwd",
            "../x",
            "Europe//Berlin",
            "Europe/../x",
            "a b",
        ] {
            assert!(validate_timezone(zone).is_err(), "{zone:?}");
        }
    }

    #[test]
    fn the_zone_is_read_from_the_localtime_link() {
        for (target, zone) in [
            ("/usr/share/zoneinfo/Europe/Berlin", "Europe/Berlin"),
            ("../usr/share/zoneinfo/Etc/UTC", "Etc/UTC"),
            (
                "/var/db/timezone/zoneinfo/America/New_York",
                "America/New_York",
            ),
            ("/usr/share/zoneinfo/posix/UTC", "UTC"),
        ] {
            assert_eq!(zone_from_link(Path::new(target)).as_deref(), Some(zone));
        }
        assert_eq!(zone_from_link(Path::new("/etc/elsewhere")), None);
        assert_eq!(zone_from_link(Path::new("/usr/share/zoneinfo/")), None);
    }

    #[test]
    fn etc_hostname_skips_comments_and_blank_lines() {
        assert_eq!(
            parse_etc_hostname("# set by cloud-init\n\n  elm  \n").as_deref(),
            Some("elm")
        );
        assert_eq!(parse_etc_hostname("\n# only a comment\n"), None);
    }

    #[test]
    fn the_loopback_line_gets_the_new_name() {
        let hosts = "127.0.0.1\tlocalhost\n127.0.1.1\tdebian debian # cloud\n::1 localhost\n";
        assert_eq!(
            hosts_edit(hosts, "elm").as_deref(),
            Some("127.0.0.1\tlocalhost\n127.0.1.1\telm # cloud\n::1 localhost\n")
        );
        assert_eq!(
            hosts_edit(hosts, "elm.example.com").as_deref(),
            Some("127.0.0.1\tlocalhost\n127.0.1.1\telm.example.com elm # cloud\n::1 localhost\n")
        );
    }

    #[test]
    fn a_loopback_line_that_names_the_host_is_kept() {
        let hosts = "127.0.0.1 localhost\n127.0.1.1 elm.example.com elm\n";
        assert_eq!(hosts_edit(hosts, "elm"), None);
        assert_eq!(hosts_edit(hosts, "ELM"), None);
        // the edit is idempotent
        let edited = hosts_edit("127.0.1.1 old\n", "elm").unwrap();
        assert_eq!(hosts_edit(&edited, "elm"), None);
    }

    #[test]
    fn a_missing_loopback_line_is_added_unless_another_line_names_the_host() {
        assert_eq!(
            hosts_edit("127.0.0.1 localhost", "elm").as_deref(),
            Some("127.0.0.1 localhost\n127.0.1.1\telm\n")
        );
        assert_eq!(hosts_edit("", "elm").as_deref(), Some("127.0.1.1\telm\n"));
        assert_eq!(
            hosts_edit("127.0.0.1 localhost\n2.29.232.84 elm\n", "elm"),
            None
        );
        // a comment that mentions the name does not count
        assert_eq!(
            hosts_edit("127.0.0.1 localhost # elm\n", "elm").as_deref(),
            Some("127.0.0.1 localhost # elm\n127.0.1.1\telm\n")
        );
    }

    #[test]
    fn only_the_first_loopback_line_is_rewritten() {
        assert_eq!(
            hosts_edit("127.0.1.1 old\n127.0.1.1 other\n", "elm").as_deref(),
            Some("127.0.1.1\telm\n127.0.1.1 other\n")
        );
    }

    #[test]
    fn linux_hostname_status_names_each_part_that_disagrees() {
        let hosts = "127.0.1.1 elm\n";
        assert_eq!(
            linux_hostname_parts(Some("elm".into()), "elm", hosts, "elm").status("elm"),
            ("elm".to_string(), KeyState::Set)
        );
        assert_eq!(
            linux_hostname_parts(Some("old".into()), "old", "127.0.1.1 old\n", "elm").status("elm"),
            (
                "old (/etc/hosts 127.0.1.1: old)".to_string(),
                KeyState::Differs
            )
        );
        assert_eq!(
            linux_hostname_parts(Some("elm".into()), "localhost", hosts, "elm").status("elm"),
            ("elm (running: localhost)".to_string(), KeyState::Differs)
        );
        assert_eq!(
            linux_hostname_parts(None, "elm", "", "elm").status("elm"),
            (
                "(unset) (running: elm; /etc/hosts: no elm)".to_string(),
                KeyState::Differs
            )
        );
    }

    #[test]
    fn macos_local_host_name_is_the_first_label() {
        assert_eq!(local_host_name("mini-1.lan"), "mini-1");
        assert_eq!(local_host_name("mini-1"), "mini-1");
    }

    #[test]
    fn statuses_plan_as_resources() {
        let status = KeyStatus {
            key: "timezone",
            desired: "UTC".into(),
            current: "Europe/Berlin".into(),
            state: KeyState::Differs,
        };
        let plan = status.plan();
        assert_eq!(plan.id, ResourceId::new("host", "timezone"));
        assert_eq!(plan.action, ResourceAction::Update);
        let set = KeyStatus {
            state: KeyState::Set,
            ..status.clone()
        };
        assert_eq!(set.plan().action, ResourceAction::Noop);
        let unknown = KeyStatus {
            state: KeyState::Unknown("no zone".into()),
            ..status
        };
        assert_eq!(unknown.plan().action, ResourceAction::Unknown);
        assert_eq!(unknown.state_str(), "unknown (no zone)");
    }

    #[test]
    fn changed_settings_keep_only_the_changed_keys() {
        let changed = vec![KeyStatus {
            key: "timezone",
            desired: "UTC".into(),
            current: "Europe/Berlin".into(),
            state: KeyState::Differs,
        }];
        assert_eq!(
            changed_settings(&changed),
            HostSettings {
                hostname: None,
                timezone: Some("UTC".into()),
            }
        );
    }
}
