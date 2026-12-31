//! macOS power settings for `[bootstrap.settings.macos.power]`: what
//! `pmset -a` sets, compared against what `pmset -g` reports so only the values
//! that differ are written, and not the ones this Mac has no hardware for.
//! Writing needs root, so apply goes through the
//! `bootstrap __apply-system-plan` helper.

use std::fmt;

use indexmap::IndexMap;
use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourcePlan};

/// One `pmset` setting and the value to give it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerSetting {
    pub name: String,
    pub value: i64,
}

impl fmt::Display for PowerSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.name, self.value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PowerState {
    /// Every power source has the declared value.
    Set,
    /// At least one power source has another value, shown per source.
    Differs { current: String },
    /// `pmset` does not list the setting.
    Unset,
    /// This Mac does not have the setting, so there is nothing to write.
    Unsupported,
}

#[derive(Clone, Debug)]
pub struct PowerStatus {
    pub setting: PowerSetting,
    pub state: PowerState,
}

impl PowerStatus {
    /// Whether apply writes the setting.
    pub fn needs_apply(&self) -> bool {
        matches!(self.state, PowerState::Differs { .. } | PowerState::Unset)
    }

    pub fn current(&self) -> String {
        match &self.state {
            PowerState::Set => self.setting.value.to_string(),
            PowerState::Differs { current } => current.clone(),
            PowerState::Unset => String::new(),
            PowerState::Unsupported => "not supported by this Mac".to_string(),
        }
    }

    pub fn state_str(&self) -> &'static str {
        match self.state {
            PowerState::Set => "set",
            PowerState::Differs { .. } => "differs",
            PowerState::Unset => "unset",
            PowerState::Unsupported => "unsupported",
        }
    }

    pub fn plan(&self) -> ResourcePlan {
        ResourcePlan::new(
            ResourceId::new("power", &self.setting.name),
            self.current(),
            self.setting.value.to_string(),
            match self.state {
                PowerState::Set | PowerState::Unsupported => ResourceAction::Noop,
                PowerState::Differs { .. } => ResourceAction::Update,
                PowerState::Unset => ResourceAction::Create,
            },
        )
    }
}

pub fn is_available() -> bool {
    cfg!(target_os = "macos")
}

pub fn unavailable_reason() -> String {
    "only available on macos".to_string()
}

/// The merged `[bootstrap.settings.macos.power]`: names union across the config
/// hierarchy, and a more local config sets a name's value. Independent
/// bootstrap roots (`[bootstrap].config_roots`) each merge on their own, and
/// two roots that set one name to different values are an error on macOS.
/// Elsewhere the settings are skipped, so the first root's value is kept.
pub fn requests_from_config(config: &Config) -> Result<Vec<PowerSetting>> {
    let mut merged: IndexMap<String, i64> = IndexMap::new();
    for config_files in config.bootstrap_config_maps() {
        let mut root = IndexMap::new();
        // config_files is ordered local -> global; reverse for global -> local
        for cf in config_files.values().rev() {
            if let Some(sys) = cf.bootstrap_config() {
                for (name, value) in sys.macos.power {
                    root.insert(name, value.as_pmset());
                }
            }
        }
        merge_root(&mut merged, root, is_available())?;
    }
    merged
        .into_iter()
        .map(|(name, value)| {
            validate_name(&name)?;
            Ok(PowerSetting { name, value })
        })
        .collect()
}

