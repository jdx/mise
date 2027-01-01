use std::collections::{HashMap, HashSet};
use std::process::Stdio;

use async_trait::async_trait;
use jdx_err::bail;

use super::{InstallOpts, PackageRequest, PackageState, PackageStatus, SystemPackageManager};
use crate::options::ManagerPackageOptions;
use crate::updates::{self, PackageUpdate};
use jdx_err::Result;

#[derive(Clone, Copy)]
enum FlatpakScope {
    System,
    User,
}

/// Flatpak applications and runtimes installed system-wide or for the current user.
pub(crate) struct FlatpakManager {
    scope: FlatpakScope,
}

impl FlatpakManager {
    pub(crate) fn new() -> Self {
        Self {
            scope: FlatpakScope::System,
        }
    }

    pub(crate) fn new_user() -> Self {
        Self {
            scope: FlatpakScope::User,
        }
    }

    fn scope_arg(&self) -> &'static str {
        match self.scope {
            FlatpakScope::System => "--system",
            FlatpakScope::User => "--user",
        }
    }
}

fn parse_flatpak_list(output: &str, requests: &[PackageRequest]) -> Vec<PackageStatus> {
    let mut installed: HashMap<&str, Vec<&str>> = HashMap::new();
    for (application, version) in output.lines().filter_map(|line| line.split_once('\t')) {
        installed.entry(application).or_default().push(version);
    }
    requests
        .iter()
        .map(|request| {
            let state = match installed.get_mut(request.name.as_str()) {
                Some(versions) => {
                    versions.sort_unstable();
                    versions.dedup();
                    let installed = versions
                        .iter()
                        .map(|version| {
                            if version.is_empty() {
                                "unknown"
                            } else {
                                version
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    match &request.version {
                        Some(requested) if !versions.contains(&requested.as_str()) => {
                            PackageState::VersionMismatch { installed }
                        }
                        _ => PackageState::Installed { version: installed },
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

async fn run_flatpak(args: &[String], action: &str) -> Result<()> {
    debug!("$ flatpak {}", args.join(" "));
    let output = tokio::process::Command::new("flatpak")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped())
        .output()
        .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("flatpak {action} failed: {}", stderr.trim());
    }
    Ok(())
}

/// Match `flatpak remote-ls` to the installed refs. `installed_refs` has
/// `application, ref, origin` rows, `updates` has `ref, version` rows and
/// `offered` has `ref, origin` rows. A ref that its remote no longer has, or
/// that came from a bundle, has nothing to compare with. flatpak updates to a
/// commit, so an update may carry the version that is installed, or none.
fn parse_updates(
    installed_refs: &str,
    updates: &str,
    offered: &str,
    installed: &[PackageStatus],
) -> Vec<PackageUpdate> {
    // only `remote-ls` says what kind of ref it is
    let bare = |name: &'_ str| -> String {
        let name = name.trim();
        let bare = name.strip_prefix("app/");
        let bare = bare.or_else(|| name.strip_prefix("runtime/"));
        bare.unwrap_or(name).to_string()
    };
    let rows = |output: &str| -> Vec<(String, String)> {
        let split = |line: &str| {
            let (name, value) = line.split_once('\t').unwrap_or((line, ""));
            (bare(name), value.trim().to_string())
        };
        output.lines().map(split).collect()
    };
    let updates = rows(updates).into_iter().collect::<HashMap<_, _>>();
    let offered = rows(offered).into_iter().collect::<HashSet<_>>();
    installed
        .iter()
        .map(|status| {
            let refs = installed_refs
                .lines()
                .filter_map(|line| line.split_once('\t'))
                .filter(|(application, _)| *application == status.request.name)
                .flat_map(|(_, row)| rows(row))
                .collect::<Vec<_>>();
            if let Some(version) = refs.iter().find_map(|(name, _)| updates.get(name)) {
                PackageUpdate::outdated(version)
            } else if !refs.is_empty() && refs.iter().all(|row| offered.contains(row)) {
                PackageUpdate::current(status)
            } else {
                PackageUpdate::unknown("not in a configured flatpak remote")
            }
        })
        .collect()
}

#[async_trait(?Send)]
impl SystemPackageManager for FlatpakManager {
    fn name(&self) -> &str {
        match self.scope {
            FlatpakScope::System => "flatpak",
            FlatpakScope::User => "flatpak-user",
        }
    }

    fn is_available(&self) -> bool {
        cfg!(target_os = "linux") && mise_util::file::which("flatpak").is_some()
    }

    fn unavailable_reason(&self) -> String {
        if cfg!(target_os = "linux") {
            "flatpak not found".to_string()
        } else {
            "only available on linux".to_string()
        }
    }

    fn supports_version_pins(&self) -> bool {
        false
    }

    async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        if pkgs.is_empty() {
            return Ok(vec![]);
        }
        let args = ["list", self.scope_arg(), "--columns=application,version"];
        debug!("$ flatpak {}", args.join(" "));
        let output = tokio::process::Command::new("flatpak")
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("flatpak list failed: {}", stderr.trim());
        }
        Ok(parse_flatpak_list(
            &String::from_utf8_lossy(&output.stdout),
            pkgs,
        ))
    }

    /// Asks the remotes, which needs no privileges for a system installation
    /// either.
    async fn updates(
        &self,
        installed: &[PackageStatus],
        _manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageUpdate>> {
        let scope = self.scope_arg();
        let list = ["list", scope, "--columns=application,ref,origin"];
        let list = updates::query_stdout("flatpak", &list).await?;
        // without --all, refs that reached their end of life are left out
        let remote = ["remote-ls", scope, "--all"];
        let pending = [&remote[..], &["--updates", "--columns=ref,version"]].concat();
        let pending = updates::query_stdout("flatpak", &pending).await?;
        let offered = [&remote[..], &["--columns=ref,origin"]].concat();
        let offered = updates::query_stdout("flatpak", &offered).await?;
        Ok(parse_updates(&list, &pending, &offered, installed))
    }

    async fn install(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        if let Some(pkg) = pkgs.iter().find(|pkg| pkg.version.is_some()) {
            bail!("flatpak cannot install a pinned version ('{pkg}')");
        }
        let mut args = vec![
            "install".to_string(),
            self.scope_arg().to_string(),
            "--noninteractive".to_string(),
        ];
        args.extend(pkgs.iter().map(|pkg| pkg.name.clone()));
        if opts.dry_run {
            miseprintln!("flatpak {}", args.join(" "));
            return Ok(());
        }
        run_flatpak(&args, "install").await
    }

    async fn upgrade(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        if pkgs.is_empty() {
            return Ok(());
        }
        if let Some(pkg) = pkgs.iter().find(|pkg| pkg.version.is_some()) {
            bail!("flatpak cannot upgrade a pinned version ('{pkg}')");
        }
        let mut args = vec![
            "update".to_string(),
            self.scope_arg().to_string(),
            "--noninteractive".to_string(),
        ];
        args.extend(pkgs.iter().map(|pkg| pkg.name.clone()));
        if opts.dry_run {
            miseprintln!("flatpak {}", args.join(" "));
            return Ok(());
        }
        run_flatpak(&args, "update").await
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
    fn test_scope_names_and_args() {
        let system = FlatpakManager::new();
        assert_eq!(system.name(), "flatpak");
        assert_eq!(system.scope_arg(), "--system");

        let user = FlatpakManager::new_user();
        assert_eq!(user.name(), "flatpak-user");
        assert_eq!(user.scope_arg(), "--user");
    }

    #[test]
    fn test_parse_flatpak_list() {
        let statuses = parse_flatpak_list(
            "org.mozilla.firefox\t128.0\norg.freedesktop.Platform\t24.08.1\n",
            &[
                req("org.mozilla.firefox", None),
                req("org.gnome.Builder", None),
            ],
        );
        assert_eq!(
            statuses[0].state,
            PackageState::Installed {
                version: "128.0".to_string()
            }
        );
        assert_eq!(statuses[1].state, PackageState::Missing);
    }

    #[test]
    fn test_parse_flatpak_list_versions() {
        let statuses = parse_flatpak_list(
            "org.gnome.Sdk\t44.2\norg.gnome.Sdk\t43.1\norg.gnome.Sdk\t44.2\n",
            &[
                req("org.gnome.Sdk", None),
                req("org.gnome.Sdk", Some("43.1")),
                req("org.gnome.Sdk", Some("45.0")),
            ],
        );
        assert_eq!(
            statuses[0].state,
            PackageState::Installed {
                version: "43.1, 44.2".to_string()
            }
        );
        assert_eq!(
            statuses[1].state,
            PackageState::Installed {
                version: "43.1, 44.2".to_string()
            }
        );
        assert_eq!(
            statuses[2].state,
            PackageState::VersionMismatch {
                installed: "43.1, 44.2".to_string()
            }
        );
    }

    #[tokio::test]
    async fn test_upgrade_rejects_empty_and_pinned_requests_before_running_flatpak() {
        let manager = FlatpakManager::new();
        manager.upgrade(&[], &InstallOpts::default()).await.unwrap();

        let err = manager
            .upgrade(
                &[req("org.mozilla.firefox", Some("128.0"))],
                &InstallOpts::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "flatpak cannot upgrade a pinned version ('org.mozilla.firefox@128.0')"
        );
    }

    #[test]
    fn updates_need_a_configured_remote() {
        use crate::updates::testing::installed;
        let packages = [
            installed("org.gnome.Calculator", "50.0"),
            installed("org.mozilla.firefox", "128.0"),
            installed("org.example.NoVersion", "unknown"),
            installed("org.example.Bundle", "1.0"),
            installed("org.example.Dropped", "1.0"),
        ];
        let list = "org.gnome.Calculator\torg.gnome.Calculator/x86_64/stable\tflathub\n\
             org.mozilla.firefox\torg.mozilla.firefox/x86_64/stable\tflathub\n\
             org.example.NoVersion\torg.example.NoVersion/x86_64/stable\tflathub\n\
             org.example.Bundle\torg.example.Bundle/x86_64/stable\tbundle-origin\n\
             org.example.Dropped\torg.example.Dropped/x86_64/old\tflathub\n";
        let updates = "app/org.gnome.Calculator/x86_64/stable\t51.0\n\
             app/org.example.NoVersion/x86_64/stable\n\
             app/org.mozilla.firefox/x86_64/beta\t129.0\n";
        let offered = "app/org.gnome.Calculator/x86_64/stable\tflathub\n\
             app/org.mozilla.firefox/x86_64/stable\tflathub\n\
             app/org.example.NoVersion/x86_64/stable\tflathub\n\
             app/org.example.Bundle/x86_64/stable\tflathub\n\
             app/org.example.Dropped/x86_64/stable\tflathub\n";
        let unknown = PackageUpdate::unknown("not in a configured flatpak remote");
        assert_eq!(
            parse_updates(list, updates, offered, &packages),
            [
                PackageUpdate::outdated("51.0"),
                PackageUpdate::current(&packages[1]),
                PackageUpdate::outdated(""),
                unknown.clone(),
                unknown,
            ]
        );
    }
}
