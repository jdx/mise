//! Spotlight indexing for `[bootstrap.settings.macos.spotlight]`: whether
//! `mds` indexes the mounted volumes. mise reads `mdutil -as`, which works as
//! any user, and changes it with `mdutil -a -i on|off`, which needs root, so
//! apply goes through the `bootstrap __apply-system-plan` helper.

use eyre::{Result, bail};

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourcePlan};

/// How `mdutil -s` reports one volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VolumeIndexing {
    /// "Indexing enabled."
    Enabled,
    /// "Indexing disabled."
    Disabled,
    /// "Indexing and searching disabled.": a volume Spotlight cannot search,
    /// which `mdutil -a -i` does not change.
    Unsearchable,
    /// Anything else, such as "Error: unknown indexing state.". mdutil cannot
    /// say whether the volume is indexed, so it cannot be compared: status
    /// names it and apply warns about it.
    Unknown(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeStatus {
    pub volume: String,
    pub indexing: VolumeIndexing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpotlightState {
    /// Every volume that `mdutil -a -i` switches has the declared state.
    Set,
    /// These volumes have the other state.
    Differs { volumes: Vec<String> },
}

#[derive(Clone, Debug)]
pub struct SpotlightStatus {
    pub indexing: bool,
    pub state: SpotlightState,
    pub volumes: Vec<VolumeStatus>,
}

impl VolumeIndexing {
    /// How status shows this volume's state.
    pub fn describe(&self) -> String {
        match self {
            Self::Enabled => "on".to_string(),
            Self::Disabled => "off".to_string(),
            Self::Unsearchable => "unsearchable".to_string(),
            Self::Unknown(text) => format!("unknown ({text})"),
        }
    }
}

impl SpotlightStatus {
    /// The current state: the declared one when it holds, else the other one
    /// and the volumes that have it.
    pub fn current(&self) -> String {
        let mut current = match &self.state {
            SpotlightState::Set => on_off(self.indexing).to_string(),
            SpotlightState::Differs { volumes } => {
                format!("{} ({})", on_off(!self.indexing), volumes.join(", "))
            }
        };
        let unknown = self.unknown_volumes();
        if !unknown.is_empty() {
            current.push_str(&format!("; unknown: {}", unknown.join(", ")));
        }
        current
    }

    /// Volumes whose state mdutil could not report, so they are not compared.
    pub fn unknown_volumes(&self) -> Vec<String> {
        self.volumes
            .iter()
            .filter(|volume| matches!(volume.indexing, VolumeIndexing::Unknown(_)))
            .map(|volume| volume.volume.clone())
            .collect()
    }

    pub fn desired(&self) -> String {
        on_off(self.indexing).to_string()
    }

    pub fn state_str(&self) -> &'static str {
        match self.state {
            SpotlightState::Set => "set",
            SpotlightState::Differs { .. } => "differs",
        }
    }

    pub fn is_set(&self) -> bool {
        self.state == SpotlightState::Set
    }

    pub fn plan(&self) -> ResourcePlan {
        ResourcePlan::new(
            resource_id(),
            self.current(),
            self.desired(),
            match self.state {
                SpotlightState::Set => ResourceAction::Noop,
                SpotlightState::Differs { .. } => ResourceAction::Update,
            },
        )
    }
}

pub fn resource_id() -> ResourceId {
    ResourceId::new("spotlight", "indexing")
}

pub fn on_off(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

pub fn is_available() -> bool {
    cfg!(target_os = "macos")
}

pub fn unavailable_reason() -> String {
    "only available on macos".to_string()
}

/// The merged `[bootstrap.settings.macos.spotlight] indexing`. Within one
/// config hierarchy the most local config that sets it wins; independent
/// bootstrap roots selected with `[bootstrap] config_roots` must agree.
pub fn indexing_from_config(config: &Config) -> Result<Option<bool>> {
    merge_roots(root_values(config))
}

/// Whether any bootstrap root sets `indexing`, without checking that the
/// roots agree: off macOS the section is skipped, so a conflict does not
/// matter there.
pub fn is_declared(config: &Config) -> bool {
    root_values(config)
        .into_iter()
        .any(|indexing| indexing.is_some())
}

/// What each independent bootstrap root sets, its most local config winning.
fn root_values(config: &Config) -> Vec<Option<bool>> {
    config
        .bootstrap_config_maps()
        .iter()
        .map(|config_files| {
            // config_files is ordered local -> global
            config_files
                .values()
                .filter_map(|cf| cf.bootstrap_config())
                .find_map(|sys| sys.macos.spotlight.indexing)
        })
        .collect()
}

/// Combine what each independent root declares, failing when two disagree.
fn merge_roots(roots: impl IntoIterator<Item = Option<bool>>) -> Result<Option<bool>> {
    let mut merged = None;
    for indexing in roots.into_iter().flatten() {
        match merged {
            Some(other) if other != indexing => bail!(
                "[bootstrap.settings.macos.spotlight]: bootstrap config roots disagree on indexing \
                 (one sets {}, another {}); set it in one root only",
                on_off(other),
                on_off(indexing)
            ),
            _ => merged = Some(indexing),
        }
    }
    Ok(merged)
}

/// Compare `indexing` with `mdutil -as`. Side-effect free.
pub fn status(indexing: bool) -> Result<SpotlightStatus> {
    Ok(status_from_volumes(indexing, parse_status(&read_status()?)))
}

fn status_from_volumes(indexing: bool, volumes: Vec<VolumeStatus>) -> SpotlightStatus {
    let other = if indexing {
        VolumeIndexing::Disabled
    } else {
        VolumeIndexing::Enabled
    };
    let differing = volumes
        .iter()
        .filter(|volume| volume.indexing == other)
        .map(|volume| volume.volume.clone())
        .collect::<Vec<_>>();
    SpotlightStatus {
        indexing,
        state: if differing.is_empty() {
            SpotlightState::Set
        } else {
            SpotlightState::Differs { volumes: differing }
        },
        volumes,
    }
}

/// `mdutil -as` output: each volume's path on a line of its own ending in
/// `:`, followed by indented lines about it, the first of which is its state.
fn parse_status(output: &str) -> Vec<VolumeStatus> {
    let mut volumes: Vec<VolumeStatus> = vec![];
    let mut pending: Option<String> = None;
    for line in output.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            if let Some(volume) = line.trim_end().strip_suffix(':') {
                pending = Some(volume.to_string());
            }
            continue;
        }
        let Some(volume) = pending.take() else {
            continue;
        };
        let text = line.trim();
        let indexing = match text.trim_end_matches('.') {
            "Indexing enabled" => VolumeIndexing::Enabled,
            "Indexing disabled" => VolumeIndexing::Disabled,
            "Indexing and searching disabled" => VolumeIndexing::Unsearchable,
            _ => VolumeIndexing::Unknown(text.to_string()),
        };
        volumes.push(VolumeStatus { volume, indexing });
    }
    volumes
}

