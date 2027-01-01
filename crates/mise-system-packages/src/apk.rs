use std::collections::HashMap;
use std::process::Stdio;

use async_trait::async_trait;
use jdx_err::bail;

use super::{InstallOpts, PackageRequest, PackageState, PackageStatus, SystemPackageManager};
use crate::options::ManagerPackageOptions;
use crate::updates::{self, PackageUpdate};
use jdx_err::Result;
use mise_ui::sudo;

/// Alpine Linux via apk
#[derive(Default)]
pub struct ApkManager {}

impl ApkManager {
    pub fn new() -> Self {
        Self::default()
    }
}

fn parse_apk_info(output: &str, requests: &[PackageRequest]) -> Vec<PackageStatus> {
    requests
        .iter()
        .map(|req| {
            let prefix = format!("{}-", req.name);
            let version = output.lines().find_map(|line| {
                line.strip_prefix(&prefix)
                    .filter(|version| version.starts_with(|c: char| c.is_ascii_digit()))
                    .map(str::to_string)
            });
            let state = match version {
                Some(installed) => match &req.version {
                    Some(requested) if requested != &installed => {
                        PackageState::VersionMismatch { installed }
                    }
                    _ => PackageState::Installed { version: installed },
                },
                None => PackageState::Missing,
            };
            PackageStatus {
                request: req.clone(),
                state,
                display_name: None,
            }
        })
        .collect()
}

fn apk_name(req: &PackageRequest) -> String {
    match &req.version {
        Some(version) => format!("{}={version}", req.name),
        None => req.name.clone(),
    }
}

/// The versions that a repository has, by package, from `apk policy`.
fn repository_versions(policy: &str) -> HashMap<&str, Vec<&str>> {
    let mut offered: HashMap<&str, Vec<&str>> = HashMap::new();
    let (mut package, mut version) = ("", "");
    for line in policy.lines() {
        if let Some(name) = line.strip_suffix(" policy:") {
            package = name;
        } else if !line.starts_with("    ") {
            version = line.trim().trim_end_matches(':');
        } else if !line.trim().ends_with("apk/db/installed") {
            offered.entry(package).or_default().push(version);
        }
    }
    offered
}

async fn version_is_newer(version: &str, than: &str) -> Result<bool> {
    let order = updates::query_stdout("apk", &["version", "-t", version, than]).await?;
    match order.trim() {
        ">" => Ok(true),
        "<" | "=" => Ok(false),
        _ => bail!("apk could not compare {version} with {than}"),
    }
}

/// Match `apk version -v` and `apk policy` to the installed packages.
///
/// ```text
/// Installed:                                Available:
/// musl-1.2.5-r24                          < 1.2.5-r25
/// ```
///
/// `apk version` counts the installed package as an offer, so without an index
/// it says `=`. Only a repository listed by `apk policy` makes that an answer.
fn parse_apk_updates(
    versions: &str,
    policy: &str,
    installed: &[PackageStatus],
) -> Vec<PackageUpdate> {
    let offered = repository_versions(policy);
    installed
        .iter()
        .map(|status| {
            let name = status.request.name.as_str();
            let prefix = format!("{name}-");
            let row = versions.lines().find_map(|line| {
                let mut columns = line.split_whitespace();
                let installed = columns.next()?.strip_prefix(&prefix)?;
                installed
                    .starts_with(|c: char| c.is_ascii_digit())
                    .then_some((columns.next()?, columns.next()?))
            });
            match row {
                Some(("<", available)) => PackageUpdate::outdated(available),
                Some(("=" | ">", available)) if offered.contains_key(name) => {
                    PackageUpdate::new(updates::UpdateState::Current, available)
                }
                _ => PackageUpdate::unknown("not in the apk index on this machine"),
            }
        })
        .collect()
}

#[async_trait(?Send)]
impl SystemPackageManager for ApkManager {
    fn name(&self) -> &str {
        "apk"
    }

    fn is_available(&self) -> bool {
        cfg!(target_os = "linux") && mise_util::file::which("apk").is_some()
    }

    fn unavailable_reason(&self) -> String {
        if cfg!(target_os = "linux") {
            "apk not found".to_string()
        } else {
            "only available on linux".to_string()
        }
    }

