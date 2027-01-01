//! The machine's hostname and timezone, from `[bootstrap.settings.host]`.
//!
//! Reading needs no root: the hostname comes from `/etc/hostname`, the running kernel and
//! `/etc/hosts` on Linux, and from `scutil --get` on macOS; the timezone from the
//! `/etc/localtime` link. Writing needs root, so it goes through the
//! `bootstrap __apply-system-plan` helper, which runs `hostnamectl` and `timedatectl` on Linux,
//! and `scutil --set` and `systemsetup -settimezone` on macOS. Windows has functions for both
//! (see `windows_host`), which need a process with administrator rights.

use std::path::Path;

use jdx_err::{Result, bail, err};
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

#[cfg(any(not(windows), test))]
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
    cfg!(any(target_os = "linux", target_os = "macos", windows))
}

pub fn unavailable_reason() -> String {
    "only available on Linux, macOS and Windows".to_string()
}

/// The merged `[bootstrap.settings.host]`. Within one config hierarchy the most local config that
/// sets a key wins; independent bootstrap roots must not set a key to different values.
///
/// String values are Tera templates, rendered against the declaring file's context, so
/// `hostname = "{{ bootstrap.host.name }}"` names a remote host after its inventory entry.
pub fn from_config(config: &Config) -> Result<HostSettings> {
    let mut merged = HostSettings::default();
    // a root whose hostname template names this machine, so a local run leaves it alone
    let mut left_alone = false;
    for config_files in config.bootstrap_config_maps() {
        let mut root = HostSettings::default();
        // a local hostname template that leaves the hostname alone still overrides a lower
        // config's hostname
        let mut hostname_decided = false;
        let mut root_leaves_hostname = false;
        // config_files is ordered local -> global
        for cf in config_files.values() {
            let Some(bootstrap) = cf.bootstrap_config() else {
                continue;
            };
            for (name, table) in bootstrap.settings {
                if plugin_identity(&name) == NAME {
                    let Declared {
                        mut settings,
                        leaves_hostname,
                    } = declared(config, cf.get_path(), table)?;
                    if hostname_decided {
                        settings.hostname = None;
                    } else {
                        root_leaves_hostname = leaves_hostname;
                    }
                    hostname_decided |= settings.hostname.is_some() || leaves_hostname;
                    root.fill(settings);
                }
            }
        }
        if root_leaves_hostname {
            left_alone = true;
        }
        if let (true, Some(hostname)) = (
            left_alone,
            merged.hostname.as_ref().or(root.hostname.as_ref()),
        ) {
            bail!(
                "[bootstrap.settings.host]: hostname is {hostname:?} in one bootstrap config root, \
                 and a template that names this machine in another; set it in one root only"
            );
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

/// Whether any config file has a `[bootstrap.settings.host]` section, even one that leaves every
/// key alone. Reads no template.
pub fn is_declared(config: &Config) -> bool {
    config.bootstrap_config_maps().iter().any(|config_files| {
        config_files.values().any(|cf| {
            cf.bootstrap_config().is_some_and(|bootstrap| {
                bootstrap
                    .settings
                    .keys()
                    .any(|name| plugin_identity(name) == NAME)
            })
        })
    })
}

/// One config file's `[bootstrap.settings.host]`, rendered and checked.
///
/// On a local run, a hostname template that renders this machine's own name, as
/// `{{ bootstrap.host.name }}` does, leaves the hostname alone: that template is how one config
/// names each remote host after its inventory entry, and run locally it would otherwise copy
/// the running name into the static hostname, or on macOS over the computer's other names.
fn declared(config: &Config, path: &Path, table: toml::Table) -> Result<Declared> {
    let hostname_is_template = table
        .get("hostname")
        .and_then(toml::Value::as_str)
        .is_some_and(mise_util::tera::contains_template_syntax);
    let section: Templated<HostSettingsTomlConfig> =
        Templated::deserialize(toml::Value::Table(table)).map_err(|err| {
            err!(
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
    let mut settings = HostSettings {
        hostname: section.hostname.map(|name| name.trim().to_string()),
        timezone: section
            .timezone
            .map(|zone| normalize_timezone(zone.trim()).to_string()),
    };
    if hostname_is_template
        && is_available()
        && !crate::host_context::is_remote()
        && settings.hostname.as_deref() == Some(crate::host_context::hostname().as_str())
    {
        debug!(
            "[bootstrap.settings.host] in {}: the hostname template names this machine, so a \
             local bootstrap leaves the hostname alone",
            path.display()
        );
        settings.hostname = None;
        return finish(settings, path, true);
    }
    finish(settings, path, false)
}

/// One config file's `[bootstrap.settings.host]`.
struct Declared {
    settings: HostSettings,
    /// It declares a hostname, which a local run leaves alone.
    leaves_hostname: bool,
}

fn finish(settings: HostSettings, path: &Path, leaves_hostname: bool) -> Result<Declared> {
    if let Some(hostname) = &settings.hostname {
        validate_hostname(hostname)
            .map_err(|err| err!("[bootstrap.settings.host] in {}: {err}", path.display()))?;
    }
    if let Some(timezone) = &settings.timezone {
        validate_timezone(timezone)
            .map_err(|err| err!("[bootstrap.settings.host] in {}: {err}", path.display()))?;
    }
    Ok(Declared {
        settings,
        leaves_hostname,
    })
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

/// `posix/Europe/Berlin` is the same zone as `Europe/Berlin`, the name `timedatectl` and
/// `systemsetup` take.
fn normalize_timezone(zone: &str) -> &str {
    zone.strip_prefix("posix/").unwrap_or(zone)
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
        #[cfg_attr(not(windows), expect(unused_mut))]
        let mut plan = ResourcePlan::new(
            self.resource_id(),
            self.current.clone(),
            self.desired.clone(),
            match self.state {
                KeyState::Set => ResourceAction::Noop,
                KeyState::Differs => ResourceAction::Update,
                KeyState::Unknown(_) => ResourceAction::Unknown,
            },
        );
        // elsewhere the apply asks for the rights itself
        #[cfg(windows)]
        {
            plan.needs_sudo =
                self.state == KeyState::Differs && !crate::windows_security::is_elevated();
        }
        plan
    }
}

/// Compares each declared key with the machine. Side-effect free, and needs no root.
pub fn status(settings: &HostSettings) -> Vec<KeyStatus> {
    settings
        .entries()
        .into_iter()
        .map(|(key, desired)| {
            let read = if !is_available() {
                Err(err!(unavailable_reason()))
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
    let mut refused = false;
    for status in status(settings) {
        match &status.state {
            KeyState::Set => info!("host: {} already {}", status.key, status.desired),
            KeyState::Unknown(reason) if !dry_run => {
                bail!("[bootstrap.settings.host] {}: {reason}", status.key)
            }
            KeyState::Unknown(reason) => {
                refused = true;
                warn!(
                    "host: would not set {} to {}: {reason}",
                    status.key, status.desired
                )
            }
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
    if dry_run {
        // the rest of the dry run previews what the apply renders after the rename; nothing after
        // this step renders the host section again. A refused key means the apply changes nothing.
        if let Some(hostname) = changed_settings(&changed).hostname.filter(|_| !refused) {
            crate::host_context::hostname_changed(&hostname);
        }
        return Ok(changed);
    }
    if changed.is_empty() {
        return Ok(changed);
    }
    write(&changed_settings(&changed))?;
    if let Some(hostname) = changed_settings(&changed).hostname {
        crate::host_context::hostname_changed(&hostname);
    }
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

/// The hostname `apply` would set: none when the hostname already matches, when a key cannot be
/// read (the apply refuses before writing), or when host settings cannot be applied here.
pub fn planned_hostname(settings: &HostSettings) -> Option<String> {
    if settings.hostname.is_none() || !is_available() {
        return None;
    }
    let statuses = status(settings);
    if statuses
        .iter()
        .any(|status| matches!(status.state, KeyState::Unknown(_)))
    {
        return None;
    }
    statuses
        .into_iter()
        .find(|status| status.key == "hostname" && status.state == KeyState::Differs)
        .map(|status| status.desired)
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
        Err(err) => return Err(err!("cannot read /etc/hostname: {err}")),
    };
    let running = nix::unistd::gethostname()
        .map(|name| name.to_string_lossy().into_owned())
        .map_err(|err| err!("cannot read the running hostname: {err}"))?;
    let hosts = match std::fs::read_to_string("/etc/hosts") {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err!("cannot read /etc/hosts: {err}")),
    };
    let status = linux_hostname_parts(configured, &running, &hosts, desired).status(desired);
    if status.1 != KeyState::Set
        && hosts_edit(&hosts, desired).is_some()
        && let Some(reason) = linked_hosts(Path::new("/etc/hosts"))
    {
        return Ok((status.0, KeyState::Unknown(reason)));
    }
    Ok(status)
}

/// Why `path` cannot be edited: root does not write through a link, whose target anyone who
/// controls a directory on its way could choose.
#[cfg(target_os = "linux")]
fn linked_hosts(path: &Path) -> Option<String> {
    std::fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_symlink())
        .then(|| {
            format!(
                "{} is a link, which mise does not write through; add the name to the file it \
                 links to",
                path.display()
            )
        })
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
#[cfg(any(not(windows), test))]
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

#[cfg(windows)]
use crate::windows_host::{hostname_status, timezone_status};
#[cfg(windows)]
pub(crate) use crate::windows_host::{set_hostname, set_timezone};

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn hostname_status(_desired: &str) -> Result<(String, KeyState)> {
    Err(err!(unavailable_reason()))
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
        .map_err(|err| err!("cannot run scutil: {err}"))?;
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

#[cfg(not(windows))]
fn timezone_status(desired: &str) -> Result<(String, KeyState)> {
    let zone_file = Path::new(ZONEINFO).join(desired);
    let current = current_timezone(&zone_file)?;
    let current_display = current.clone().unwrap_or_else(|| "(unset)".to_string());
    // a link that names the zone does not make up for the zone missing
    if !zone_file.is_file() {
        return Ok((
            current_display,
            KeyState::Unknown(format!(
                "{} does not exist; check the name, or install the tzdata package",
                zone_file.display()
            )),
        ));
    }
    // such as zone.tab or tzdata.zi, which timedatectl and systemsetup refuse
    if !is_tzif(&zone_file) {
        return Ok((
            current_display,
            KeyState::Unknown(format!("{} is not a timezone", zone_file.display())),
        ));
    }
    if current.as_deref() == Some(desired) {
        return Ok((current_display, KeyState::Set));
    }
    Ok((current_display, KeyState::Differs))
}

#[cfg(any(not(windows), test))]
/// Whether `path` is a compiled zone: TZif files start with that magic.
fn is_tzif(path: &Path) -> bool {
    use std::io::Read;
    let mut magic = [0; 4];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok()
        && &magic == b"TZif"
}

#[cfg(not(windows))]
/// The zone `/etc/localtime` holds, such as `Europe/Berlin`, or `None` when it is missing.
///
/// `/etc/localtime` is normally a link into the zoneinfo database. A copy is compared with
/// `desired_file`, the desired zone's file, and otherwise named by Debian's `/etc/timezone`.
fn current_timezone(desired_file: &Path) -> Result<Option<String>> {
    let localtime = Path::new("/etc/localtime");
    match std::fs::read_link(localtime) {
        Ok(target) => zone_from_link(&target).map(Some).ok_or_else(|| {
            err!(
                "/etc/localtime links to {}, which is not in a zoneinfo directory",
                target.display()
            )
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {
            let copy = std::fs::read(localtime)
                .map_err(|err| err!("cannot read /etc/localtime: {err}"))?;
            if std::fs::read(desired_file).is_ok_and(|zone| zone == copy) {
                return Ok(Some(zone_name(desired_file)));
            }
            // /etc/timezone only labels the copy: it may name the desired zone while the copy
            // holds another one's rules
            let desired = zone_name(desired_file);
            Ok(Some(
                match std::fs::read_to_string("/etc/timezone")
                    .ok()
                    .and_then(|content| parse_etc_hostname(&content))
                    .map(|zone| normalize_timezone(&zone).to_string())
                {
                    Some(label) if label == desired => {
                        format!("{label} (/etc/localtime holds other rules)")
                    }
                    Some(label) => label,
                    None => "(a copy of another zone)".to_string(),
                },
            ))
        }
        Err(err) => Err(err!("cannot read /etc/localtime: {err}")),
    }
}

#[cfg(any(not(windows), test))]
/// The zone a file under [`ZONEINFO`] holds.
fn zone_name(zone_file: &Path) -> String {
    zone_file.strip_prefix(ZONEINFO).map_or_else(
        |_| zone_file.display().to_string(),
        |zone| zone.display().to_string(),
    )
}

#[cfg(any(not(windows), test))]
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
    let hosts_path = Path::new("/etc/hosts");
    let hosts = match std::fs::read_to_string(hosts_path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err!("cannot read /etc/hosts: {err}")),
    };
    let edit = hosts_edit(&hosts, hostname);
    // refused before the hostname changes, so a run never leaves them disagreeing
    if edit.is_some()
        && let Some(reason) = linked_hosts(hosts_path)
    {
        bail!("{reason}");
    }
    run_tool("hostnamectl", &["set-hostname", hostname])?;
    if let Some(content) = edit {
        replace_hosts(hosts_path, &content)?;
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

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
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
    let zones = tool_output("/usr/sbin/systemsetup", &["-listtimezones"])?;
    if lists_zone(&zones, timezone) {
        return run_tool("/usr/sbin/systemsetup", &["-settimezone", timezone]);
    }
    // systemsetup refuses zones its list leaves out, such as UTC and Etc/UTC, though macOS has
    // them. Setting a zone is linking /etc/localtime to its file, so mise does that itself.
    // the path systemsetup links to: /usr/share/zoneinfo links to it, and it links to the
    // current tzdata version, so a link through it follows tzdata updates
    let zoneinfo = Path::new("/var/db/timezone/zoneinfo");
    let zoneinfo = if zoneinfo.is_dir() {
        zoneinfo
    } else {
        Path::new(ZONEINFO)
    };
    link_localtime(Path::new("/etc/localtime"), &zoneinfo.join(timezone))
}

/// Whether `systemsetup -listtimezones` output names `zone`: one indented name per line.
#[cfg(any(target_os = "macos", test))]
fn lists_zone(listing: &str, zone: &str) -> bool {
    listing.lines().any(|line| line.trim() == zone)
}

/// Points `localtime` at `zone_file`, replacing the old link in one rename.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn link_localtime(localtime: &Path, zone_file: &Path) -> Result<()> {
    if !zone_file.is_file() {
        bail!("{} does not exist", zone_file.display());
    }
    let dir = localtime.parent().unwrap_or(Path::new("/"));
    let temp = dir.join(format!(".localtime.mise-{}", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    std::os::unix::fs::symlink(zone_file, &temp)
        .map_err(|err| err!("cannot create {}: {err}", temp.display()))?;
    std::fs::rename(&temp, localtime).map_err(|err| {
        let _ = std::fs::remove_file(&temp);
        err!("cannot replace {}: {err}", localtime.display())
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn set_timezone(_timezone: &str) -> Result<()> {
    bail!(
        "[bootstrap.settings.host] cannot set the timezone here: {}",
        unavailable_reason()
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_tool(program: &str, args: &[&str]) -> Result<()> {
    tool_output(program, args).map(|_| ())
}

/// Runs `program` and returns its standard output.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn tool_output(program: &str, args: &[&str]) -> Result<String> {
    let output = match std::process::Command::new(program).args(args).output() {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => bail!(
            "{program} was not found; on Linux, [bootstrap.settings.host] needs systemd's \
             hostnamectl and timedatectl"
        ),
        Err(err) => bail!("cannot run {program}: {err}"),
    };
    if !output.status.success() {
        // systemsetup reports its errors on standard output
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let message = [stderr.trim(), stdout.trim()]
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        bail!(
            "{program} {} failed with {}: {message}",
            args.join(" "),
            output.status,
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Replaces `/etc/hosts` with `content`, so a failed write never leaves it half written.
///
/// A regular file is replaced by a new one with the same owner, mode and extended attributes (an
/// SELinux label, ACLs), or written in place when those cannot be copied. `/etc/hosts` is often a
/// bind mount, as in a container, which a rename cannot replace, and `/etc` may be read-only
/// while the mount is not: those are written in place, after keeping a copy of the old content
/// in `/etc/hosts.mise-bak`, or in a temporary file when `/etc` cannot hold one. A link is
/// refused.
#[cfg(target_os = "linux")]
fn replace_hosts(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;

    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err!("cannot read {}: {err}", path.display())),
    };
    if let Some(reason) = linked_hosts(path) {
        bail!("{reason}");
    }
    if metadata.as_ref().is_none_or(|metadata| metadata.is_file())
        && replace_by_rename(path, metadata.as_ref(), content)?
    {
        return Ok(());
    }
    let backup = match std::fs::read(path) {
        Ok(old) => Some(keep_backup(path, &old)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err!("cannot read {}: {err}", path.display())),
    };
    let written = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .and_then(|mut file| {
            file.write_all(content.as_bytes())?;
            file.sync_all()
        });
    match (written, backup) {
        (Ok(()), backup) => {
            if let Some(backup) = backup {
                let _ = std::fs::remove_file(backup);
            }
            Ok(())
        }
        (Err(err), Some(backup)) => Err(err!(
            "cannot write {}: {err}; its previous content is in {}",
            path.display(),
            backup.display()
        )),
        (Err(err), None) => Err(err!("cannot write {}: {err}", path.display())),
    }
}

/// Writes `content` to a new file next to `path` and renames it over `path`. `false` when that
/// cannot work here, so the caller writes in place: the directory refuses new files, or `path`
/// is a mount point or on another file system. Any other failure, such as a full disk, is an
/// error, and `path` is left as it was.
#[cfg(target_os = "linux")]
fn replace_by_rename(
    path: &Path,
    metadata: Option<&std::fs::Metadata>,
    content: &str,
) -> Result<bool> {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let dir = path.parent().unwrap_or(Path::new("/"));
    let mut temp = match tempfile::Builder::new()
        .prefix(".hosts.mise-")
        .tempfile_in(dir)
    {
        Ok(temp) => temp,
        // tempfile wraps the error with its path, so only its kind is left to go by
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::ReadOnlyFilesystem | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            debug!("cannot replace {} by a rename: {err}", path.display());
            return Ok(false);
        }
        Err(err) => return Err(err!("cannot write {}: {err}", path.display())),
    };
    let mode = metadata.map_or(0o644, |metadata| metadata.mode() & 0o7777);
    let written = temp
        .write_all(content.as_bytes())
        .and_then(|()| {
            temp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(mode))
        })
        .and_then(|()| match metadata {
            Some(metadata) => std::os::unix::fs::fchown(
                temp.as_file(),
                Some(metadata.uid()),
                Some(metadata.gid()),
            ),
            None => Ok(()),
        })
        .and_then(|()| temp.as_file().sync_all());
    written.map_err(|err| err!("cannot write {}: {err}", path.display()))?;
    // after the mode, which an ACL's mask follows
    if metadata.is_some() && !copy_attributes(path, temp.as_file()) {
        debug!(
            "cannot give a new {} the old one's attributes; writing it in place",
            path.display()
        );
        return Ok(false);
    }
    match temp.persist(path) {
        Ok(_) => Ok(true),
        Err(err)
            if [nix::errno::Errno::EBUSY, nix::errno::Errno::EXDEV]
                .iter()
                .any(|errno| err.error.raw_os_error() == Some(*errno as i32)) =>
        {
            Ok(false)
        }
        Err(err) => Err(err!("cannot replace {}: {}", path.display(), err.error)),
    }
}

/// Copies the extended attributes of `from`, such as its SELinux label and ACLs, to `to`, so a
/// file that replaces it is as readable as it was. False when one cannot be copied; a file system
/// without extended attributes has none to copy.
#[cfg(target_os = "linux")]
fn copy_attributes(from: &Path, to: &std::fs::File) -> bool {
    use xattr::FileExt;
    let names = match xattr::list(from) {
        Ok(names) => names,
        Err(err) => return err.raw_os_error() == Some(nix::errno::Errno::EOPNOTSUPP as i32),
    };
    names.into_iter().all(|name| match xattr::get(from, &name) {
        Ok(Some(value)) => to.set_xattr(&name, &value).is_ok(),
        Ok(None) => true,
        Err(_) => false,
    })
}

/// Keeps `old`, the content of `path`, in a new file next to it: `hosts.mise-bak`, or
/// `hosts.mise-bak.<n>` when an earlier failed write left that one, which is kept as it is. A new
/// temporary file holds it when that directory cannot.
#[cfg(target_os = "linux")]
fn keep_backup(path: &Path, old: &[u8]) -> Result<std::path::PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    for n in 0..100 {
        let backup = match n {
            0 => path.with_file_name("hosts.mise-bak"),
            n => path.with_file_name(format!("hosts.mise-bak.{n}")),
        };
        // readable by root only, as the temporary file below is: /etc/hosts may be restricted
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&backup)
        {
            Ok(mut file) => {
                if file.write_all(old).and_then(|()| file.sync_all()).is_ok() {
                    return Ok(backup);
                }
                let _ = std::fs::remove_file(&backup);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => break,
        }
    }
    let mut temp = tempfile::Builder::new()
        .prefix("hosts.mise-bak-")
        .tempfile()
        .map_err(|err| err!("cannot keep a copy of {}: {err}", path.display()))?;
    std::io::Write::write_all(&mut temp, old)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|err| err!("cannot keep a copy of {}: {err}", path.display()))?;
    let (_, backup) = temp
        .keep()
        .map_err(|err| err!("cannot keep a copy of {}: {}", path.display(), err.error))?;
    Ok(backup)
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
    fn only_compiled_zones_are_timezones() {
        let dir = tempfile::tempdir().unwrap();
        let zone = dir.path().join("UTC");
        std::fs::write(&zone, b"TZif2\0\0\0").unwrap();
        assert!(is_tzif(&zone));
        let table = dir.path().join("zone.tab");
        std::fs::write(&table, "# tz zone descriptions\n").unwrap();
        assert!(!is_tzif(&table));
        let short = dir.path().join("short");
        std::fs::write(&short, "TZ").unwrap();
        assert!(!is_tzif(&short));
        assert!(!is_tzif(&dir.path().join("missing")));
    }

    #[test]
    fn the_systemsetup_listing_is_one_zone_per_line() {
        let listing = "Time Zones:\n Africa/Abidjan\n GMT\n Pacific/Chatham\n";
        assert!(lists_zone(listing, "GMT"));
        assert!(lists_zone(listing, "Pacific/Chatham"));
        assert!(!lists_zone(listing, "UTC"));
        assert!(!lists_zone(listing, "Pacific"));
    }

    #[cfg(unix)]
    #[test]
    fn localtime_is_relinked_in_one_rename() {
        let dir = tempfile::tempdir().unwrap();
        let zones = dir.path().join("zoneinfo");
        std::fs::create_dir_all(zones.join("Pacific")).unwrap();
        std::fs::write(zones.join("UTC"), "utc").unwrap();
        std::fs::write(zones.join("Pacific/Chatham"), "chatham").unwrap();
        let localtime = dir.path().join("localtime");
        std::os::unix::fs::symlink(zones.join("Pacific/Chatham"), &localtime).unwrap();

        link_localtime(&localtime, &zones.join("UTC")).unwrap();
        assert_eq!(std::fs::read_link(&localtime).unwrap(), zones.join("UTC"));
        assert_eq!(
            zone_from_link(&std::fs::read_link(&localtime).unwrap()).as_deref(),
            Some("UTC")
        );
        // nothing is left beside it
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        // a zone with no file is refused and the link stays
        assert!(link_localtime(&localtime, &zones.join("Nowhere")).is_err());
        assert_eq!(std::fs::read_link(&localtime).unwrap(), zones.join("UTC"));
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

    #[test]
    fn a_posix_zone_is_the_plain_zone() {
        assert_eq!(normalize_timezone("posix/Europe/Berlin"), "Europe/Berlin");
        assert_eq!(normalize_timezone("Europe/Berlin"), "Europe/Berlin");
        assert_eq!(normalize_timezone("right/UTC"), "right/UTC");
        assert_eq!(
            zone_name(&Path::new(ZONEINFO).join("Europe/Berlin")),
            "Europe/Berlin"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hosts_is_replaced_with_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let hosts = dir.path().join("hosts");
        std::fs::write(&hosts, "127.0.0.1\tlocalhost\n").unwrap();
        std::fs::set_permissions(&hosts, std::fs::Permissions::from_mode(0o640)).unwrap();
        replace_hosts(&hosts, "127.0.0.1\tlocalhost\n127.0.1.1\telm\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&hosts).unwrap(),
            "127.0.0.1\tlocalhost\n127.0.1.1\telm\n"
        );
        assert_eq!(
            std::fs::metadata(&hosts).unwrap().permissions().mode() & 0o777,
            0o640
        );
        // nothing is left next to it
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linked_hosts_is_not_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real-hosts");
        std::fs::write(&target, "127.0.0.1\tlocalhost\n").unwrap();
        let hosts = dir.path().join("hosts");
        std::os::unix::fs::symlink(&target, &hosts).unwrap();
        let err = replace_hosts(&hosts, "127.0.1.1\telm\n").unwrap_err();
        assert!(format!("{err}").contains("is a link"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "127.0.0.1\tlocalhost\n"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_replaced_hosts_keeps_its_extended_attributes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        std::fs::write(&path, "127.0.0.1 localhost\n").unwrap();
        // a user attribute stands in for an SELinux label or ACL, which need root
        if xattr::set(&path, "user.mise-test", b"label").is_err() {
            eprintln!("skipped: no user extended attributes on this file system");
            return;
        }
        let metadata = std::fs::symlink_metadata(&path).unwrap();
        assert!(replace_by_rename(&path, Some(&metadata), "127.0.1.1 web-1\n").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "127.0.1.1 web-1\n");
        assert_eq!(
            xattr::get(&path, "user.mise-test").unwrap().as_deref(),
            Some(&b"label"[..])
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_earlier_backup_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let hosts = dir.path().join("hosts");
        std::fs::write(dir.path().join("hosts.mise-bak"), "original\n").unwrap();
        let backup = keep_backup(&hosts, b"current\n").unwrap();
        assert_eq!(backup, dir.path().join("hosts.mise-bak.1"));
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &std::fs::metadata(&backup).unwrap().permissions()
            ) & 0o777,
            0o600
        );
        assert_eq!(std::fs::read_to_string(backup).unwrap(), "current\n");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("hosts.mise-bak")).unwrap(),
            "original\n"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hosts_in_a_read_only_directory_is_written_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let etc = dir.path().join("etc");
        std::fs::create_dir(&etc).unwrap();
        let hosts = etc.join("hosts");
        std::fs::write(&hosts, "127.0.0.1\tlocalhost\n").unwrap();
        std::fs::set_permissions(&etc, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = replace_hosts(&hosts, "127.0.1.1\telm\n");
        std::fs::set_permissions(&etc, std::fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();
        assert_eq!(std::fs::read_to_string(&hosts).unwrap(), "127.0.1.1\telm\n");
        assert_eq!(std::fs::read_dir(&etc).unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_hosts_link_to_nothing_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let hosts = dir.path().join("hosts");
        std::os::unix::fs::symlink(dir.path().join("missing"), &hosts).unwrap();
        assert!(replace_hosts(&hosts, "127.0.1.1\telm\n").is_err());
        assert!(!dir.path().join("missing").exists());
    }
}
