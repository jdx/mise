//! Which configured packages have an update, for `mise bootstrap packages
//! outdated`. Nothing here installs, upgrades, elevates or refreshes a package
//! index.

use std::sync::{Arc, Mutex};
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
    join_all(mgrs.into_iter().map(|mp| on_own_thread(mp, timeout))).await
}

/// How much longer to wait for a manager that did not notice its timeout.
const GRACE: Duration = Duration::from_secs(5);

/// Ask a manager on a thread of its own. Some of what managers do blocks, such
/// as running `pkgutil` for a cask, and one that got stuck there would keep the
/// others from answering. Its thread is left behind then, and ends with mise.
async fn on_own_thread(mp: ManagerPackages, timeout: Duration) -> ManagerOutdated {
    let name = mp.manager.name().to_string();
    let requests = present(&mp.requests).cloned().collect::<Vec<_>>();
    let runtime = tokio::runtime::Handle::current();
    let (sender, answer) = tokio::sync::oneshot::channel();
    let known = Known::default();
    let found = known.clone();
    let thread = std::thread::Builder::new()
        .name(format!("outdated-{name}"))
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let _ = sender.send(runtime.block_on(collect_manager(&mp, timeout, &found)));
        });
    let failure = match thread {
        Err(err) => format!("could not start a thread: {err}"),
        Ok(_) => match tokio::time::timeout(timeout + GRACE.min(timeout), answer).await {
            Ok(Ok(result)) => return result,
            Ok(Err(_)) => format!("asking {name} stopped unexpectedly"),
            Err(_) => no_answer(&name, timeout),
        },
    };
    let packages = match known.lock().unwrap().take() {
        Some(mut packages) => {
            // one without an installed version already says what failed
            for package in packages.iter_mut().filter(|p| p.installed.is_some()) {
                package.update = PackageUpdate::failed(&failure);
            }
            packages
        }
        None => all_failed(requests, &failure),
    };
    ManagerOutdated {
        name,
        skipped: None,
        packages,
    }
}

/// The packages to list for a manager that never returns from being asked for
/// updates, once their installed versions are known.
type Known = Arc<Mutex<Option<Vec<OutdatedPackage>>>>;

fn no_answer(name: &str, timeout: Duration) -> String {
    format!("{name} did not answer within {}s", timeout.as_secs())
}

/// Every package as failed, when not even the installed versions are known.
fn all_failed(requests: Vec<PackageRequest>, reason: &str) -> Vec<OutdatedPackage> {
    requests
        .into_iter()
        .map(|request| OutdatedPackage {
            request,
            display_name: None,
            installed: None,
            update: PackageUpdate::failed(reason),
        })
        .collect()
}

fn present(requests: &[PackageRequest]) -> impl Iterator<Item = &PackageRequest> {
    requests
        .iter()
        .filter(|request| request.desired == PackageDesiredState::Present)
}

async fn collect_manager(
    mp: &ManagerPackages,
    timeout: Duration,
    known: &Known,
) -> ManagerOutdated {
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
            result.packages = all_failed(requests, &format!("{err:#}"));
            return result;
        }
    };
    let installed = statuses
        .iter()
        .filter(|status| status.state.installed_version().is_some())
        .cloned()
        .collect::<Vec<_>>();
    // the installed versions are known by now, so a failure keeps them
    let failed = |reason: String| vec![PackageUpdate::failed(reason); installed.len()];
    *known.lock().unwrap() = Some(listed(mp, &statuses, failed("no answer".to_string())));
    let updates = match deadline.limit(updates(mp, &installed)).await {
        Ok(updates) => updates,
        Err(err) => failed(format!("{err:#}")),
    };
    result.packages = listed(mp, &statuses, updates);
    result
}

/// The packages to list, with one of `updates` for each that is installed.
fn listed(
    mp: &ManagerPackages,
    statuses: &[PackageStatus],
    updates: Vec<PackageUpdate>,
) -> Vec<OutdatedPackage> {
    let mut updates = updates.into_iter();
    let mut packages = vec![];
    for status in statuses {
        let update = match &status.state {
            // nothing to update: `status` lists what is missing
            PackageState::Missing => continue,
            state if state.is_unavailable() => continue,
            PackageState::Unresolved { reason } => PackageUpdate::failed(reason),
            _ => match updates.next() {
                Some(update) => update,
                None => PackageUpdate::failed("no answer"),
            },
        };
        packages.push(OutdatedPackage {
            installed: installed_version(mp, status).map(str::to_string),
            request: status.request.clone(),
            display_name: status.display_name.clone(),
            update,
        });
    }
    packages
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
            Err(_) => bail!(no_answer(self.name, self.timeout)),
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
    let pins = mp.manager.supports_version_pins();
    let answers = installed.iter().zip(updates);
    Ok(answers
        .map(|(status, update)| hold_pinned(status, update, pins))
        .collect())
}