/// The `mdutil` arguments that turn indexing on or off for every volume.
pub fn mdutil_args(enabled: bool) -> [&'static str; 3] {
    ["-a", "-i", on_off(enabled)]
}

/// Switch indexing when it differs. A dry run prints the command. Returns
/// whether it changed, or would change in a dry run.
pub fn apply(indexing: bool, dry_run: bool, yes: bool) -> Result<bool> {
    let status = status(indexing)?;
    let unknown = status.unknown_volumes();
    if !unknown.is_empty() {
        warn!(
            "spotlight: mdutil cannot report whether {} is indexed, so mise cannot check or promise its state; run `mdutil -s <volume>` to see why",
            unknown.join(", ")
        );
    }
    if status.is_set() {
        info!("spotlight: indexing already {}", on_off(indexing));
        return Ok(false);
    }
    let command = format!("sudo mdutil {}", mdutil_args(indexing).join(" "));
    if dry_run {
        miseprintln!("{command}");
        return Ok(true);
    }
    if !yes
        && console::user_attended_stderr()
        && !mise_ui::prompt::confirm(format!("spotlight: run `{command}`?"))?.is_yes()
    {
        info!("spotlight: skipped");
        return Ok(false);
    }
    crate::managed_files::PrivilegedPlan {
        actions: vec![
            crate::managed_files::PrivilegedAction::SetSpotlightIndexing { enabled: indexing },
        ],
    }
    .apply()?;
    info!("spotlight: turned indexing {}", on_off(indexing));
    Ok(true)
}

