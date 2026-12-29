use std::collections::{HashMap, HashSet};
use std::process::Stdio;

use async_trait::async_trait;
use jdx_err::bail;

use super::{InstallOpts, PackageRequest, PackageState, PackageStatus, SystemPackageManager};
use jdx_err::Result;
use mise_util::cmd::CmdLineRunner;

struct ResolvedForeignPackage {
    status: PackageStatus,
    installed_name: Option<String>,
}

/// Arch User Repository packages via yay or paru.
pub(crate) struct AurManager {}

impl AurManager {
    pub(crate) fn new() -> Self {
        Self {}
    }

    fn helper(&self) -> Option<&'static str> {
        ["yay", "paru"]
            .into_iter()
            .find(|helper| mise_util::file::which(helper).is_some())
    }
}

fn install_args(
    pkgs: &[PackageRequest],
    opts: &InstallOpts,
    full_upgrade: bool,
    sudo_flags: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "-S".to_string(),
        "--aur".to_string(),
        "--noconfirm".to_string(),
    ];
    // With a full upgrade, `pacman -Syu` has already synced the databases.
    // yay passes `--refresh` on to the install of repository dependencies,
    // which would sync them again.
    if opts.update && !full_upgrade {
        args.push("--refresh".to_string());
    }
    // before `--`, which ends option parsing: what follows it is a package name
    if let Some(flags) = sudo_flags {
        args.extend(["--sudoflags".to_string(), flags.to_string()]);
    }
    args.push("--".to_string());
    args.extend(pkgs.iter().map(|pkg| pkg.name.clone()));
    args
}

fn parse_foreign_packages(
    output: &str,
    requests: &[PackageRequest],
) -> (HashMap<String, String>, Vec<ResolvedForeignPackage>) {
    let installed = output
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(name, version)| (name.to_string(), version.to_string()))
        .collect::<HashMap<_, _>>();
    let resolved = requests
        .iter()
        .map(|request| {
            let state = match installed.get(request.name.as_str()) {
                Some(version) => match &request.version {
                    Some(requested)
                        if version != requested
                            && !version.starts_with(&format!("{requested}-")) =>
                    {
                        PackageState::VersionMismatch {
                            installed: version.to_string(),
                        }
                    }
                    _ => PackageState::Installed {
                        version: version.to_string(),
                    },
                },
                None => PackageState::Missing,
            };
            ResolvedForeignPackage {
                installed_name: installed
                    .contains_key(request.name.as_str())
                    .then(|| request.name.clone()),
                status: PackageStatus {
                    request: request.clone(),
                    state,
                    display_name: None,
                },
            }
        })
        .collect();
    (installed, resolved)
}

fn apply_foreign_provider(
    package: &mut ResolvedForeignPackage,
    installed: &HashMap<String, String>,
    provider: String,
    state: PackageState,
) {
    if installed.contains_key(&provider) {
        package.installed_name = Some(provider);
        package.status.state = state;
    }
}

async fn resolve_foreign_packages(
    requests: &[PackageRequest],
) -> Result<Vec<ResolvedForeignPackage>> {
    let output = foreign_packages().await?;
    let (installed, mut resolved) = parse_foreign_packages(&output, requests);
    let foreign_names = installed.keys().cloned().collect::<HashSet<_>>();
    for package in resolved
        .iter_mut()
        .filter(|package| matches!(package.status.state, PackageState::Missing))
    {
        let Some((provider, state)) =
            super::pacman::resolve_installed_provider(&package.status.request, &foreign_names)
                .await?
        else {
            continue;
        };
        apply_foreign_provider(package, &installed, provider, state);
    }
    Ok(resolved)
}

async fn foreign_packages() -> Result<String> {
    Ok(query_foreign_packages().await?.0)
}

/// `pacman -Qm`, with what it printed to stderr. pacman succeeds when a sync
/// database is missing or broken, and only says so there.
pub(super) async fn query_foreign_packages() -> Result<(String, String)> {
    let args = ["-Qm"];
    debug!("$ pacman {}", args.join(" "));
    let output = tokio::process::Command::new("pacman")
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let no_foreign_packages =
        output.status.code() == Some(1) && stdout.trim().is_empty() && stderr.trim().is_empty();
    if !output.status.success() && !no_foreign_packages {
        bail!("pacman -Qm failed: {}", stderr.trim());
    }
    Ok((stdout.into_owned(), stderr.into_owned()))
}

#[async_trait(?Send)]
impl SystemPackageManager for AurManager {
    fn name(&self) -> &str {
        "aur"
    }

    fn is_available(&self) -> bool {
        cfg!(target_os = "linux")
            && mise_util::file::which("pacman").is_some()
            && self.helper().is_some()
    }

    fn unavailable_reason(&self) -> String {
        if !cfg!(target_os = "linux") {
            "only available on linux".to_string()
        } else if mise_util::file::which("pacman").is_none() {
            "pacman not found".to_string()
        } else {
            "neither yay nor paru found".to_string()
        }
    }

