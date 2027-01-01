use std::collections::HashMap;
use std::process::Stdio;

use async_trait::async_trait;
use jdx_err::bail;

use super::{InstallOpts, PackageRequest, PackageState, PackageStatus, SystemPackageManager};
use crate::options::ManagerPackageOptions;
use crate::updates::{self, PackageUpdate};
use jdx_err::Result;
use mise_ui::sudo;
use mise_util::errors::ProcessError;

/// openSUSE and SUSE Linux Enterprise packages via zypper.
pub(crate) struct ZypperManager;

/// Build package operands, allowing downgrades only when a pin is requested.
fn package_args(command: &str, pkgs: &[PackageRequest]) -> Vec<String> {
    let mut args = vec!["--non-interactive".to_string(), command.to_string()];
    if command == "install" && pkgs.iter().any(|pkg| pkg.version.is_some()) {
        // An explicit pin may require a downgrade, but never a forced reinstall.
        args.push("--oldpackage".to_string());
    }
    args.push("--".to_string());
    args.extend(pkgs.iter().map(|pkg| match &pkg.version {
        Some(version) if command != "remove" => format!("{}={version}", pkg.name),
        _ => pkg.name.clone(),
    }));
    args
}

/// Run through sudo, retrying package-manager restarts at most twice.
fn run(args: &[String], opts: &InstallOpts) -> Result<()> {
    if opts.dry_run {
        miseprintln!("{}", sudo::argv("zypper", args).join(" "));
        return Ok(());
    }
    let mut retries = 0;
    loop {
        match sudo::run("zypper", args, &[]) {
            Err(err) => {
                // These are successful transactions with an informational status.
                // Do not swallow missing packages (104), skipped repositories (106),
                // or failed RPM scripts (107).
                match err.downcast_ref::<ProcessError>() {
                    Some(ProcessError::ScriptFailed(_, Some(status), _)) => match status.code() {
                        Some(102) => warn!("zypper: a system reboot is required"),
                        Some(103) if retries < 2 => {
                            retries += 1;
                            warn!(
                                "zypper: package manager restart required; retrying command ({retries}/2)"
                            );
                            continue;
                        }
                        _ => return Err(err),
                    },
                    _ => return Err(err),
                }
                return Ok(());
            }
            result => return result,
        }
    }
}

/// Refresh enabled repositories using the same error and retry policy.
fn refresh(opts: &InstallOpts) -> Result<()> {
    run(
        &["--non-interactive".to_string(), "refresh".to_string()],
        opts,
    )
}

/// Reconcile RPM version-release records without ordering opaque versions.
fn parse_rpm_query(output: &str, requests: &[PackageRequest]) -> Vec<PackageStatus> {
    // RPM can report multiple installed versions of a package (e.g. kernels).
    // Any matching version satisfies a pin, independently of output order.
    let mut installed: HashMap<&str, Vec<&str>> = HashMap::new();
    for line in output.lines() {
        if let Some((name, version)) = line.split_once('\t') {
            installed.entry(name).or_default().push(version);
        }
    }
    requests
        .iter()
        .map(|request| {
            let state = match installed.get(request.name.as_str()) {
                Some(versions) => {
                    let matching = versions.iter().find(|version| {
                        request.version.as_ref().is_none_or(|requested| {
                            **version == requested
                                || version
                                    .rsplit_once('-')
                                    .is_some_and(|(version, _)| version == requested)
                        })
                    });
                    match matching {
                        Some(version) => PackageState::Installed {
                            version: version.to_string(),
                        },
                        None => PackageState::VersionMismatch {
                            installed: versions[0].to_string(),
                        },
                    }
                }
                None => PackageState::Missing,
            };
            PackageStatus {
                request: request.clone(),
                state,
                display_name: None,
            }
        })
        .collect()
}