    async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        if pkgs.is_empty() {
            return Ok(vec![]);
        }
        let mut args = vec!["info".to_string(), "-e".to_string(), "-v".to_string()];
        args.extend(pkgs.iter().map(|p| p.name.clone()));
        debug!("$ apk {}", args.join(" "));
        let output = tokio::process::Command::new("apk")
            .args(&args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;
        // apk info exits nonzero when any named package is not installed, but
        // still prints installed package versions. Treat unexpected stderr as
        // real apk failure instead of silently reporting everything missing.
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success()
            && !stderr.is_empty()
            && !stderr
                .lines()
                .all(|l| l.trim().is_empty() || l.contains("not found"))
        {
            bail!("apk info failed: {}", stderr.trim());
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(parse_apk_info(&stdout, pkgs))
    }

    async fn updates(
        &self,
        installed: &[PackageStatus],
        _manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageUpdate>> {
        let names = installed.iter().map(|s| s.request.name.as_str());
        let versions = ["version", "-v"].into_iter().chain(names.clone());
        let policy = std::iter::once("policy").chain(names);
        let versions = updates::query_stdout("apk", &versions.collect::<Vec<_>>()).await?;
        let policy = updates::query_stdout("apk", &policy.collect::<Vec<_>>()).await?;
        let mut answers = parse_apk_updates(&versions, &policy, installed);
        let offered = repository_versions(&policy);
        for (status, answer) in installed.iter().zip(&mut answers) {
            let installed = status.state.installed_version();
            if let (Some(pin), Some(installed)) = (&status.request.version, installed)
                && pin != installed
                && offered
                    .get(status.request.name.as_str())
                    .is_some_and(|versions| versions.contains(&pin.as_str()))
                && version_is_newer(pin, installed).await?
            {
                answer.pinned = Some(pin.clone());
            }
        }
        Ok(answers)
    }

    async fn install(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        let mut args = vec!["add".to_string()];
        if opts.update {
            args.push("--update-cache".to_string());
        }
        args.push("--".to_string());
        args.extend(pkgs.iter().map(apk_name));
        if opts.dry_run {
            miseprintln!("{}", sudo::argv("apk", &args).join(" "));
            return Ok(());
        }
        sudo::run("apk", &args, &[])
    }

    async fn upgrade(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        let mut args = vec!["upgrade".to_string(), "--available".to_string()];
        args.push("--update-cache".to_string());
        args.push("--".to_string());
        args.extend(pkgs.iter().map(apk_name));
        if opts.dry_run {
            miseprintln!("{}", sudo::argv("apk", &args).join(" "));
            return Ok(());
        }
        sudo::run("apk", &args, &[])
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
    fn test_parse_apk_info() {
        let requests = vec![
            req("bc", None),
            req("zlib", None),
            req("nonexistent", None),
            req("zlib-dev", Some("1.3.1-r2")),
            req("curl", Some("8.14.1-r1")),
        ];
        let output = "bc-1.08.2-r0\nzlib-dev-1.3.1-r2\ncurl-8.14.1-r0\n";
        let statuses = parse_apk_info(output, &requests);
        assert_eq!(
            statuses[0].state,
            PackageState::Installed {
                version: "1.08.2-r0".to_string()
            }
        );
        assert_eq!(statuses[1].state, PackageState::Missing);
        assert_eq!(statuses[2].state, PackageState::Missing);
        assert_eq!(
            statuses[3].state,
            PackageState::Installed {
                version: "1.3.1-r2".to_string()
            }
        );
        assert_eq!(
            statuses[4].state,
            PackageState::VersionMismatch {
                installed: "8.14.1-r0".to_string()
            }
        );
    }

    #[test]
    fn updates_need_a_repository_that_offers_the_package() {
        use crate::updates::testing::installed;
        let packages = [
            installed("musl", "1.2.5-r24"),
            installed("zlib", "1.3.1-r2"),
            installed("local", "1.0-r0"),
        ];
        let versions = "Installed:                                Available:\n\
             musl-1.2.5-r24                          < 1.2.5-r25 \n\
             zlib-1.3.1-r2                           = 1.3.1-r2 \n\
             local-1.0-r0                            = 1.0-r0 \n";
        let policy = "musl policy:\n  1.2.5-r24:\n    lib/apk/db/installed\n  1.2.5-r25:\n    \
             https://example.invalid/main\nzlib policy:\n  1.3.1-r2:\n    lib/apk/db/installed\n    \
             https://example.invalid/main\nlocal policy:\n  1.0-r0:\n    lib/apk/db/installed\n";
        let unknown = PackageUpdate::unknown("not in the apk index on this machine");
        assert_eq!(
            parse_apk_updates(versions, policy, &packages),
            [
                PackageUpdate::outdated("1.2.5-r25"),
                PackageUpdate::current(&packages[1]),
                unknown.clone(),
            ]
        );
        assert_eq!(repository_versions(policy)["musl"], ["1.2.5-r25"]);
        // nothing printed for a package is not "up to date"
        assert_eq!(parse_apk_updates("", "", &packages), vec![unknown; 3]);
    }
}
