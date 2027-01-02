use jdx_err::Result;
use serde_json::json;

use crate::config::Config;
use crate::system;
use crate::system::UnresolvedPackage;
use crate::system::outdated::{ManagerOutdated, OutdatedPackage, TIMEOUT, collect};
use crate::system::packages::updates::UpdateState;
use crate::ui::table::MiseTable;

/// List packages from `[bootstrap.packages]` that have an update
///
/// Compares each installed package with the version its manager offers, by the
/// manager's own rules. It installs and upgrades nothing, and never uses sudo.
///
/// Some managers answer from a package index on this machine, which can be old:
/// this command does not refresh it. Packages of managers mise can't ask yet,
/// and of plugins that don't report available versions, are listed as
/// `unknown`. A manager that fails does not hide the others: its packages are
/// listed as `error`.
///
/// Packages that are up to date are only in the JSON output. Packages that are
/// not installed are in neither; see `mise bootstrap packages status` for those.
/// See https://mise.jdx.dev/bootstrap/packages/#list-available-updates for what
/// each manager is asked.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap packages outdated",
        help = "List configured packages with an update"
    ),
    example(
        "mise bootstrap packages outdated --json",
        help = "Print every installed configured package as JSON, up to date or not"
    )
)]
pub(crate) struct SystemOutdated {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,
}

impl SystemOutdated {
    pub(crate) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        // unprefixed keys that no manager can take are not checked either
        let (mgrs, mut unresolved) = system::packages_and_unresolved_from_config(&config)?;
        unresolved.retain(|package| !package.absent);
        let results = collect(mgrs, TIMEOUT).await;
        if self.json {
            miseprintln!(
                "{}",
                serde_json::to_string_pretty(&to_json(&results, &unresolved))?
            );
            return Ok(());
        }
        let rows = to_rows(&results, &unresolved);
        if !rows.is_empty() {
            let headers = ["Manager", "Package", "Installed", "Available", "State"];
            let mut table = MiseTable::new(false, &headers);
            for row in rows {
                table.add_row(row);
            }
            return table.print();
        }
        info!("{}", summary(&results));
        Ok(())
    }
}

/// What an empty table means. A manager that was not asked may have packages
/// with updates, so it is named.
fn summary(results: &[ManagerOutdated]) -> String {
    let message = if results.iter().any(|result| !result.packages.is_empty()) {
        "all installed packages in [bootstrap.packages] are up to date"
    } else {
        "no packages from [bootstrap.packages] are installed"
    };
    let skipped = results
        .iter()
        .filter(|result| result.skipped.is_some())
        .map(|result| result.name.as_str())
        .collect::<Vec<_>>();
    if skipped.is_empty() {
        message.to_string()
    } else {
        format!("{message} (not checked: {})", skipped.join(", "))
    }
}

/// The state's name, and why it is that.
fn describe(state: &UpdateState) -> (&'static str, Option<&str>) {
    match state {
        UpdateState::Current => ("current", None),
        UpdateState::Outdated => ("outdated", None),
        UpdateState::Held(reason) => ("held", Some(reason)),
        UpdateState::Unknown(reason) => ("unknown", Some(reason)),
        UpdateState::Failed(reason) => ("error", Some(reason)),
    }
}

fn to_json(
    results: &[ManagerOutdated],
    unresolved: &[UnresolvedPackage],
) -> serde_json::Map<String, serde_json::Value> {
    let package = |package: &OutdatedPackage| {
        let (state, reason) = describe(&package.update.state);
        let mut out = json!({
            "package": package.request.name,
            "requested_version": package.request.version.as_deref().unwrap_or("latest"),
            "installed_version": package.installed,
            "available_version": package.update.available,
            "state": state,
        });
        if let Some(name) = &package.display_name {
            out["name"] = json!(name);
        }
        if let Some(reason) = reason {
            out["reason"] = json!(reason);
        }
        out
    };
    let mut managers = results
        .iter()
        .map(|result| {
            let mut out = json!({
                "available": result.skipped.is_none(),
                "packages": result.packages.iter().map(package).collect::<Vec<_>>(),
            });
            if let Some(reason) = &result.skipped {
                out["reason"] = json!(reason);
            }
            (result.name.clone(), out)
        })
        .collect::<serde_json::Map<_, _>>();
    if !unresolved.is_empty() {
        let packages = unresolved.iter().map(|package| {
            json!({
                "package": package.key,
                "requested_version": package.version,
                "installed_version": null,
                "available_version": null,
                "state": "unknown",
                "reason": package.reason,
            })
        });
        let unprefixed = json!({
            "available": false,
            "reason": "no package manager is available",
            "packages": packages.collect::<Vec<_>>(),
        });
        managers.insert("unprefixed".to_string(), unprefixed);
    }
    managers
}

