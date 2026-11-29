//! macOS power settings for `[bootstrap.settings.macos.power]`: what
//! `pmset -a` sets, compared against `pmset -g custom` so only the values that
//! differ are written. Writing needs root, so apply goes through the
//! `bootstrap __apply-system-plan` helper.

use std::fmt;

use eyre::{Result, bail};
use indexmap::IndexMap;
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
    /// `pmset -g custom` does not list the setting.
    Unset,
}

#[derive(Clone, Debug)]
pub struct PowerStatus {
    pub setting: PowerSetting,
    pub state: PowerState,
}

impl PowerStatus {
    pub fn current(&self) -> String {
        match &self.state {
            PowerState::Set => self.setting.value.to_string(),
            PowerState::Differs { current } => current.clone(),
            PowerState::Unset => String::new(),
        }
    }

    pub fn state_str(&self) -> &'static str {
        match self.state {
            PowerState::Set => "set",
            PowerState::Differs { .. } => "differs",
            PowerState::Unset => "unset",
        }
    }

    pub fn plan(&self) -> ResourcePlan {
        ResourcePlan::new(
            ResourceId::new("power", &self.setting.name),
            self.current(),
            self.setting.value.to_string(),
            match self.state {
                PowerState::Set => ResourceAction::Noop,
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

/// Compare each setting with `pmset -g custom`. Side-effect free.
pub fn status(settings: &[PowerSetting]) -> Result<Vec<PowerStatus>> {
    if settings.is_empty() {
        return Ok(vec![]);
    }
    let output = read_custom()?;
    Ok(status_from_output(settings, &output))
}

fn status_from_output(settings: &[PowerSetting], output: &str) -> Vec<PowerStatus> {
    let sources = parse_custom(output);
    settings
        .iter()
        .map(|setting| {
            let values = sources
                .iter()
                .filter_map(|(source, values)| {
                    values.get(&setting.name).map(|value| (source, value))
                })
                .collect::<Vec<_>>();
            let expected = setting.value.to_string();
            let state = if values.is_empty() {
                PowerState::Unset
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

/// The `pmset` arguments that set `settings` for every power source.
pub fn pmset_args(settings: &[PowerSetting]) -> Vec<String> {
    let mut args = vec!["-a".to_string()];
    for setting in settings {
        args.push(setting.name.clone());
        args.push(setting.value.to_string());
    }
    args
}

/// Apply the settings that are unset or differ. A dry run prints the command.
pub fn apply(settings: &[PowerSetting], dry_run: bool, yes: bool) -> Result<usize> {
    let targets = status(settings)?
        .into_iter()
        .filter(|status| status.state != PowerState::Set)
        .map(|status| status.setting)
        .collect::<Vec<_>>();
    let already = settings.len() - targets.len();
    if already > 0 {
        info!("power: {already} setting(s) already set");
    }
    if targets.is_empty() {
        return Ok(0);
    }
    let command = format!("sudo pmset {}", shell_words::join(pmset_args(&targets)));
    if dry_run {
        miseprintln!("{command}");
        return Ok(targets.len());
    }
    if !yes
        && console::user_attended_stderr()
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
    .apply()?;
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
fn read_custom() -> Result<String> {
    let output = std::process::Command::new("/usr/bin/pmset")
        .args(["-g", "custom"])
        .output()?;
    if !output.status.success() {
        bail!(
            "pmset -g custom failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn read_custom() -> Result<String> {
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

    fn setting(name: &str, value: i64) -> PowerSetting {
        PowerSetting {
            name: name.into(),
            value,
        }
    }

    #[test]
    fn compares_every_power_source() {
        let statuses = status_from_output(
            &[
                setting("standby", 1),
                setting("womp", 1),
                setting("sleep", 0),
                setting("autorestart", 1),
            ],
            OUTPUT,
        );
        let states = statuses
            .iter()
            .map(|status| status.state.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            states,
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
        let output = "AC Power:\n sleep 1\n womp 0\n";
        let statuses = status_from_output(&[setting("sleep", 0)], output);
        assert_eq!(
            statuses[0].state,
            PowerState::Differs {
                current: "1".into()
            }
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
