//! Optional parts of Windows that Windows itself installs, such as the OpenSSH server.

use std::path::PathBuf;
use std::process::Stdio;

use async_trait::async_trait;
use jdx_err::{Result, bail};

use crate::options::ManagerPackageOptions;
use crate::updates::PackageUpdate;

use super::{InstallOpts, PackageRequest, PackageState, PackageStatus, SystemPackageManager};

const NEEDS_ELEVATION: i32 = 740;
const REBOOT_REQUIRED: i32 = 3010;

/// Windows capabilities, also called optional features or features on demand.
pub(crate) struct WindowsCapabilityManager;

/// The name of a capability, checked.
///
/// Windows identifies one as `Name~PublicKeyToken~Architecture~Language~Version`, and also takes
/// the name alone when the three parts in the middle are empty.
pub fn validate_name(name: &str) -> Result<()> {
    let parts: Vec<_> = name.split('~').collect();
    let valid = name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'~'))
        && !parts[0].is_empty()
        && !name.starts_with('-')
        && matches!(parts.len(), 1 | 5);
    if !valid {
        bail!(
            "'{name}' is not the name of a Windows capability, such as OpenSSH.Server or Language.Basic~~~en-US~0.0.1.0"
        );
    }
    Ok(())
}

/// The version in `id` when it is the capability with this name.
///
/// A few have no version. For those only the full identity counts, since Windows also lists
/// packages in this form that are no capabilities.
fn version_if_named<'a>(id: &'a str, name: &str) -> Option<&'a str> {
    let (id_name, version) = id.rsplit_once('~')?;
    let matches = if name.contains('~') {
        id.eq_ignore_ascii_case(name)
    } else {
        !version.is_empty()
            && id_name
                .strip_suffix("~~~")
                .is_some_and(|id_name| id_name.eq_ignore_ascii_case(name))
    };
    matches.then_some(version)
}

fn package_state(request: &PackageRequest, installed: &[String]) -> PackageState {
    let versions: Vec<_> = installed
        .iter()
        .filter_map(|id| version_if_named(id, &request.name))
        .collect();
    let name = &request.name;
    let without_version = format!("{name}~~~~");
    match (&request.version, versions.as_slice()) {
        // Not missing, or `state = "absent"` would leave it there without a word.
        (_, [])
            if installed
                .iter()
                .any(|id| id.eq_ignore_ascii_case(&without_version)) =>
        {
            PackageState::Unresolved {
                reason: format!(
                    "Windows lists {name} without a version; write the full name that Get-WindowsCapability shows, such as {without_version}"
                ),
            }
        }
        (_, []) => PackageState::Missing,
        (Some(pin), [first, ..]) if !versions.contains(&pin.as_str()) => {
            PackageState::VersionMismatch {
                installed: first.to_string(),
            }
        }
        (Some(pin), _) => PackageState::Installed {
            version: pin.clone(),
        },
        (None, [first, ..]) => PackageState::Installed {
            version: first.to_string(),
        },
    }
}

/// A key in which Windows keeps the state of its own parts.
#[cfg(windows)]
fn open_servicing(key: &str) -> std::io::Result<winreg::RegKey> {
    use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY};

    winreg::RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(
        format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\{key}"),
        KEY_READ | KEY_WOW64_64KEY,
    )
}

/// Whether a change to the parts of Windows waits for a restart.
fn restart_pending() -> bool {
    #[cfg(windows)]
    return open_servicing("RebootPending").is_ok();
    #[cfg(not(windows))]
    false
}

