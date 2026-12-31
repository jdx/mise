//! Which configured packages have an update, for `mise bootstrap packages
//! outdated`. Nothing here installs, upgrades, elevates or refreshes a package
//! index.

use std::time::Duration;

use futures_util::future::join_all;
use jdx_err::{Result, bail};

use crate::ManagerPackages;
use crate::packages::updates::{PackageUpdate, UpdateState};
use crate::packages::{PackageDesiredState, PackageRequest, PackageState, PackageStatus};

/// How long one manager may take before its packages are reported as failed.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// One configured package that is installed, or that could not be looked up.
#[derive(Debug, PartialEq)]
pub struct OutdatedPackage {
    pub request: PackageRequest,
    /// human-readable name for an opaque identifier
    pub display_name: Option<String>,
    /// `None` when even the installed version could not be read
    pub installed: Option<String>,
    pub update: PackageUpdate,
}

#[derive(Debug)]
pub struct ManagerOutdated {
    pub name: String,
    /// why this manager was not asked at all
    pub skipped: Option<String>,
    pub packages: Vec<OutdatedPackage>,
}

/// Ask every manager at once. Each has `timeout` to answer, and one that fails
/// or takes too long only costs its own packages their answer.
pub async fn collect(mgrs: Vec<ManagerPackages>, timeout: Duration) -> Vec<ManagerOutdated> {
    join_all(mgrs.iter().map(|mp| collect_manager(mp, timeout))).await
}

fn present(requests: &[PackageRequest]) -> impl Iterator<Item = &PackageRequest> {
    requests
        .iter()
        .filter(|request| request.desired == PackageDesiredState::Present)
}

async fn collect_manager(mp: &ManagerPackages, timeout: Duration) -> ManagerOutdated {
    let deadline = Deadline {
        at: tokio::time::Instant::now() + timeout,
        timeout,
        name: mp.manager.name(),
    };
    let mut result = ManagerOutdated {
        name: mp.manager.name().to_string(),
        skipped: None,
        packages: vec![],
    };
    if mp.disabled {
        result.skipped = Some("excluded by the system_packages.managers setting".to_string());
        return result;
    }
    let requests = present(&mp.requests).cloned().collect::<Vec<_>>();
    let statuses = async {
        let skipped = mp.manager.unavailable_reason_async().await;
        if skipped.is_some() || requests.is_empty() {
            return Ok((skipped, vec![]));
        }
        let statuses = mp
            .manager
            .installed_with_options(&requests, &mp.options)
            .await?;
        Ok((None, statuses))
    };
    let statuses = match deadline.limit(statuses).await {
        Ok((skipped, statuses)) => {
            result.skipped = skipped;
            statuses
        }
        Err(err) => {
            let failed = PackageUpdate::failed(format!("{err:#}"));
            result.packages = requests
                .into_iter()
                .map(|request| OutdatedPackage {
                    request,
                    display_name: None,
                    installed: None,
                    update: failed.clone(),
                })
                .collect();
            return result;
        }
    };
    let installed = statuses
        .iter()
        .filter(|status| status.state.installed_version().is_some())
        .cloned()
        .collect::<Vec<_>>();
    // the installed versions are known by now, so a failure keeps them
    let mut updates = match deadline.limit(updates(mp, &installed)).await {
        Ok(updates) => updates,
        Err(err) => vec![PackageUpdate::failed(format!("{err:#}")); installed.len()],
    }
    .into_iter();
    let pins = mp.manager.supports_version_pins();
    for status in statuses {
        let update = match &status.state {
            // nothing to update: `status` lists what is missing
            PackageState::Missing => continue,
            state if state.is_unavailable() => continue,
            PackageState::Unresolved { reason } => PackageUpdate::failed(reason),
            _ => match updates.next() {
                Some(update) => hold_pinned(&status, update, pins),
                None => PackageUpdate::failed("no answer"),
            },
        };
        result.packages.push(OutdatedPackage {
            installed: status.state.installed_version().map(str::to_string),
            request: status.request,
            display_name: status.display_name,
            update,
        });
    }
    result
}

/// The time one manager has for all of its queries.
struct Deadline<'a> {
    at: tokio::time::Instant,
    timeout: Duration,
    name: &'a str,
}

impl Deadline<'_> {
    async fn limit<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        match tokio::time::timeout_at(self.at, work).await {
            Ok(answer) => answer,
            Err(_) => bail!(
                "{} did not answer within {}s",
                self.name,
                self.timeout.as_secs()
            ),
        }
    }
}

async fn updates(mp: &ManagerPackages, installed: &[PackageStatus]) -> Result<Vec<PackageUpdate>> {
    if installed.is_empty() {
        return Ok(vec![]);
    }
    let updates = mp.manager.updates(installed, &mp.options).await?;
    if updates.len() != installed.len() {
        bail!(
            "{} answered for {} of {} packages",
            mp.manager.name(),
            updates.len(),
            installed.len()
        );
    }
    Ok(updates)
}

