use jdx_err::{Result, bail};

use crate::host::Config;
use crate::resources::ResourcePlan;

pub use super::services_common::*;

#[derive(Clone, Debug)]
pub struct ServiceRequest {
    pub name: String,
    /// A `scope = "user"` entry with no definition of its own, which manages
    /// a unit of the systemd user manager.
    existing_user_unit: bool,
}

impl ServiceRequest {
    /// Whether it names a unit of the systemd user manager.
    pub fn is_user_unit(&self) -> bool {
        self.existing_user_unit
    }
}

pub fn prepare_requests_from_config(config: &Config) -> Result<Vec<ServiceRequest>> {
    reject_existing_user_units(config)?;
    Ok(compose_system_declarations(config)?
        .into_keys()
        .map(system_request)
        .collect())
}

fn system_request(name: String) -> ServiceRequest {
    ServiceRequest {
        name,
        existing_user_unit: false,
    }
}

pub fn requests_from_config(config: &Config) -> Result<Vec<ServiceRequest>> {
    reject_configured(config)
}

pub fn status_requests_from_config(config: &Config) -> Result<Vec<ServiceRequest>> {
    prepare_requests_from_config(config)
}

/// Every entry of `[bootstrap.services]` that names a systemd unit, for
/// [`select_requests`] to narrow by name. None of them can be applied here,
/// but unlike [`prepare_requests_from_config`] this rejects none either: an
/// apply that names other services leaves these out.
pub fn declared_requests_from_config(config: &Config) -> Result<Vec<ServiceRequest>> {
    let system = compose_system_declarations(config)?;
    let existing = compose_existing_user_unit_declarations(config)?;
    Ok(system
        .into_keys()
        .map(system_request)
        .chain(existing.into_keys().map(|name| ServiceRequest {
            name,
            existing_user_unit: true,
        }))
        .collect())
}

/// Fails when `names` selects one of `declared`, as [`requests_from_config`]
/// fails for a config that declares one; otherwise there is nothing for the
/// system side of the apply to do.
pub fn select_requests(
    declared: Vec<ServiceRequest>,
    names: &[String],
    _defined: &[crate::user_services::UserServiceRequest],
) -> Result<Vec<ServiceRequest>> {
    match declared
        .into_iter()
        .find(|request| names.contains(&request.name))
    {
        Some(request) if request.existing_user_unit => bail!(
            "managing an existing systemd user unit is only supported on Linux; set `command` on '{}' to define a user service",
            request.name
        ),
        Some(request) => bail!(
            "bootstrap system services are only supported on Linux; '{}' is not a `scope = \"user\"` service",
            request.name
        ),
        None => Ok(vec![]),
    }
}

/// Nothing: system services are only applied on Linux, and nothing records
/// a reload for one anywhere else.
pub fn select_pending(
    _declared: Vec<ServiceRequest>,
    _pending: &std::collections::BTreeSet<String>,
) -> Vec<ServiceRequest> {
    vec![]
}

pub fn inspect_requests(_requests: &mut [ServiceRequest]) {}

pub fn pending_reload_services() -> std::collections::BTreeSet<String> {
    std::collections::BTreeSet::new()
}

pub fn plans_with_notifications(
    _requests: &[ServiceRequest],
    _notifications: &ServiceNotifications,
) -> Vec<ResourcePlan> {
    vec![]
}

pub fn apply(_requests: &[ServiceRequest], _dry_run: bool, _yes: bool) -> Result<GatedServices> {
    Ok(GatedServices::default())
}

pub fn apply_with_notifications(
    _requests: &[ServiceRequest],
    _notifications: &ServiceNotifications,
    _dry_run: bool,
    _yes: bool,
) -> Result<GatedServices> {
    Ok(GatedServices::default())
}

pub fn apply_privileged_plan_from_stdin() -> Result<()> {
    bail!("bootstrap system services are only supported on Linux")
}

fn reject_configured(config: &Config) -> Result<Vec<ServiceRequest>> {
    // validated like on Linux first, so a forgotten `scope = "user"` is
    // reported as such rather than as a platform limitation
    if !compose_system_declarations(config)?.is_empty() {
        bail!("bootstrap system services are only supported on Linux");
    }
    reject_existing_user_units(config)?;
    Ok(vec![])
}

fn reject_existing_user_units(config: &Config) -> Result<()> {
    if !compose_existing_user_unit_declarations(config)?.is_empty() {
        bail!(
            "managing an existing systemd user unit is only supported on Linux; set `command` to define a user service"
        );
    }
    Ok(())
}