fn installed_version<'a>(mp: &ManagerPackages, status: &'a PackageStatus) -> Option<&'a str> {
    let version = status.state.installed_version();
    version.map(|version| mp.manager.bare_version(version))
}

/// `upgrade` does not move a pinned package past its pin, so for one only a
/// newer version that the pin allows is an update. The manager can have that
/// without choosing it by itself.
fn hold_pinned(status: &PackageStatus, update: PackageUpdate, pins: bool) -> PackageUpdate {
    let Some(pin) = &status.request.version else {
        return update;
    };
    if !matches!(update.state, UpdateState::Outdated | UpdateState::Current) {
        return update;
    }
    if pins && let Some(version) = &update.pinned {
        return PackageUpdate::outdated(version);
    }
    let reached = pins && update.available.as_ref() == Some(pin);
    if update.state == UpdateState::Current || reached {
        return update;
    }
    let reason = format!("the config pins {pin}");
    PackageUpdate::held(reason, update.available.unwrap_or_default())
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
        /// like a program run without `await`
        Blocks,
        Unavailable,
        ShortAnswer,
        /// keeps the default `updates`
        CannotTell,
    }

    struct FakeManager(&'static str, Behavior);

    /// The default answer, as a manager without `updates` gives it.
    struct NoAnswer;

    #[async_trait(?Send)]
    impl SystemPackageManager for NoAnswer {
        fn name(&self) -> &str {
            "nix"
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
                Behavior::Blocks => std::thread::sleep(Duration::from_millis(500)),
                Behavior::ShortAnswer => return Ok(vec![]),
                Behavior::CannotTell => return NoAnswer.updates(installed, options).await,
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
        let mut status = PackageStatus {
            request: manager("a", Behavior::Answers, &["tool"]).requests[0].clone(),
            state: PackageState::Installed {
                version: "1.0".to_string(),
            },
            display_name: None,
        };
        let newest = PackageUpdate::outdated("3.0");
        assert_eq!(hold_pinned(&status, newest.clone(), true), newest);

        status.request.version = Some("2.0".to_string());
        let held = PackageUpdate::held("the config pins 2.0", "3.0");
        assert_eq!(hold_pinned(&status, newest.clone(), true), held);
        let pinned = newest.clone().with_pinned(Some("2.0".to_string()));
        assert_eq!(hold_pinned(&status, pinned.clone(), false), held);
        let outdated = PackageUpdate::outdated("2.0");
        assert_eq!(hold_pinned(&status, pinned, true), outdated);
        assert_eq!(hold_pinned(&status, outdated.clone(), true), outdated);

        // apt prefers the installed version, but also has the pinned one
        let current = PackageUpdate::new(UpdateState::Current, "1.0");
        assert_eq!(hold_pinned(&status, current.clone(), true), current);
        let pinned = current.with_pinned(Some("2.0".to_string()));
        assert_eq!(hold_pinned(&status, pinned, true), outdated);

        // a hold of the manager's own is stronger
        let hold = PackageUpdate::held("on hold", "3.0").with_pinned(Some("2.0".to_string()));
        assert_eq!(hold_pinned(&status, hold.clone(), true), hold);
    }

    #[tokio::test]
    async fn a_manager_that_blocks_its_thread_does_not_stop_the_others() {
        let results = run(vec![
            manager("stuck", Behavior::Blocks, &["new", "missing"]),
            manager("fine", Behavior::Answers, &["old"]),
        ])
        .await;
        let failed = UpdateState::Failed("stuck did not answer within 0s".to_string());
        // it was stuck only after it had listed what is installed
        assert_eq!(states(&results[0]), [("new", Some("1.0"), &failed)]);
        assert_eq!(
            states(&results[1]),
            [("old", Some("1.0"), &UpdateState::Outdated)]
        );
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
        assert_eq!(results[1].skipped.as_deref(), Some("not on this machine"));
        assert!(results[1].packages.is_empty());
        assert!(results[2].skipped.is_some() && results[2].packages.is_empty());
    }
}