/// The rows of a zypper table as `(name, value of column)`. zypper separates
/// columns with `|` and draws a line of dashes under the header.
fn table_rows<'a>(output: &'a str, column: &str) -> Vec<(&'a str, &'a str)> {
    let mut rows = output
        .lines()
        .map(|line| line.split('|').map(str::trim).collect::<Vec<_>>())
        .skip_while(|columns| !columns.contains(&column));
    let header = rows.next().unwrap_or_default();
    let index = |wanted: &str| header.iter().position(|title| *title == wanted);
    let (Some(name), Some(value)) = (index("Name"), index(column)) else {
        return vec![];
    };
    rows.filter_map(|columns| Some((*columns.get(name)?, *columns.get(value)?)))
        .collect()
}

/// The installed edition of a pinned package and the repositories' editions
/// that its pin allows, from `zypper search --details`. Unlike rpm's answer,
/// these have the epoch, which comes first when versions are compared.
fn pinned_editions<'a>(
    search: &'a str,
    status: &'a PackageStatus,
) -> Option<(&'a str, Vec<&'a str>)> {
    let pin = status.request.version.as_deref()?;
    let installed = status.state.installed_version()?;
    let without_epoch = |edition: &'a str| {
        let split = edition.split_once(':');
        split.map_or(edition, |(_epoch, edition)| edition)
    };
    let column = |title| table_rows(search, title).into_iter();
    let rows = column("S")
        .zip(column("Version"))
        .zip(column("Arch"))
        .zip(column("Repository"))
        .map(|((((name, state), (_, edition)), (_, arch)), (_, repo))| {
            (name, state, edition, arch, repo)
        })
        .filter(|(name, ..)| *name == status.request.name)
        .collect::<Vec<_>>();
    let current = rows
        .iter()
        .find(|row| row.1.starts_with('i') && without_epoch(row.2) == installed);
    let (edition, arch) = current.map_or((installed, None), |row| (row.2, Some(row.3)));
    let allowed = rows
        .iter()
        .filter(|row| row.4 != "(System Packages)")
        .filter(|row| arch.is_none_or(|arch| [arch, "noarch"].contains(&row.3) || arch == "noarch"))
        .map(|row| row.2)
        .filter(|edition| {
            // a pin can leave out the epoch, the release or both
            [*edition, without_epoch(edition)].iter().any(|edition| {
                let version = edition.rsplit_once('-').map(|(version, _)| version);
                *edition == pin || version == Some(pin)
            })
        })
        .collect();
    Some((edition, allowed))
}

/// Whether `edition` is newer than `than`, by libzypp's rules.
async fn edition_is_newer(edition: &str, than: &str) -> Result<bool> {
    // it says the answer with its exit status too, so that is no failure
    let args = ["--terse", "versioncmp", edition, than];
    let output = updates::query("zypper", &args).await?;
    match String::from_utf8_lossy(&output.stdout).trim() {
        "1" => Ok(true),
        "0" | "-1" => Ok(false),
        _ => Err(updates::query_error("zypper", &args, &output)),
    }
}

/// Match `zypper list-updates`, the same with `--all` and `zypper search
/// --details` to the installed packages. Only `--all` has updates that zypper
/// would not install. A package that no repository has is listed under
/// `(System Packages)`.
fn parse_updates(
    list_updates: &str,
    all_updates: &str,
    search: &str,
    installed: &[PackageStatus],
) -> Vec<PackageUpdate> {
    let updates = |output| {
        table_rows(output, "Available Version")
            .into_iter()
            .collect::<HashMap<_, _>>()
    };
    let (available, kept_back) = (updates(list_updates), updates(all_updates));
    let offered = table_rows(search, "Repository");
    installed
        .iter()
        .map(|status| {
            let name = status.request.name.as_str();
            if let Some(available) = available.get(name) {
                PackageUpdate::outdated(*available)
            } else if let Some(available) = kept_back.get(name) {
                let reason = "zypper keeps it back, such as for a lock or another vendor";
                PackageUpdate::held(reason, *available)
            } else if offered
                .iter()
                .any(|(package, repo)| *package == name && *repo != "(System Packages)")
            {
                PackageUpdate::current(status)
            } else {
                PackageUpdate::unknown("not in an enabled zypper repository")
            }
        })
        .collect()
}

#[async_trait(?Send)]
impl SystemPackageManager for ZypperManager {
    /// Registry key used in bootstrap package declarations.
    fn name(&self) -> &str {
        "zypper"
    }