/// `upgrade` does not move a pinned package past its pin. It does install the
/// pin where the manager can, so an update to exactly that is a normal one.
fn hold_pinned(status: &PackageStatus, mut update: PackageUpdate, pins: bool) -> PackageUpdate {
    let (Some(pin), UpdateState::Outdated) = (&status.request.version, &update.state) else {
        return update;
    };
    let at_pin = !matches!(status.state, PackageState::VersionMismatch { .. });
    // a pin may leave out the release
    let offers_pin = update.available.as_deref().is_some_and(|available| {
        let rest = available.strip_prefix(pin.as_str());
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
    });
    if at_pin {
        update.state = UpdateState::Held(format!("the config pins {pin}"));
    } else if !(pins && offers_pin) {
        let reason = format!("the config pins {pin}, which is not installed");
        update.state = UpdateState::Held(reason);
    }
    update
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::*;
    use crate::packages::options::ManagerPackageOptions;
    use crate::packages::{InstallOpts, SystemPackageManager};

    #[derive(Clone, Copy, PartialEq)]
    enum Behavior {
        Answers,
        FailsToList,
        FailsToAsk,
        Hangs,
        Unavailable,
        ShortAnswer,
        /// keeps the default `updates`
        CannotTell,
        Plugin,
    }

    struct FakeManager(&'static str, Behavior);

    /// The default answer, as a manager without `updates` gives it.
    struct NoAnswer(bool);

    #[async_trait(?Send)]
    impl SystemPackageManager for NoAnswer {
        fn name(&self) -> &str {
            "nix"
        }
        fn is_plugin(&self) -> bool {
            self.0
        }
        fn is_available(&self) -> bool {
            true
        }
        fn unavailable_reason(&self) -> String {
            unreachable!()
        }
        async fn installed(&self, _: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
            unreachable!()
        }
        async fn install(&self, _: &[PackageRequest], _: &InstallOpts) -> Result<()> {
            unreachable!()
        }
    }

    #[async_trait(?Send)]
    impl SystemPackageManager for FakeManager {
        fn name(&self) -> &str {
            self.0
        }
        fn is_available(&self) -> bool {
            self.1 != Behavior::Unavailable
        }
        fn unavailable_reason(&self) -> String {
            "not on this machine".to_string()
        }
        async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
            if self.1 == Behavior::FailsToList {
                bail!("database is locked");
            }
            Ok(pkgs
                .iter()
                .map(|request| PackageStatus {
                    request: request.clone(),
                    state: match request.name.as_str() {
                        "missing" => PackageState::Missing,
                        "unresolved" => PackageState::Unresolved {
                            reason: "tap is down".to_string(),
                        },
                        _ => PackageState::Installed {
                            version: "1.0".to_string(),
                        },
                    },
                    display_name: None,
                })
                .collect())
        }
        async fn updates(
            &self,
            installed: &[PackageStatus],
            options: &ManagerPackageOptions,
        ) -> Result<Vec<PackageUpdate>> {
            match self.1 {
                Behavior::FailsToAsk => bail!("could not reach the repository"),
                Behavior::Hangs => std::future::pending::<()>().await,
                Behavior::ShortAnswer => return Ok(vec![]),
                Behavior::CannotTell => return NoAnswer(false).updates(installed, options).await,
                Behavior::Plugin => return NoAnswer(true).updates(installed, options).await,
                _ => {}
            }
            Ok(installed
                .iter()
                .map(|status| match status.request.name.as_str() {
                    "old" | "pinned" => PackageUpdate::outdated("2.0"),
                    _ => PackageUpdate::current(status),
                })
                .collect())
        }
        async fn install(&self, _: &[PackageRequest], _: &InstallOpts) -> Result<()> {
            panic!("listing must not install");
        }
    }

    fn manager(name: &'static str, behavior: Behavior, packages: &[&str]) -> ManagerPackages {
        ManagerPackages {
            manager: Arc::new(FakeManager(name, behavior)),
            requests: packages
                .iter()
                .map(|name| PackageRequest {
                    name: name.to_string(),
                    version: (*name == "pinned").then(|| "1.0".to_string()),
                    tap_url: None,
                    desired: if *name == "absent" {
                        PackageDesiredState::Absent
                    } else {
                        PackageDesiredState::Present
                    },
                })
                .collect(),
            options: ManagerPackageOptions::None,
            disabled: false,
        }
    }

    async fn run(mgrs: Vec<ManagerPackages>) -> Vec<ManagerOutdated> {
        collect(mgrs, Duration::from_millis(50)).await
    }

    fn states(result: &ManagerOutdated) -> Vec<(&str, Option<&str>, &UpdateState)> {
        result
            .packages
            .iter()
            .map(|package| {
                (
                    package.request.name.as_str(),
                    package.installed.as_deref(),
                    &package.update.state,
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn lists_installed_packages_that_are_declared_present() {
        let packages = ["old", "new", "missing", "absent", "pinned", "unresolved"];
        let results = run(vec![manager("a", Behavior::Answers, &packages)]).await;
        assert_eq!(
            states(&results[0]),
            [
                ("old", Some("1.0"), &UpdateState::Outdated),
                ("new", Some("1.0"), &UpdateState::Current),
                (
                    "pinned",
                    Some("1.0"),
                    &UpdateState::Held("the config pins 1.0".to_string())
                ),
                (
                    "unresolved",
                    None,
                    &UpdateState::Failed("tap is down".to_string())
                ),
            ]
        );
        assert_eq!(
            results[0].packages[0].update.available.as_deref(),
            Some("2.0")
        );
        // what a pin holds back is still shown
        assert_eq!(
            results[0].packages[2].update.available.as_deref(),
            Some("2.0")
        );
    }

    #[test]
    fn a_pin_holds_only_what_upgrade_would_not_install() {
        let state = |pin: &str, installed: &str, offered: &str, pins: bool| {
            let mut requests = manager("a", Behavior::Answers, &["pinned"]).requests;
            requests[0].version = Some(pin.to_string());
            let status = PackageStatus {
                request: requests.remove(0),
                state: if pin == installed {
                    PackageState::Installed {
                        version: installed.to_string(),
                    }
                } else {
                    PackageState::VersionMismatch {
                        installed: installed.to_string(),
                    }
                },
                display_name: None,
            };
            hold_pinned(&status, PackageUpdate::outdated(offered), pins).state
        };
        assert_eq!(state("2.0", "1.0", "2.0", true), UpdateState::Outdated);
        assert_eq!(state("2.0", "1.0", "2.0-1", true), UpdateState::Outdated);
        let held = |reason: &str| UpdateState::Held(reason.to_string());
        assert_eq!(
            state("1.0", "1.0", "2.0", true),
            held("the config pins 1.0")
        );
        let elsewhere = held("the config pins 2.0, which is not installed");
        assert_eq!(state("2.0", "1.0", "3.0", true), elsewhere);
        assert_eq!(state("2.0", "1.0", "2.0.1", true), elsewhere);
        assert_eq!(state("2.0", "1.0", "2.0", false), elsewhere);
    }

    #[tokio::test]
    async fn a_failing_or_slow_manager_costs_only_its_own_packages() {
        let results = run(vec![
            manager("slow", Behavior::Hangs, &["new", "missing"]),
            manager("locked", Behavior::FailsToList, &["new", "absent"]),
            manager("offline", Behavior::FailsToAsk, &["new"]),
            manager("short", Behavior::ShortAnswer, &["new"]),
            manager("fine", Behavior::Answers, &["old"]),
        ])
        .await;
        let failed = |reason: &str| UpdateState::Failed(reason.to_string());
        assert_eq!(
            states(&results[0]),
            [("new", Some("1.0"), &failed("slow did not answer within 0s"))]
        );
        assert_eq!(
            states(&results[1]),
            [("new", None, &failed("database is locked"))]
        );
        assert_eq!(
            states(&results[2]),
            [(
                "new",
                Some("1.0"),
                &failed("could not reach the repository")
            )]
        );
        assert_eq!(
            states(&results[3]),
            [(
                "new",
                Some("1.0"),
                &failed("short answered for 0 of 1 packages")
            )]
        );
        assert_eq!(
            states(&results[4]),
            [("old", Some("1.0"), &UpdateState::Outdated)]
        );
    }

    #[tokio::test]
    async fn managers_that_cannot_tell_are_unknown_and_absent_ones_are_skipped() {
        let mut disabled = manager("disabled", Behavior::Answers, &["old"]);
        disabled.disabled = true;
        let results = run(vec![
            manager("nix", Behavior::CannotTell, &["new"]),
            manager("kata", Behavior::Plugin, &["new"]),
            manager("gone", Behavior::Unavailable, &["old"]),
            disabled,
        ])
        .await;
        let unknown = |reason: &str| UpdateState::Unknown(reason.to_string());
        assert_eq!(
            states(&results[0]),
            [(
                "new",
                Some("1.0"),
                &unknown("mise can't check nix for updates yet")
            )]
        );
        assert_eq!(
            states(&results[1]),
            [(
                "new",
                Some("1.0"),
                &unknown("package plugins can't report updates yet")
            )]
        );
        assert_eq!(results[2].skipped.as_deref(), Some("not on this machine"));
        assert!(results[2].packages.is_empty());
        assert!(results[3].skipped.is_some() && results[3].packages.is_empty());
    }
}