    async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        if pkgs.is_empty() {
            return Ok(vec![]);
        }
        Ok(resolve_foreign_packages(pkgs)
            .await?
            .into_iter()
            .map(|package| package.status)
            .collect())
    }

    fn supports_version_pins(&self) -> bool {
        false
    }

    async fn install(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        if let Some(pkg) = pkgs.iter().find(|pkg| pkg.version.is_some()) {
            bail!("AUR helpers cannot install a pinned version ('{pkg}')");
        }
        let helper = self
            .helper()
            .ok_or_else(|| jdx_err::err!(self.unavailable_reason()))?;
        super::pacman::check_upgrade_not_failed()?;
        let full_upgrade = super::pacman::full_upgrade_enabled();
        // Upgrade repository packages with pacman itself: a helper's `-Syu`
        // would also upgrade AUR packages that are not configured.
        let upgrade_first = full_upgrade && (opts.update || super::pacman::dbs_missing());
        let args = install_args(pkgs, opts, full_upgrade, mise_ui::sudo::helper_sudo_flags());
        let command = std::iter::once(helper.to_string())
            .chain(args.iter().cloned())
            .collect::<Vec<_>>();
        if opts.dry_run {
            if upgrade_first {
                super::pacman::full_upgrade(opts)?;
            }
            miseprintln!("{}", shell_words::join(command));
            return Ok(());
        }
        if mise_ui::sudo::is_root() {
            bail!("AUR packages cannot be built as root; run mise as a non-root user");
        }
        // the manual retry the check suggests must not carry the no-prompt sudo flags
        let manual = std::iter::once(helper.to_string())
            .chain(install_args(pkgs, opts, full_upgrade, None))
            .collect::<Vec<_>>();
        let mut manual = shell_words::join(&manual);
        if upgrade_first {
            manual = format!("sudo pacman -Syu && {manual}");
        }
        mise_ui::sudo::ensure_sudo_available(&manual)?;
        if upgrade_first {
            super::pacman::full_upgrade(opts)?;
        }
        let mut runner = CmdLineRunner::new(helper);
        for arg in &args {
            runner = runner.arg(arg);
        }
        runner.raw(true).execute()
    }

    fn upgrade_declined(&self) -> bool {
        super::pacman::upgrade_declined()
    }

    async fn upgrade(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        let pkgs = resolve_foreign_packages(pkgs)
            .await?
            .into_iter()
            .filter_map(|package| {
                package.installed_name.map(|name| PackageRequest {
                    name,
                    version: None,
                    tap_url: None,
                    desired: crate::PackageDesiredState::Present,
                })
            })
            .collect::<Vec<_>>();
        if pkgs.is_empty() {
            return Ok(());
        }
        self.install(
            &pkgs,
            &InstallOpts {
                dry_run: opts.dry_run,
                update: true,
                ask: opts.ask,
            },
        )
        .await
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
    fn test_install_args_force_aur_targets() {
        let pkgs = vec![
            req("google-chrome", None),
            req("visual-studio-code-bin", None),
        ];
        let args = install_args(&pkgs, &InstallOpts::default(), false, None);
        assert_eq!(
            args,
            vec![
                "-S",
                "--aur",
                "--noconfirm",
                "--",
                "google-chrome",
                "visual-studio-code-bin"
            ]
        );
    }

    #[test]
    fn test_install_args_put_sudo_flags_before_the_separator() {
        let pkgs = vec![req("google-chrome", None)];
        let args = install_args(&pkgs, &InstallOpts::default(), false, Some("-n"));
        assert_eq!(
            args,
            vec![
                "-S",
                "--aur",
                "--noconfirm",
                "--sudoflags",
                "-n",
                "--",
                "google-chrome"
            ]
        );
    }

    #[test]
    fn test_install_args_update_refreshes_metadata() {
        let pkgs = vec![req("google-chrome", None)];
        let args = install_args(
            &pkgs,
            &InstallOpts {
                dry_run: false,
                update: true,
                ask: false,
            },
            false,
            None,
        );
        assert_eq!(
            args,
            vec![
                "-S",
                "--aur",
                "--noconfirm",
                "--refresh",
                "--",
                "google-chrome"
            ]
        );
    }

    #[test]
    fn test_install_args_full_upgrade_neither_refreshes_nor_upgrades() {
        let pkgs = vec![req("google-chrome", None)];
        let opts = InstallOpts {
            update: true,
            ..Default::default()
        };
        let args = install_args(&pkgs, &opts, true, None);
        assert_eq!(args, ["-S", "--aur", "--noconfirm", "--", "google-chrome"]);
    }

    #[test]
    fn test_installed_state_only_uses_foreign_query_results() {
        let requests = vec![req("aur-package", None), req("native-name-collision", None)];
        // pacman -Qm omits packages available from a configured sync database,
        // even if a same-named native package is installed.
        let (_, statuses) = parse_foreign_packages("aur-package 1.2.3-1\n", &requests);
        assert_eq!(
            statuses[0].status.state,
            PackageState::Installed {
                version: "1.2.3-1".to_string()
            }
        );
        assert_eq!(statuses[1].status.state, PackageState::Missing);
    }

    #[test]
    fn test_provider_must_itself_be_foreign() {
        let request = req("virtual-capability", None);
        let (installed, mut statuses) =
            parse_foreign_packages("aur-provider 2.0-1\n", std::slice::from_ref(&request));
        apply_foreign_provider(
            &mut statuses[0],
            &installed,
            "native-provider".to_string(),
            PackageState::Installed {
                version: "1.0-1".to_string(),
            },
        );
        assert_eq!(statuses[0].status.state, PackageState::Missing);

        apply_foreign_provider(
            &mut statuses[0],
            &installed,
            "aur-provider".to_string(),
            PackageState::Installed {
                version: "2.0-1".to_string(),
            },
        );
        assert_eq!(statuses[0].installed_name.as_deref(), Some("aur-provider"));
        assert_eq!(
            statuses[0].status.state,
            PackageState::Installed {
                version: "2.0-1".to_string()
            }
        );
    }
}
