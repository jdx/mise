//! Conflicts between `[bootstrap.services]` and `[bootstrap.linux.systemd.units]`.
//!
//! A user service and a systemd unit entry of the same name share
//! `dev.mise.<name>`. Writing a service deletes the timer of that name and
//! writing a timer deletes the service, which is how one entry changes kind, so
//! two entries would undo each other on every apply.

use std::path::PathBuf;

use indexmap::{IndexMap, IndexSet};
use jdx_err::{Result, bail};

use crate::host::Config;
use crate::resources::ResourceOrigin;
use crate::services_common::{
    ServiceScope, ServiceState, ServiceTomlConfig, raw_declarations, user_service_names,
};
use crate::systemd::{
    SystemdRequest, SystemdUnitKind, SystemdUnitState, declared_kind, resolve_timer_unit,
};

/// A `[bootstrap.linux.systemd.units]` entry as its most local config declares it.
struct DeclaredUnit {
    kind: SystemdUnitKind,
    absent: bool,
    skip: bool,
    /// Whether a timer names the unit it starts.
    has_target: bool,
    config: PathBuf,
}

/// A `[bootstrap.services]` entry whose `dev.mise.<name>.service` mise manages.
pub(crate) struct DeclaredService<'a> {
    pub(crate) name: &'a str,
    pub(crate) state: ServiceState,
    /// Whether a `restart_when` check holds its restart or removal.
    pub(crate) gated: bool,
    pub(crate) origin: &'a ResourceOrigin,
}

/// Every declared unit name, not only the requests built from them: an entry
/// that fails validation is skipped with a warning, but its unit may already be
/// installed, and a service of the same name must not take it over. The same
/// goes for a `skip = true` entry, which leaves whatever is installed alone.
fn declared_units(config: &Config) -> IndexMap<String, DeclaredUnit> {
    let mut units = IndexMap::new();
    // config_files is ordered local -> global, and the most local entry wins
    for (path, cf) in &config.config_files() {
        let Some(bootstrap) = cf.bootstrap_config() else {
            continue;
        };
        for (name, unit) in bootstrap.linux.systemd.units {
            units.entry(name).or_insert_with(|| DeclaredUnit {
                kind: declared_kind(&unit),
                absent: unit.state == SystemdUnitState::Absent,
                skip: unit.skip,
                has_target: unit.unit.is_some(),
                config: path.clone(),
            });
        }
    }
    units
}

/// Reject a user service that shares its name with any declared unit.
pub(crate) fn check_services<'a>(
    config: &Config,
    services: impl IntoIterator<Item = DeclaredService<'a>>,
) -> Result<()> {
    let units = declared_units(config);
    for service in services {
        if let Some(unit) = units.get(service.name) {
            check(config, &service, unit, &units)?;
        }
    }
    Ok(())
}

/// Reject a unit that shares its name with a declared user service. Only the
/// services of those names are composed, so that an unrelated conflict between
/// services does not stop a systemd-only command.
pub(crate) fn check_units(config: &Config, requests: &[SystemdRequest]) -> Result<()> {
    let names = requests
        .iter()
        .map(|request| request.name.as_str())
        .collect::<IndexSet<_>>();
    let services = raw_declarations(config, |all| {
        Some(
            all.iter()
                .filter(|(name, (service, _))| {
                    names.contains(name.as_str())
                        && defines_user_service(service)
                        && mise_util::platform::os_selectors_include_os(&service.os, "linux")
                })
                .map(|(name, _)| name.clone())
                .collect(),
        )
    })?;
    if services.is_empty() {
        return Ok(());
    }
    check_services(
        config,
        services
            .iter()
            .map(|(name, (service, origin))| DeclaredService {
                name,
                state: service.state,
                gated: service.restart_when.is_some(),
                origin,
            }),
    )
}

/// Whether mise writes or removes `dev.mise.<name>.service` for this entry. A
/// system service, or an entry for an existing user unit, names another unit.
fn defines_user_service(service: &ServiceTomlConfig) -> bool {
    service.scope() == ServiceScope::User && !service.adopts_existing_unit()
}