    /// Both the transaction tool and local RPM query tool are required.
    fn is_available(&self) -> bool {
        cfg!(target_os = "linux")
            && mise_util::file::which("zypper").is_some()
            && mise_util::file::which("rpm").is_some()
    }

    /// Explain the missing platform or executable prerequisite.
    fn unavailable_reason(&self) -> String {
        if !cfg!(target_os = "linux") {
            "only available on linux".to_string()
        } else if mise_util::file::which("zypper").is_none() {
            "zypper not found".to_string()
        } else {
            "rpm not found".to_string()
        }
    }

    /// Inspect local state without privilege elevation or repository access.
    async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        if pkgs.is_empty() {
            return Ok(vec![]);
        }
        // Query the local database without refreshing repositories, taking the
        // zypp lock, or elevating. Missing names produce unformatted lines.
        let output = tokio::process::Command::new("rpm")
            .args(["-q", "--qf", "%{NAME}\\t%{VERSION}-%{RELEASE}\\n", "--"])
            .args(pkgs.iter().map(|pkg| &pkg.name))
            .env("LC_ALL", "C")
            .env("LANGUAGE", "C")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success()
            && (output.status.code().is_none()
                || stderr.lines().any(|line| {
                    !line.trim().is_empty()
                        && !line.contains("is not installed")
                        && !line.contains("no packages")
                }))
        {
            bail!("rpm -q failed ({}): {}", output.status, stderr.trim());
        }
        Ok(parse_rpm_query(
            &String::from_utf8_lossy(&output.stdout),
            pkgs,
        ))
    }

    /// Compare with the repository metadata on this machine: only root may
    /// refresh it. `list-updates` leaves out what `install` would not change,
    /// such as locked packages and those of another vendor.
    async fn updates(
        &self,
        installed: &[PackageStatus],
        _manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageUpdate>> {
        let query = ["--quiet", "--non-interactive", "--no-refresh"];
        let list = [&query[..], &["list-updates"]].concat();
        let list = updates::query_stdout("zypper", &list).await?;
        let all = [&query[..], &["list-updates", "--all"]].concat();
        let all = updates::query_stdout("zypper", &all).await?;
        let names = installed.iter().map(|status| status.request.name.as_str());
        let search = ["search", "--details", "--match-exact", "--type", "package"];
        let search = [&query[..], &search, &["--"], &names.collect::<Vec<_>>()].concat();
        let output = updates::query("zypper", &search).await?;
        // 104: nothing found
        if !output.status.success() && output.status.code() != Some(104) {
            return Err(updates::query_error("zypper", &search, &output));
        }
        let search = String::from_utf8_lossy(&output.stdout);
        let mut answers = parse_updates(&list, &all, &search, installed);
        for (status, answer) in installed.iter().zip(&mut answers) {
            let Some((mut newest, allowed)) = pinned_editions(&search, status) else {
                continue;
            };
            for edition in allowed {
                if edition != newest && edition_is_newer(edition, newest).await? {
                    newest = edition;
                    answer.pinned = Some(edition.to_string());
                }
            }
        }
        Ok(answers)
    }

    /// Install missing or mismatched requests, optionally refreshing first.
    async fn install(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        if pkgs.is_empty() {
            return Ok(());
        }
        if opts.update {
            refresh(opts)?;
        }
        run(&package_args("install", pkgs), opts)
    }

    /// Refresh and reconcile the installed requests selected by the driver.
    async fn upgrade(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        if pkgs.is_empty() {
            return Ok(());
        }
        refresh(opts)?;
        // The driver has already filtered to installed packages. `install`
        // updates them and also honors pins that require a downgrade.
        run(&package_args("install", pkgs), opts)
    }

    /// Enable declarative absent-state reconciliation.
    fn supports_remove(&self) -> bool {
        true
    }

    /// Remove installed requests without refreshing repository metadata.
    async fn remove(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        if pkgs.is_empty() {
            return Ok(());
        }
        run(&package_args("remove", pkgs), opts)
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
            desired: super::super::PackageDesiredState::Present,
        }
    }

    #[test]
    fn rpm_versions_and_missing_packages() {
        let requests = [
            req("git", None),
            req("missing", None),
            req("git-core", None),
            req("bash", Some("5.2.37-2.1")),
            req("bash", Some("5.2.37")),
            req("bash", Some("5.2")),
            req("bash", Some("5.2.37-1.1")),
            req("kernel-default", Some("6.12.1")),
            req("bash", Some("5.2.37-2")),
        ];
        let output = "git\t2.49.0-1.1\npackage missing is not installed\nbash\t5.2.37-2.1\nkernel-default\t6.12.1-1.1\nkernel-default\t6.13.0-1.1\n";
        let statuses = parse_rpm_query(output, &requests);
        for index in [0, 3, 4, 7] {
            assert!(statuses[index].state.is_installed());
        }
        for index in [1, 2] {
            assert_eq!(statuses[index].state, PackageState::Missing);
        }
        for index in [5, 6, 8] {
            assert_eq!(
                statuses[index].state,
                PackageState::VersionMismatch {
                    installed: "5.2.37-2.1".to_string(),
                }
            );
        }
    }

    #[test]
    fn updates_need_a_repository_that_offers_the_package() {
        use crate::updates::testing::installed;
        let packages = [
            installed("bash", "4.4-150400.25.22"),
            installed("glibc", "2.38-150600.14.46.1"),
            installed("local", "1.0-1"),
        ];
        let list = "Warning: Repository 'Main' metadata expired.\n\n\
             S  | Repository | Name | Current Version  | Available Version | Arch\n\
             ---+------------+------+------------------+-------------------+-------\n\
             v  | Updates    | bash | 4.4-150400.25.22 | 4.4-150400.27.6.1 | x86_64\n";
        let search = "S  | Name  | Type    | Version             | Arch   | Repository\n\
             ---+-------+---------+---------------------+--------+-----------\n\
             v  | bash  | package | 4.4-150400.27.6.1   | x86_64 | Updates\n\
             i+ | glibc | package | 2.38-150600.14.46.1 | x86_64 | Updates\n\
             i+ | local | package | 1.0-1               | x86_64 | (System Packages)\n";
        assert_eq!(
            parse_updates(list, list, search, &packages),
            [
                PackageUpdate::outdated("4.4-150400.27.6.1"),
                PackageUpdate::current(&packages[1]),
                PackageUpdate::unknown("not in an enabled zypper repository"),
            ]
        );
        let none = "No updates found.\n";
        assert_eq!(
            parse_updates(none, none, search, &packages)[..2],
            [
                PackageUpdate::current(&packages[0]),
                PackageUpdate::current(&packages[1]),
            ]
        );
        // a locked package is only in the list with everything
        let held = &parse_updates(none, list, search, &packages)[0];
        assert!(matches!(held.state, updates::UpdateState::Held(_)));
        assert_eq!(held.available.as_deref(), Some("4.4-150400.27.6.1"));
    }

    #[test]
    fn a_pin_chooses_from_the_repositories_of_its_architecture() {
        use crate::updates::testing::installed;
        let search = "S  | Name | Type    | Version | Arch   | Repository\n\
             ---+------+---------+---------+--------+-----------\n\
             v  | tool | package | 1:3.0-1 | x86_64 | Updates\n\
             v  | tool | package | 1:2.0-3 | i586   | Updates\n\
             v  | tool | package | 1:2.0-2 | x86_64 | Updates\n\
             v  | tool | package | 2.0-9   | x86_64 | Main\n\
             i+ | tool | package | 1:2.0-1 | x86_64 | (System Packages)\n";
        let mut status = installed("tool", "2.0-1");
        assert_eq!(pinned_editions(search, &status), None);
        status.request.version = Some("2.0".to_string());
        assert_eq!(
            pinned_editions(search, &status),
            Some(("1:2.0-1", vec!["1:2.0-2", "2.0-9"]))
        );
        for pin in ["2.0-2", "1:2.0-2", "1:2.0"] {
            status.request.version = Some(pin.to_string());
            assert_eq!(
                pinned_editions(search, &status),
                Some(("1:2.0-1", vec!["1:2.0-2"]))
            );
        }
    }
}