/// The identities of the installed capabilities whose own name, without the other parts, is this.
///
/// DISM gives the state to administrators only, so this reads where Windows keeps it: a key per
/// name, with the packages that belong to the capability, and the state of each package.
#[cfg(windows)]
fn installed_ids(name: &str) -> Result<Vec<String>> {
    use jdx_err::WrapErr;
    use std::io::ErrorKind;

    // Waiting for a restart, installed, and permanently installed. A package that a newer one
    // replaced, or that is being removed, has a lower number.
    const INSTALLED: [u32; 3] = [0x60, 0x70, 0x80];

    let failed = || format!("failed to read the state of Windows capability '{name}'");
    let packages = match open_servicing(&format!(r"CapabilityIndex\{name}")) {
        Ok(packages) => packages,
        // Windows makes the key when it first installs the capability.
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error).wrap_err_with(failed),
    };
    let mut ids = vec![];
    for package in packages.enum_values() {
        let (package, _) = package.wrap_err_with(failed)?;
        let id: String = packages.get_value(&package).wrap_err_with(failed)?;
        let state = open_servicing(&format!(r"Packages\{package}"))
            .and_then(|package| package.get_value::<u32, _>("CurrentState"));
        match state {
            Ok(state) if INSTALLED.contains(&state) && !ids.contains(&id) => ids.push(id),
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).wrap_err_with(failed),
        }
    }
    Ok(ids)
}

#[cfg(not(windows))]
fn installed_ids(_name: &str) -> Result<Vec<String>> {
    Ok(vec![])
}

fn dism_args(command: &str, request: &PackageRequest) -> Vec<String> {
    vec![
        "/Online".to_string(),
        format!("/{command}"),
        format!("/CapabilityName:{}", request.name),
        "/NoRestart".to_string(),
    ]
}

/// The DISM of Windows, not one that comes earlier on PATH.
fn dism() -> PathBuf {
    let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(windows).join("System32").join("dism.exe")
}

async fn run_dism(command: &str, pkgs: &[PackageRequest], dry_run: bool) -> Result<()> {
    for pkg in pkgs {
        validate_name(&pkg.name)?;
        let args = dism_args(command, pkg);
        if dry_run {
            miseprintln!("dism {}", args.join(" "));
            continue;
        }
        debug!("$ dism {}", args.join(" "));
        let status = tokio::process::Command::new(dism())
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .await?;
        match status.code() {
            Some(0) => {}
            Some(REBOOT_REQUIRED) => {
                warn!("dism /{command} {} needs a restart to finish", pkg.name);
            }
            Some(NEEDS_ELEVATION) => bail!(
                "changing Windows capability {} needs administrator rights; run mise in an administrator terminal",
                pkg.name
            ),
            _ => {
                let hint = if restart_pending() {
                    "; earlier changes to Windows wait for a restart, which can cause this, so restart the computer and try again"
                } else {
                    ""
                };
                bail!("dism /{command} {} failed with {status}{hint}", pkg.name);
            }
        }
    }
    Ok(())
}

#[async_trait(?Send)]
impl SystemPackageManager for WindowsCapabilityManager {
    fn name(&self) -> &str {
        "windows-capability"
    }

    fn is_available(&self) -> bool {
        cfg!(windows)
    }

    fn unavailable_reason(&self) -> String {
        "only available on windows".to_string()
    }

    /// The full identity holds the version.
    fn supports_version_pins(&self) -> bool {
        false
    }

    /// Windows ignores case, and takes the name alone for an identity without other parts.
    fn package_identity(&self, name: &str) -> Option<String> {
        let name = name.to_ascii_lowercase();
        Some(match name.split_once("~~~~") {
            Some((short, _)) => short.to_string(),
            None => name,
        })
    }