fn check(
    config: &Config,
    service: &DeclaredService,
    unit: &DeclaredUnit,
    units: &IndexMap<String, DeclaredUnit>,
) -> Result<()> {
    let name = service.name;
    let service_absent = service.state == ServiceState::Absent;
    let is_timer = unit.kind == SystemdUnitKind::Timer;
    // Removing a service leaves the timer of that name alone, so an absent
    // service next to a timer is a finished change of kind. Not with a
    // `restart_when` check: the other entry removes the service without it.
    if service_absent && !service.gated && !unit.skip && (unit.absent || is_timer) {
        return Ok(());
    }
    let service_entry = format!("[bootstrap.services.{}]", toml_key(name));
    let unit_entry = unit_entry_of(name);
    let (reason, fix) = if unit.skip {
        (
            format!("{unit_entry} sets `skip = true`, which leaves an installed unit as it is"),
            "Rename the service, or remove the skipped entry.".to_string(),
        )
    } else if unit.absent {
        (
            format!(
                "{unit_entry} sets `state = \"absent\"`, which removes dev.mise.{name}.service"
            ),
            "Remove one of the two entries.".to_string(),
        )
    } else if service_absent && is_timer {
        (
            format!(
                "applying dev.mise.{name}.timer removes dev.mise.{name}.service without waiting for the service's `restart_when` check"
            ),
            "Apply the absent service before declaring the timer, or remove its `restart_when`."
                .to_string(),
        )
    } else if service_absent {
        (
            format!(
                "{service_entry} sets `state = \"absent\"`, which removes dev.mise.{name}.service"
            ),
            "Remove one of the two entries.".to_string(),
        )
    } else if is_timer {
        let timer = free_timer_name(config, name, units);
        // Without `unit`, systemd starts the service named like the timer.
        let target = if unit.has_target {
            String::new()
        } else {
            let service_unit = format!("dev.mise.{name}.service");
            // A name such as `agent.service` reads as a whole unit name.
            let target = if resolve_timer_unit(name) == service_unit {
                name
            } else {
                &service_unit
            };
            format!(" Set `unit = \"{target}\"` there to keep starting {service_unit}.")
        };
        (
            format!(
                "applying dev.mise.{name}.service removes dev.mise.{name}.timer, and the other way around"
            ),
            format!(
                "Give the timer a name of its own, such as {}.{target}",
                unit_entry_of(&timer)
            ),
        )
    } else {
        (
            format!("both write dev.mise.{name}.service"),
            "Declare it once, or rename one of them.".to_string(),
        )
    };
    bail!(
        "user service '{name}' is also declared in [bootstrap.linux.systemd.units]: {reason}\n\n  {service_entry}\n    {}\n\n  {unit_entry}\n    config: {}\n\n{fix}",
        service.origin.conflict_description(),
        unit.config.display(),
    )
}

/// `<name>-timer`, numbered when an entry of either section has that name.
fn free_timer_name(config: &Config, name: &str, units: &IndexMap<String, DeclaredUnit>) -> String {
    let services = user_service_names(config).unwrap_or_default();
    let taken = |name: &String| units.contains_key(name) || services.contains(name);
    let base = format!("{name}-timer");
    let mut candidate = base.clone();
    let mut number = 2;
    while taken(&candidate) {
        candidate = format!("{base}-{number}");
        number += 1;
    }
    candidate
}

fn unit_entry_of(name: &str) -> String {
    format!("[bootstrap.linux.systemd.units.{}]", toml_key(name))
}

