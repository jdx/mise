use jdx_err::Result;
use serde_json::json;

use crate::config::Config;
use crate::system;
use crate::system::driver;
use crate::system::packages::{PackageDesiredState, PackageRequest, PackageState, PackageStatus};
use crate::ui::table::MiseTable;

/// Show the state of packages from `[bootstrap.packages]`
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_aliases = ["ls", "list"],
    verbatim_doc_comment,
    example(
        "mise bootstrap packages status",
        help = "List every configured package and its state"
    ),
    example(
        "mise bootstrap packages status --json",
        help = "Print the state as JSON"
    ),
    example(
        "mise bootstrap packages status --missing",
        help = "Exit with status 1 if any package differs from the config"
    )
)]
pub(crate) struct SystemStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any package differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,

    /// Print the `manager:package` names `upgrade` and `apply` accept, for shell completions
    #[usage(long, hide = true)]
    pub(in crate::cli) complete: bool,
}

impl SystemStatus {
    pub(crate) async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        if self.complete {
            return complete().await;
        }
        let config = Config::get().await?;
        let (mgrs, unresolved) = system::packages_and_unresolved_from_config(&config)?;
        let mut any_missing = false;
        let mut failures = vec![];
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_out = serde_json::Map::new();
        for mp in mgrs {
            let name = mp.manager.name();
            let reason = if mp.disabled {
                Some("excluded by the system_packages.managers setting".to_string())
            } else {
                mp.manager.unavailable_reason_async().await
            };
            if let Some(reason) = reason {
                if self.json {
                    json_out.insert(
                        name.to_string(),
                        json!({
                            "available": false,
                            "reason": reason,
                            "packages": mp.requests.iter().map(|req| {
                                json!({
                                    "package": req.name,
                                    "requested_version": req.version.clone().unwrap_or_else(|| "latest".to_string()),
                                    "desired_state": match req.desired {
                                        PackageDesiredState::Present => "present",
                                        PackageDesiredState::Absent => "absent",
                                    },
                                    "state": "skipped",
                                    "installed_version": "",
                                })
                            }).collect::<Vec<_>>(),
                        }),
                    );
                } else {
                    for req in &mp.requests {
                        rows.push(vec![
                            name.to_string(),
                            req.to_string(),
                            "".to_string(),
                            format!("skipped ({reason})"),
                        ]);
                    }
                }
                continue;
            }
            let statuses = mp
                .manager
                .installed_with_options(&mp.requests, &mp.options)
                .await
                .unwrap_or_else(|err| {
                    // one manager that fails must not hide the others: its
                    // packages are errors, and the run still fails at the end
                    let statuses = unresolved_statuses(&mp.requests, &err);
                    failures.push((name.to_string(), err));
                    statuses
                });
            let mut json_pkgs = vec![];
            for s in statuses {
                let auto_updates = s.state.auto_updates();
                let desired_absent = s.request.desired == PackageDesiredState::Absent;
                let (installed_version, state, reason) = match (&s.state, desired_absent) {
                    (PackageState::Missing, true) => ("".to_string(), "absent", None::<&str>),
                    (PackageState::Installed { version }, true)
                    | (PackageState::NeedsRepair { installed: version }, true)
                    | (PackageState::VersionMismatch { installed: version }, true) => {
                        any_missing = true;
                        (version.clone(), "unexpectedly installed", None)
                    }
                    #[cfg(unix)]
                    (PackageState::InstalledAutoUpdates { version }, true)
                    | (PackageState::OptionsMismatch { installed: version }, true) => {
                        any_missing = true;
                        (version.clone(), "unexpectedly installed", None)
                    }
                    (PackageState::Installed { version }, false) => {
                        (version.clone(), "installed", None::<&str>)
                    }
                    #[cfg(unix)]
                    (PackageState::InstalledAutoUpdates { version }, false) => {
                        (version.clone(), "installed", None::<&str>)
                    }
                    (PackageState::Missing, false) => {
                        any_missing = true;
                        ("".to_string(), "missing", None)
                    }
                    #[cfg(unix)]
                    (PackageState::OptionsMismatch { installed }, false) => {
                        any_missing = true;
                        (installed.clone(), "options mismatch", None)
                    }
                    (PackageState::NeedsRepair { installed }, false) => {
                        any_missing = true;
                        (installed.clone(), "needs repair", None)
                    }
                    (PackageState::VersionMismatch { installed }, false) => {
                        any_missing = true;
                        (installed.clone(), "version mismatch", None)
                    }
                    #[cfg(unix)]
                    (PackageState::Unavailable { reason }, _) => {
                        ("".to_string(), "skipped", Some(reason.as_str()))
                    }
                    (PackageState::Unresolved { reason }, _) => {
                        any_missing = true;
                        ("".to_string(), "error", Some(reason.as_str()))
                    }
                };
                if self.json {
                    let mut package = json!({
                        "package": s.request.name,
                        "requested_version": s.request.version.clone().unwrap_or_else(|| "latest".to_string()),
                        "desired_state": if desired_absent { "absent" } else { "present" },
                        "state": state.replace(' ', "_"),
                        "installed_version": installed_version,
                    });
                    if let Some(display_name) = &s.display_name {
                        package["name"] = json!(display_name);
                    }
                    if let Some(reason) = reason {
                        package["reason"] = json!(reason);
                    }
                    if auto_updates {
                        package["auto_updates"] = json!(true);
                    }
                    if let Some(management) = mp.manager.management(&s, &mp.options).await {
                        package["managed_by"] = json!(management.as_str());
                    }
                    json_pkgs.push(package);
                } else {
                    rows.push(vec![
                        name.to_string(),
                        package_label(&s),
                        installed_version,
                        if auto_updates {
                            format!("{state} (auto-updates)")
                        } else {
                            reason.map_or_else(
                                || state.to_string(),
                                |reason| format!("{state} ({})", super::one_line(reason)),
                            )
                        },
                    ]);
                }
            }
            if self.json {
                json_out.insert(
                    name.to_string(),
                    json!({ "available": true, "packages": json_pkgs }),
                );
            }
        }
        // unprefixed keys that no manager can take are listed like those of an
        // unavailable manager
        if self.json {
            if !unresolved.is_empty() {
                json_out.insert(
                    "unprefixed".to_string(),
                    json!({
                        "available": false,
                        "reason": "no package manager is available",
                        "packages": unresolved.iter().map(|pkg| {
                            json!({
                                "package": pkg.key,
                                "requested_version": pkg.version,
                                "desired_state": if pkg.absent { "absent" } else { "present" },
                                "state": "skipped",
                                "installed_version": "",
                                "reason": pkg.reason,
                            })
                        }).collect::<Vec<_>>(),
                    }),
                );
            }
        } else {
            for pkg in &unresolved {
                rows.push(vec![
                    "-".to_string(),
                    pkg.key.clone(),
                    "".to_string(),
                    format!("skipped ({})", pkg.reason),
                ]);
            }
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else {
            if rows.is_empty() {
                info!("nothing configured in [bootstrap.packages]");
            }
            if !rows.is_empty() {
                let mut table =
                    MiseTable::new(false, &["Manager", "Package", "Installed", "State"]);
                for row in rows {
                    table.add_row(row);
                }
                table.print()?;
            }
        }
        driver::combine_failures(failures)?;
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

/// Every request of a manager whose query failed, as unresolved.
fn unresolved_statuses(requests: &[PackageRequest], err: &jdx_err::Report) -> Vec<PackageStatus> {
    requests
        .iter()
        .map(|request| PackageStatus {
            request: request.clone(),
            state: PackageState::Unresolved {
                reason: format!("{err:#}"),
            },
            display_name: None,
        })
        .collect()
}

/// Completion candidates for `bootstrap packages upgrade` and `apply`: the configured packages
/// that can be named on this machine. Only config is read; no package manager is queried.
///
/// Entries declared absent are left out, since naming a package asks for it to be present.
async fn complete() -> Result<()> {
    let config = Config::get().await?;
    for mp in system::packages_from_config(&config)? {
        if mp.disabled || mp.manager.unavailable_reason_async().await.is_some() {
            continue;
        }
        for req in &mp.requests {
            if req.desired == PackageDesiredState::Present {
                miseprintln!("{}:{}", mp.manager.name(), req.name);
            }
        }
    }
    Ok(())
}

/// The table's package column: the request, followed by the manager's
/// human-readable name when the identifier is opaque (e.g. `497799835 (Xcode)`).
fn package_label(status: &PackageStatus) -> String {
    match &status.display_name {
        Some(display_name) => format!("{} ({display_name})", status.request),
        None => status.request.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(name: &str, version: Option<&str>, display_name: Option<&str>) -> PackageStatus {
        PackageStatus {
            request: PackageRequest {
                name: name.to_string(),
                version: version.map(str::to_string),
                tap_url: None,
                desired: PackageDesiredState::Present,
            },
            state: PackageState::Missing,
            display_name: display_name.map(str::to_string),
        }
    }

    #[test]
    fn test_package_label() {
        assert_eq!(
            package_label(&status("497799835", None, Some("Xcode"))),
            "497799835 (Xcode)"
        );
        assert_eq!(package_label(&status("409203825", None, None)), "409203825");
        assert_eq!(
            package_label(&status("jq", Some("1.7"), Some("jq CLI"))),
            "jq@1.7 (jq CLI)"
        );
    }
}