    async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        pkgs.iter()
            .map(|pkg| {
                let name = pkg.name.split('~').next().unwrap_or_default();
                Ok(PackageStatus {
                    request: pkg.clone(),
                    state: package_state(pkg, &installed_ids(name)?),
                    display_name: None,
                })
            })
            .collect()
    }

    async fn install(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        run_dism("Add-Capability", pkgs, opts.dry_run).await
    }

    async fn updates(
        &self,
        installed: &[PackageStatus],
        _manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageUpdate>> {
        let unknown = PackageUpdate::unknown("Windows Update keeps it up to date");
        Ok(vec![unknown; installed.len()])
    }

    /// Windows Update keeps installed capabilities up to date.
    async fn upgrade(&self, _pkgs: &[PackageRequest], _opts: &InstallOpts) -> Result<()> {
        Ok(())
    }

    fn supports_remove(&self) -> bool {
        true
    }

    async fn remove(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        run_dism("Remove-Capability", pkgs, opts.dry_run).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(name: &str, version: Option<&str>) -> PackageRequest {
        PackageRequest {
            name: name.to_string(),
            version: version.map(str::to_string),
            tap_url: None,
            desired: crate::PackageDesiredState::Present,
        }
    }

    #[test]
    fn checks_names() {
        for name in [
            "OpenSSH.Server",
            "OpenSSH.Server~~~~0.0.1.0",
            "Language.Basic~~~nl-NL~0.0.1.0",
            "AzureArcSetup~~~~",
        ] {
            assert!(validate_name(name).is_ok(), "{name}");
        }
        for name in [
            "",
            "~~~~0.0.1.0",
            "Language.Basic~~~nl-NL",
            "OpenSSH Server",
            "OpenSSH.Server /Quiet",
            "..\\Packages",
        ] {
            assert!(validate_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn finds_the_installed_version() {
        let installed = [
            "OpenSSH.Server~~~~0.0.1.0",
            "Language.Basic~~~en-US~0.0.1.0",
            "App.StepsRecorder~~~en-US~0.0.1.0",
            "Windows.TFTP.Client~~~~",
        ]
        .map(str::to_string);
        let state = |name: &str, pin: Option<&str>| package_state(&req(name, pin), &installed);
        let found = PackageState::Installed {
            version: "0.0.1.0".to_string(),
        };
        assert_eq!(state("openssh.server", None), found);
        assert_eq!(state("OpenSSH.Server~~~~0.0.1.0", None), found);
        assert_eq!(state("OpenSSH.Server", Some("0.0.1.0")), found);
        assert_eq!(
            state("OpenSSH.Server", Some("0.0.2.0")),
            PackageState::VersionMismatch {
                installed: "0.0.1.0".to_string()
            }
        );
        assert_eq!(
            state("Windows.TFTP.Client~~~~", None),
            PackageState::Installed {
                version: String::new()
            }
        );
        assert_eq!(state("language.basic~~~EN-us~0.0.1.0", None), found);
        for missing in [
            "OpenSSH.Client",
            "OpenSSH.Server~~~~0.0.2.0",
            "Language.Basic~~~nl-NL~0.0.1.0",
            // Only the part for one language is there.
            "App.StepsRecorder",
        ] {
            assert_eq!(state(missing, None), PackageState::Missing, "{missing}");
        }
        assert!(matches!(
            state("windows.tftp.client", None),
            PackageState::Unresolved { .. }
        ));
    }

    #[test]
    fn folds_the_spellings_of_one_capability() {
        let identity = |name: &str| WindowsCapabilityManager.package_identity(name).unwrap();
        assert_eq!(identity("OpenSSH.Server~~~~0.0.1.0"), "openssh.server");
        assert_eq!(identity("OpenSSH.Server"), "openssh.server");
        assert_ne!(
            identity("Language.Basic~~~nl-NL~0.0.1.0"),
            identity("Language.Basic~~~en-US~0.0.1.0")
        );
    }

    #[test]
    fn never_restarts_the_computer() {
        assert_eq!(
            dism_args("Add-Capability", &req("OpenSSH.Server", None)),
            [
                "/Online",
                "/Add-Capability",
                "/CapabilityName:OpenSSH.Server",
                "/NoRestart"
            ]
        );
    }

    /// DISM knows better, but answers administrators only.
    #[cfg(windows)]
    #[test]
    fn agrees_with_dism() {
        let output = std::process::Command::new(dism())
            .args(["/Online", "/English", "/Get-Capabilities", "/Format:List"])
            .output()
            .unwrap();
        if output.status.code() == Some(NEEDS_ELEVATION) {
            return;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut checked = 0;
        let mut id = None;
        for line in text.lines() {
            let Some((key, value)) = line.split_once(" : ") else {
                continue;
            };
            match (key.trim(), id) {
                ("Capability Identity", _) => id = Some(value.trim()),
                ("State", Some(full)) => {
                    let name = full.split('~').next().unwrap();
                    let state = package_state(&req(full, None), &installed_ids(name).unwrap());
                    let installed = matches!(value.trim(), "Installed" | "Install Pending");
                    assert_eq!(state != PackageState::Missing, installed, "{line} {full}");
                    checked += 1;
                }
                _ => {}
            }
        }
        assert!(checked > 0, "{text}");
    }
}