/// `name` as a TOML key. Unit and service names hold no character to escape.
fn toml_key(name: &str) -> String {
    if name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        name.to_string()
    } else {
        format!("\"{name}\"")
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::test_host::{config_with_file, config_with_files};
    use crate::{systemd_from_config, user_services};

    const SERVICE: &str = r#"
        [bootstrap.services.agent]
        scope = "user"
        command = "/bin/true"
    "#;
    const TIMER: &str = r#"
        [bootstrap.linux.systemd.units.agent]
        on_boot_sec = "5m"
        unit = "other"
    "#;

    /// The same error from the commands that apply each of the two sections.
    fn conflict(config: &Config) -> String {
        let from_services = user_services::requests_from_config(config)
            .unwrap_err()
            .to_string();
        let from_units = systemd_from_config(config).unwrap_err().to_string();
        assert_eq!(from_services, from_units);
        from_units
    }

    fn assert_allowed(body: &str) {
        let config = config_with_file(Path::new("/project/mise.toml"), body);
        user_services::requests_from_config(config.as_ref()).unwrap();
        systemd_from_config(config.as_ref()).unwrap();
    }

    fn conflict_in(body: &str) -> String {
        conflict(config_with_file(Path::new("/project/mise.toml"), body).as_ref())
    }

    #[test]
    fn a_service_and_a_timer_in_different_files_conflict() {
        let global = Path::new("/home/config.toml");
        let local = Path::new("/project/mise.toml");
        for (service, timer) in [(global, local), (local, global)] {
            let mut files = [(service, SERVICE), (timer, TIMER)];
            files.sort_by_key(|(path, _)| *path == global);
            let err = conflict(config_with_files(&files).as_ref());
            for expected in [
                format!(
                    "[bootstrap.services.agent]\n    config: {}",
                    service.display()
                ),
                format!(
                    "[bootstrap.linux.systemd.units.agent]\n    config: {}",
                    timer.display()
                ),
                "[bootstrap.linux.systemd.units.agent-timer].".to_string(),
            ] {
                assert!(err.contains(&expected), "{expected} not in {err}");
            }
            // it names its target already
            assert!(!err.contains("Set `unit"), "{err}");
        }
    }

    #[test]
    fn a_renamed_timer_keeps_its_implied_target_and_gets_a_free_name() {
        let err = conflict_in(&format!(
            r#"{SERVICE}
            [bootstrap.linux.systemd.units.agent]
            on_boot_sec = "5m"
            [bootstrap.linux.systemd.units.agent-timer]
            exec_start = "/bin/true"
            "#
        ));
        assert!(err.contains("units.agent-timer-2]"), "{err}");
        assert!(err.contains("Set `unit = \"agent\"`"), "{err}");
    }

    #[test]
    fn a_target_that_looks_like_a_unit_is_written_out() {
        let err = conflict_in(
            r#"
            [bootstrap.services."agent.service"]
            scope = "user"
            command = "/bin/true"
            [bootstrap.linux.systemd.units."agent.service"]
            on_boot_sec = "5m"
            "#,
        );
        assert!(
            err.contains("Set `unit = \"dev.mise.agent.service.service\"`"),
            "{err}"
        );
    }

    /// The timer, or the absent unit, removes the service without its check.
    #[test]
    fn a_service_that_waits_to_be_removed_keeps_its_name() {
        let service =
            format!("{SERVICE}\nstate = \"absent\"\nrestart_when = {{ run = \"false\" }}");
        let err = conflict_in(&format!("{service}\n{TIMER}"));
        assert!(err.contains("`restart_when` check"), "{err}");
        conflict_in(&format!(
            "{service}\n[bootstrap.linux.systemd.units.agent]\nstate = \"absent\""
        ));
    }

    #[test]
    fn entries_for_the_same_service_unit_conflict() {
        let err = conflict_in(&format!(
            "{SERVICE}\n[bootstrap.linux.systemd.units.agent]\nexec_start = \"/bin/true\""
        ));
        assert!(err.contains("both write dev.mise.agent.service"), "{err}");

        let err = conflict_in(&format!(
            "{SERVICE}\n[bootstrap.linux.systemd.units.agent]\nstate = \"absent\""
        ));
        assert!(err.contains("removes dev.mise.agent.service"), "{err}");

        let err = conflict_in(&format!(
            "{SERVICE}\nstate = \"absent\"\n[bootstrap.linux.systemd.units.agent]\nexec_start = \"/bin/true\""
        ));
        assert!(err.contains("removes dev.mise.agent.service"), "{err}");
    }

    #[test]
    fn a_service_cannot_take_the_name_of_a_skipped_or_invalid_unit() {
        // Nothing is written for these, so a systemd-only command goes on.
        for unit in ["skip = true", "persistent = true"] {
            let config = config_with_file(
                Path::new("/project/mise.toml"),
                &format!("{SERVICE}\n[bootstrap.linux.systemd.units.agent]\n{unit}"),
            );
            assert!(systemd_from_config(config.as_ref()).unwrap().is_empty());
            let err = user_services::requests_from_config(config.as_ref())
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("also declared in [bootstrap.linux.systemd.units]"),
                "{err}"
            );
        }
    }

    #[test]
    fn entries_that_do_not_undo_each_other_are_allowed() {
        assert_allowed(SERVICE);
        assert_allowed(TIMER);
        // a finished change from a service to a timer
        assert_allowed(&format!("{SERVICE}\nstate = \"absent\"\n{TIMER}"));
        assert_allowed(&format!(
            "{SERVICE}\n{}",
            TIMER.replace("units.agent", "units.agent-timer")
        ));
        // a skipped service writes nothing
        assert_allowed(&format!("{SERVICE}\nskip = true\n{TIMER}"));
    }

    /// The two entries never apply to the same machine, so neither can write over the other.
    #[test]
    fn a_service_kept_off_linux_can_share_the_name_of_a_unit() {
        assert_allowed(&format!(
            "{SERVICE}\nos = [\"macos\", \"windows\"]\n{TIMER}"
        ));
        // where it applies to Linux too, every platform reports the conflict that Linux has
        let here = std::env::consts::OS;
        conflict_in(&format!(
            "{SERVICE}\nos = [\"linux/riscv64\", \"{here}\"]\n{TIMER}"
        ));
    }

    /// A system service runs in another manager, and a user entry without a
    /// command manages `agent.service`, not `dev.mise.agent.service`.
    #[test]
    fn other_units_named_agent_do_not_conflict() {
        for service in ["state = \"running\"", "scope = \"user\""] {
            let config = config_with_file(
                Path::new("/project/mise.toml"),
                &format!("[bootstrap.services.agent]\n{service}\n{TIMER}"),
            );
            assert_eq!(systemd_from_config(config.as_ref()).unwrap().len(), 1);
            assert!(
                user_services::requests_from_config(config.as_ref())
                    .unwrap()
                    .is_empty()
            );
        }
    }
}