fn merge_root(
    merged: &mut IndexMap<String, i64>,
    root: IndexMap<String, i64>,
    strict: bool,
) -> Result<()> {
    for (name, value) in root {
        match merged.get(&name) {
            Some(existing) if strict && *existing != value => bail!(
                "[bootstrap.settings.macos.power]: bootstrap config roots set {name} to both {existing} and {value}"
            ),
            Some(_) => {}
            None => {
                merged.insert(name, value);
            }
        }
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name.starts_with(|c: char| c.is_ascii_alphabetic())
        || !name.chars().all(|c| c.is_ascii_alphanumeric())
    {
        bail!("[bootstrap.settings.macos.power]: invalid pmset setting name '{name}'");
    }
    Ok(())
}

/// The setting that turns sleep off altogether. `pmset -g custom` never lists
/// it; `pmset -g` shows it as `SleepDisabled`.
const DISABLE_SLEEP: &str = "disablesleep";

/// Settings that `pmset -g cap` and `pmset -g custom` both list on a Mac that
/// has them. Other names are valid without being in those lists, such as
/// `lowpowermode`, whose value `pmset -g custom` shows as `powermode`, so
/// their absence says nothing.
const LISTED_WHEN_SUPPORTED: &[&str] = &[
    "autorestart",
    "autorestartatconnect",
    "disksleep",
    "displaysleep",
    "hibernatemode",
    "lessbright",
    "powernap",
    "sleep",
    "standby",
    "tcpkeepalive",
    "ttyskeepawake",
    "womp",
];

/// What `pmset` reports, each command's output as it printed it.
#[derive(Default)]
struct Reports {
    /// `pmset -g custom`: the values per power source
    custom: String,
    /// `pmset -g`: the live values, read only for `disablesleep`
    live: String,
    /// `pmset -g cap`: what the current power source supports, or empty when
    /// it was not needed or could not be read
    capabilities: String,
}

/// Compare each setting with what `pmset` reports. Side-effect free.
pub fn status(settings: &[PowerSetting]) -> Result<Vec<PowerStatus>> {
    if settings.is_empty() {
        return Ok(vec![]);
    }
    let mut reports = Reports {
        custom: read_pmset(&["-g", "custom"])?,
        ..Default::default()
    };
    if settings.iter().any(|setting| setting.name == DISABLE_SLEEP) {
        reports.live = read_pmset(&["-g"])?;
    }
    let mut statuses = status_from_reports(settings, &reports);
    if statuses
        .iter()
        .any(|status| status.state == PowerState::Unset)
    {
        // without it, a setting that is not listed stays unset
        match read_pmset(&["-g", "cap"]) {
            Ok(output) => {
                reports.capabilities = output;
                statuses = status_from_reports(settings, &reports);
            }
            Err(err) => debug!("power: {err}"),
        }
    }
    Ok(statuses)
}

fn status_from_reports(settings: &[PowerSetting], reports: &Reports) -> Vec<PowerStatus> {
    let sources = parse_custom(&reports.custom);
    let capabilities = parse_capabilities(&reports.capabilities);
    settings
        .iter()
        .map(|setting| {
            if setting.name == DISABLE_SLEEP {
                let current = parse_sleep_disabled(&reports.live);
                return PowerStatus {
                    setting: setting.clone(),
                    state: if current == setting.value.to_string() {
                        PowerState::Set
                    } else {
                        PowerState::Differs {
                            current: current.to_string(),
                        }
                    },
                };
            }
            let values = sources
                .iter()
                .filter_map(|(source, values)| {
                    values.get(&setting.name).map(|value| (source, value))
                })
                .collect::<Vec<_>>();
            let expected = setting.value.to_string();
            let state = if values.is_empty() {
                // `pmset -g cap` covers only the power source in use, but a
                // setting that only another source has is listed for that
                // source by `pmset -g custom`
                if !capabilities.is_empty()
                    && !capabilities.contains(&setting.name.as_str())
                    && LISTED_WHEN_SUPPORTED.contains(&setting.name.as_str())
                {
                    PowerState::Unsupported
                } else {
                    PowerState::Unset
                }
            } else if values.iter().all(|(_, value)| **value == expected) {
                PowerState::Set
            } else if values.len() == 1 {
                PowerState::Differs {
                    current: values[0].1.clone(),
                }
            } else {
                PowerState::Differs {
                    current: values
                        .iter()
                        .map(|(source, value)| format!("{source}: {value}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                }
            };
            PowerStatus {
                setting: setting.clone(),
                state,
            }
        })
        .collect()
}

/// `pmset -g custom` output, by power source ("AC Power", "Battery Power",
/// ...) and setting name. A line's value is its second word, so a note
/// after it, such as "(sleep prevented by ...)", is dropped.
fn parse_custom(output: &str) -> Vec<(String, IndexMap<String, String>)> {
    let mut sources: Vec<(String, IndexMap<String, String>)> = vec![];
    for line in output.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            if let Some(source) = line.trim().strip_suffix(':') {
                sources.push((source.to_string(), IndexMap::new()));
            }
            continue;
        }
        let mut words = line.split_whitespace();
        if let (Some(name), Some(value), Some((_, values))) =
            (words.next(), words.next(), sources.last_mut())
        {
            values.insert(name.to_string(), value.to_string());
        }
    }
    sources
}

/// The setting names in `pmset -g cap` output: a line for the power source,
/// then one indented name per line.
fn parse_capabilities(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter(|line| line.starts_with(char::is_whitespace))
        .filter_map(|line| line.split_whitespace().next())
        .collect()
}

/// The `SleepDisabled` value in `pmset -g` output. The line is missing on a Mac
/// where sleep was never disabled.
fn parse_sleep_disabled(output: &str) -> &str {
    output
        .lines()
        .find_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("SleepDisabled"))
                .then(|| words.next())
                .flatten()
        })
        .unwrap_or("0")
}