#[cfg(target_os = "macos")]
fn read_status() -> Result<String> {
    let output = std::process::Command::new("/usr/bin/mdutil")
        .arg("-as")
        .output()?;
    if !output.status.success() {
        bail!(
            "mdutil -as failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn read_status() -> Result<String> {
    Ok(String::new())
}

/// Run `mdutil -a -i on|off`. Runs in the privileged helper, as root.
///
/// mdutil reports each volume it could not change, and a volume Spotlight
/// cannot index makes it exit non-zero even though the others changed. So a
/// failure counts only when `mdutil -as` afterwards still shows a volume in
/// the old state.
#[cfg(target_os = "macos")]
pub(crate) fn set(enabled: bool) -> Result<()> {
    let output = std::process::Command::new("/usr/bin/mdutil")
        .args(mdutil_args(enabled))
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    let status = status(enabled)?;
    if status.is_set() {
        return Ok(());
    }
    bail!(
        "mdutil {} failed with {}, and indexing is still {}: {}{}",
        mdutil_args(enabled).join(" "),
        output.status,
        status.current(),
        String::from_utf8_lossy(&output.stdout).trim(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn set(_enabled: bool) -> Result<()> {
    bail!("Spotlight indexing is only supported on macOS")
}

#[cfg(test)]
mod tests {
    use super::*;

    // mdutil ends "Indexing enabled. " with a space
    const ENABLED: &str = "/:\n\tIndexing enabled. \n\
                           /System/Volumes/Data:\n\tIndexing enabled. \n\
                           /System/Volumes/Preboot:\n\tIndexing enabled. \n\
                           /Users/me/Library/Developer/CoreDevice/DeviceFS:\n\
                           \tIndexing and searching disabled.\n";

    const DISABLED: &str = "/:
\tIndexing disabled.
/System/Volumes/Data:
\tIndexing disabled.
/Volumes/External:
\tError: unknown indexing state.
";

    #[test]
    fn parses_each_volume() {
        assert_eq!(
            parse_status(ENABLED),
            vec![
                VolumeStatus {
                    volume: "/".into(),
                    indexing: VolumeIndexing::Enabled,
                },
                VolumeStatus {
                    volume: "/System/Volumes/Data".into(),
                    indexing: VolumeIndexing::Enabled,
                },
                VolumeStatus {
                    volume: "/System/Volumes/Preboot".into(),
                    indexing: VolumeIndexing::Enabled,
                },
                VolumeStatus {
                    volume: "/Users/me/Library/Developer/CoreDevice/DeviceFS".into(),
                    indexing: VolumeIndexing::Unsearchable,
                },
            ]
        );
    }

    #[test]
    fn off_differs_while_a_volume_is_indexed() {
        let status = status_from_volumes(false, parse_status(ENABLED));
        assert_eq!(
            status.state,
            SpotlightState::Differs {
                volumes: vec![
                    "/".into(),
                    "/System/Volumes/Data".into(),
                    "/System/Volumes/Preboot".into(),
                ]
            }
        );
        assert_eq!(
            status.current(),
            "on (/, /System/Volumes/Data, /System/Volumes/Preboot)"
        );
        assert_eq!(status.plan().action, ResourceAction::Update);
    }

    #[test]
    fn volumes_mdutil_cannot_switch_are_ignored() {
        let status = status_from_volumes(false, parse_status(DISABLED));
        assert!(status.is_set());
        // an unknown state is not compared, but status names the volume
        assert_eq!(status.current(), "off; unknown: /Volumes/External");
        assert_eq!(status.unknown_volumes(), ["/Volumes/External"]);
        assert_eq!(status.plan().action, ResourceAction::Noop);
        // a volume that cannot be indexed does not keep `on` from holding
        let status = status_from_volumes(true, parse_status(ENABLED));
        assert!(status.is_set());
    }

    #[test]
    fn on_differs_while_a_volume_is_not_indexed() {
        let status = status_from_volumes(true, parse_status(DISABLED));
        assert_eq!(
            status.state,
            SpotlightState::Differs {
                volumes: vec!["/".into(), "/System/Volumes/Data".into()]
            }
        );
        assert_eq!(
            status.current(),
            "off (/, /System/Volumes/Data); unknown: /Volumes/External"
        );
    }

    #[test]
    fn no_volumes_is_set() {
        assert!(status_from_volumes(false, parse_status("")).is_set());
    }

    #[test]
    fn roots_must_agree() {
        assert_eq!(merge_roots([]).unwrap(), None);
        assert_eq!(merge_roots([None, Some(false)]).unwrap(), Some(false));
        assert_eq!(
            merge_roots([Some(false), None, Some(false)]).unwrap(),
            Some(false)
        );
        assert!(merge_roots([Some(false), Some(true)]).is_err());
    }

    #[test]
    fn mdutil_switches_every_volume() {
        assert_eq!(mdutil_args(false), ["-a", "-i", "off"]);
        assert_eq!(mdutil_args(true), ["-a", "-i", "on"]);
    }
}