fn to_rows(results: &[ManagerOutdated], unresolved: &[UnresolvedPackage]) -> Vec<Vec<String>> {
    let mut rows = vec![];
    for result in results {
        for package in &result.packages {
            if package.update.state == UpdateState::Current {
                continue;
            }
            let (state, reason) = describe(&package.update.state);
            let reason = reason.map(super::one_line);
            let available = match (&package.update.available, &package.update.state) {
                (Some(version), _) => version.as_str(),
                (None, UpdateState::Outdated) => "newer build",
                (None, _) => "-",
            };
            rows.push(vec![
                result.name.clone(),
                match &package.display_name {
                    Some(name) => format!("{} ({name})", package.request),
                    None => package.request.to_string(),
                },
                package.installed.clone().unwrap_or_else(|| "-".to_string()),
                available.to_string(),
                reason.map_or_else(|| state.to_string(), |reason| format!("{state} ({reason})")),
            ]);
        }
    }
    for package in unresolved {
        rows.push(vec![
            "-".to_string(),
            package.key.clone(),
            "-".to_string(),
            "-".to_string(),
            format!("unknown ({})", super::one_line(&package.reason)),
        ]);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::packages::updates::PackageUpdate;
    use crate::system::packages::{PackageDesiredState, PackageRequest};

    fn package(name: &str, installed: Option<&str>, update: PackageUpdate) -> OutdatedPackage {
        OutdatedPackage {
            request: PackageRequest {
                name: name.to_string(),
                version: None,
                tap_url: None,
                desired: PackageDesiredState::Present,
            },
            display_name: None,
            installed: installed.map(str::to_string),
            update,
        }
    }

    fn results() -> Vec<ManagerOutdated> {
        vec![
            ManagerOutdated {
                name: "pacman".to_string(),
                skipped: None,
                packages: vec![
                    package("ripgrep", Some("14-1"), PackageUpdate::outdated("15-1")),
                    package(
                        "bash",
                        Some("5-1"),
                        PackageUpdate::new(UpdateState::Current, "5-1"),
                    ),
                    package("app", Some("51.0"), PackageUpdate::outdated("")),
                    package("broken", None, PackageUpdate::failed("no\n  network")),
                ],
            },
            ManagerOutdated {
                name: "apt".to_string(),
                skipped: Some("apt-get not found".to_string()),
                packages: vec![],
            },
        ]
    }

    #[test]
    fn the_table_leaves_out_only_what_is_current() {
        let rows = to_rows(&results(), &[]);
        assert_eq!(
            rows,
            [
                ["pacman", "ripgrep", "14-1", "15-1", "outdated"],
                ["pacman", "app", "51.0", "newer build", "outdated"],
                ["pacman", "broken", "-", "-", "error (no network)"],
            ]
        );
    }

    #[test]
    fn json_has_every_package_and_says_why_a_manager_was_skipped() {
        let json = to_json(&results(), &[]);
        assert_eq!(
            json["pacman"]["packages"][0],
            json!({
                "package": "ripgrep",
                "requested_version": "latest",
                "installed_version": "14-1",
                "available_version": "15-1",
                "state": "outdated",
            })
        );
        assert_eq!(json["pacman"]["packages"][1]["state"], "current");
        assert_eq!(
            json["pacman"]["packages"][2]["available_version"],
            json!(null)
        );
        assert_eq!(json["pacman"]["packages"][3]["state"], "error");
        assert_eq!(
            json["pacman"]["packages"][3]["installed_version"],
            json!(null)
        );
        assert_eq!(
            json["apt"],
            json!({"available": false, "reason": "apt-get not found", "packages": []})
        );
    }

    #[test]
    fn a_key_that_no_manager_takes_is_unknown() {
        let unresolved = [UnresolvedPackage {
            key: "jq".to_string(),
            reason: "no manager".to_string(),
            version: "latest".to_string(),
            absent: false,
        }];
        assert_eq!(
            to_rows(&[], &unresolved),
            [["-", "jq", "-", "-", "unknown (no manager)"]]
        );
        let package = &to_json(&[], &unresolved)["unprefixed"]["packages"][0];
        assert_eq!(package["state"], "unknown");
        assert_eq!(package["reason"], "no manager");
    }
}