/// The `pmset` arguments that set `settings` for every power source.
pub fn pmset_args(settings: &[PowerSetting]) -> Vec<String> {
    let mut args = vec!["-a".to_string()];
    for setting in settings {
        args.push(setting.name.clone());
        args.push(setting.value.to_string());
    }
    args
}

/// Apply the settings that are unset or differ, leaving out what this Mac does
/// not support. A dry run prints the command.
pub fn apply(settings: &[PowerSetting], dry_run: bool, yes: bool) -> Result<usize> {
    let statuses = status(settings)?;
    let already = statuses
        .iter()
        .filter(|status| status.state == PowerState::Set)
        .count();
    if already > 0 {
        info!("power: {already} setting(s) already set");
    }
    let unsupported = statuses
        .iter()
        .filter(|status| status.state == PowerState::Unsupported)
        .map(|status| status.setting.name.as_str())
        .collect::<Vec<_>>();
    if !unsupported.is_empty() {
        info!(
            "power: not supported by this Mac: {}",
            unsupported.join(", ")
        );
    }
    let targets = statuses
        .into_iter()
        .filter(PowerStatus::needs_apply)
        .map(|status| status.setting)
        .collect::<Vec<_>>();
    if targets.is_empty() {
        return Ok(0);
    }
    let command = format!("sudo pmset {}", shell_words::join(pmset_args(&targets)));
    if dry_run {
        miseprintln!("{command}");
        return Ok(targets.len());
    }
    if mise_ui::prompt::should_ask(yes)
        && !mise_ui::prompt::confirm(format!("power: run `{command}`?"))?.is_yes()
    {
        info!("power: skipped");
        return Ok(0);
    }
    crate::managed_files::PrivilegedPlan {
        actions: vec![crate::managed_files::PrivilegedAction::SetPower {
            settings: targets.clone(),
        }],
    }
    .run()?;
    info!(
        "power: set {}",
        targets
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(targets.len())
}

#[cfg(target_os = "macos")]
fn read_pmset(args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("/usr/bin/pmset")
        .args(args)
        .output()?;
    if !output.status.success() {
        bail!(
            "pmset {} failed with {}: {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn read_pmset(_args: &[&str]) -> Result<String> {
    Ok(String::new())
}

/// Run `pmset -a`. Runs in the privileged helper, as root.
#[cfg(target_os = "macos")]
pub(crate) fn set(settings: &[PowerSetting]) -> Result<()> {
    for setting in settings {
        validate_name(&setting.name)?;
    }
    let status = std::process::Command::new("/usr/bin/pmset")
        .args(pmset_args(settings))
        .status()?;
    if !status.success() {
        bail!("pmset failed with {status}");
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn set(_settings: &[PowerSetting]) -> Result<()> {
    bail!("power settings are only supported on macOS")
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUT: &str = "Battery Power:
 Sleep On Power Button 1
 standby              1
 womp                 0
 displaysleep         2
 sleep                1
AC Power:
 Sleep On Power Button 1
 standby              1
 womp                 1
 displaysleep         10
 sleep                0 (sleep prevented by powerd)
";

    /// A MacBook on battery, which has no `autorestart`.
    const LAPTOP_CUSTOM: &str = "Battery Power:
 Sleep On Power Button 1
 powermode            0
 standby              1
 hibernatemode        3
 powernap             1
 hibernatefile        /var/vm/sleepimage
 ttyskeepawake        1
 womp                 0
 displaysleep         2
 networkoversleep     0
 sleep                1
 lessbright           1
 tcpkeepalive         1
 disksleep            10
AC Power:
 Sleep On Power Button 1
 powermode            0
 standby              1
 hibernatemode        3
 powernap             1
 hibernatefile        /var/vm/sleepimage
 ttyskeepawake        1
 womp                 1
 displaysleep         10
 networkoversleep     0
 sleep                1
 tcpkeepalive         1
 disksleep            10
";

    const LAPTOP_CAP: &str = "Capabilities for Battery Power:
 displaysleep
 disksleep
 sleep
 womp
 lessbright
 standby
 powernap
 ttyskeepawake
 hibernatemode
 hibernatefile
 tcpkeepalive
 lowpowermode
";

    const LIVE: &str = "System-wide power settings:
 SleepDisabled\t\t1
Currently in use:
 standby              1
 Sleep On Power Button 1
 sleep                1 (sleep prevented by powerd, sharingd)
 womp                 1
";

    fn states(settings: &[PowerSetting], reports: &Reports) -> Vec<PowerState> {
        status_from_reports(settings, reports)
            .into_iter()
            .map(|status| status.state)
            .collect()
    }

    fn setting(name: &str, value: i64) -> PowerSetting {
        PowerSetting {
            name: name.into(),
            value,
        }
    }

    #[test]
    fn compares_every_power_source() {
        let settings = [
            setting("standby", 1),
            setting("womp", 1),
            setting("sleep", 0),
            setting("autorestart", 1),
        ];
        let reports = Reports {
            custom: OUTPUT.into(),
            ..Default::default()
        };
        assert_eq!(
            states(&settings, &reports),
            vec![
                PowerState::Set,
                PowerState::Differs {
                    current: "Battery Power: 0, AC Power: 1".into()
                },
                PowerState::Differs {
                    current: "Battery Power: 1, AC Power: 0".into()
                },
                PowerState::Unset,
            ]
        );
    }

    #[test]
    fn a_desktop_has_one_power_source() {
        let reports = Reports {
            custom: "AC Power:\n sleep 1\n womp 0\n".into(),
            ..Default::default()
        };
        assert_eq!(
            states(&[setting("sleep", 0)], &reports),
            [PowerState::Differs {
                current: "1".into()
            }]
        );
    }

    #[test]
    fn a_setting_this_mac_lacks_is_unsupported() {
        let settings = [
            setting("autorestart", 1),
            setting("autorestartatconnect", 1),
            // listed for the battery only
            setting("lessbright", 1),
            // supported, but `pmset -g custom` lists it as `powermode`
            setting("lowpowermode", 1),
            // in neither list, which says nothing about these names
            setting("highpowermode", 1),
            setting("acwake", 0),
        ];
        let mut reports = Reports {
            custom: LAPTOP_CUSTOM.into(),
            capabilities: LAPTOP_CAP.into(),
            ..Default::default()
        };
        assert_eq!(
            states(&settings, &reports),
            [
                PowerState::Unsupported,
                PowerState::Unsupported,
                PowerState::Set,
                PowerState::Unset,
                PowerState::Unset,
                PowerState::Unset,
            ]
        );
        let status = &status_from_reports(&settings, &reports)[0];
        assert!(!status.needs_apply());
        assert_eq!(status.plan().action, ResourceAction::Noop);
        // on AC power, only `pmset -g custom` still knows the battery's setting
        reports.capabilities = LAPTOP_CAP.replace(" lessbright\n", "");
        assert_eq!(
            states(&[setting("lessbright", 0)], &reports),
            [PowerState::Differs {
                current: "1".into()
            }]
        );
        // a Mac that lists it as supported but has no value yet gets it set
        reports.capabilities = format!("{LAPTOP_CAP} autorestart\n");
        assert_eq!(
            states(&[setting("autorestart", 1)], &reports),
            [PowerState::Unset]
        );
        // nothing is known without `pmset -g cap`
        reports.capabilities.clear();
        assert_eq!(
            states(&[setting("autorestart", 1)], &reports),
            [PowerState::Unset]
        );
    }

    #[test]
    fn disablesleep_is_read_from_the_live_settings() {
        let settings = [setting("disablesleep", 1), setting("disablesleep", 0)];
        let mut reports = Reports {
            custom: LAPTOP_CUSTOM.into(),
            live: LIVE.into(),
            capabilities: LAPTOP_CAP.into(),
        };
        assert_eq!(
            states(&settings, &reports),
            [
                PowerState::Set,
                PowerState::Differs {
                    current: "1".into()
                },
            ]
        );
        // never set: the line is missing, and sleep is not disabled
        reports.live = LIVE.replace(" SleepDisabled\t\t1\n", "");
        assert_eq!(
            states(&settings, &reports),
            [
                PowerState::Differs {
                    current: "0".into()
                },
                PowerState::Set,
            ]
        );
    }

    #[test]
    fn pmset_sets_every_source() {
        assert_eq!(
            pmset_args(&[setting("sleep", 0), setting("autorestart", 1)]),
            ["-a", "sleep", "0", "autorestart", "1"]
        );
    }

    #[test]
    fn config_roots_agree_or_conflict() {
        let mut merged = IndexMap::new();
        merge_root(&mut merged, IndexMap::from([("sleep".into(), 0)]), true).unwrap();
        merge_root(
            &mut merged,
            IndexMap::from([("sleep".into(), 0), ("womp".into(), 1)]),
            true,
        )
        .unwrap();
        assert_eq!(merged.len(), 2);
        let err = merge_root(&mut merged, IndexMap::from([("sleep".into(), 1)]), true).unwrap_err();
        assert!(err.to_string().contains("sleep to both 0 and 1"), "{err}");
        // off macOS the settings are skipped, so a conflict is not an error
        merge_root(&mut merged, IndexMap::from([("sleep".into(), 1)]), false).unwrap();
        assert_eq!(merged["sleep"], 0);
    }

    #[test]
    fn names_are_pmset_words() {
        assert!(validate_name("disksleep").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name("-a").is_err());
        assert!(validate_name("sleep 0").is_err());
    }
}
