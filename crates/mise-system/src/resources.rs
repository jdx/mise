use std::collections::HashMap;

use indexmap::IndexSet;
use jdx_err::{Result, bail};

use crate::host::Config;
use crate::packages::{PackageRequest, PackageState};

pub use mise_bootstrap::{
    BootstrapPlan, BootstrapPlanOutput, ON_CHANGE_KIND, PlanSummary, ResourceAction, ResourceId,
    ResourceOrigin, ResourcePlan, serialize_path,
};

/// Whether `skip = true` is why the plan has no resource `id`.
fn is_skipped_resource(config: &Config, id: &ResourceId) -> Result<bool> {
    let path = std::path::Path::new(&id.name);
    Ok(match id.kind.as_str() {
        "package" => super::is_skipped_package(config, &id.name),
        "file" => super::managed_files::skipped_targets(config)?
            .0
            .contains(path),
        "directory" => super::managed_files::skipped_targets(config)?
            .1
            .contains(path),
        "service" | "user-service" => {
            super::services_common::skipped_service_names(config).contains(&id.name)
        }
        "compose" => super::compose::is_skipped(config, &id.name),
        _ => false,
    })
}

/// Put a managed path after the accounts that it names as its owner or in `acl`.
#[cfg(windows)]
fn add_windows_account_dependencies(
    plan: &mut BootstrapPlan,
    resource: &ResourceId,
    state: super::managed_files::ManagedState,
    owner: Option<&String>,
    acl: Option<&super::managed_files::Acl>,
    accounts: &super::accounts::AccountRequests,
) -> Result<()> {
    if state != super::managed_files::ManagedState::Present {
        return Ok(());
    }
    for name in owner
        .into_iter()
        .chain(acl.into_iter().flatten().map(|(name, _)| name))
    {
        if let Some((super::accounts::AccountState::Present, account)) = accounts.named(name) {
            plan.add_dependency(resource, account.id)?;
        }
    }
    Ok(())
}

/// What [`plan`] covers besides the parts that it always covers.
#[derive(Clone, Copy, Debug)]
pub struct PlanParts {
    /// The firewall. Inspecting it needs elevation.
    pub firewall: bool,
    /// `[bootstrap.settings.host]`.
    pub host: bool,
    /// `[bootstrap.windows.environment]`.
    pub windows_environment: bool,
    /// The state of Compose projects, which takes calls to Compose and the secrets of the projects.
    /// Without it they are in the plan uninspected.
    pub compose: bool,
    /// The `on_change` commands that files and directories have due. Off when hooks are disabled.
    pub on_change: bool,
    /// The services of plugins. Their state takes a hook that can wait for a device.
    pub plugin_services: bool,
}

/// Build the resource plan currently supported by the provisioning engine.
/// Other bootstrap sections will move into this graph as resource adapters land.
///
/// `parts` leaves out what a run skips, so that the run never reads or inspects it.
pub async fn plan(
    config: &Config,
    secrets: &super::secrets::SecretValues,
    parts: PlanParts,
    principals: super::managed_files::PlannedPrincipals,
) -> Result<BootstrapPlan> {
    let PlanParts {
        firewall: include_firewall,
        host: include_host,
        windows_environment: include_windows_environment,
        compose: inspect_compose,
        on_change: include_on_change,
        plugin_services: include_plugin_services,
    } = parts;
    let mut plan = BootstrapPlan::default();
    // `[bootstrap.settings.host]` runs first. A value mise cannot read or set plans as unknown.
    if include_host {
        for status in super::host_settings::status(&super::host_settings::from_config(config)?) {
            plan.insert(status.plan())?;
        }
    }
    let accounts = super::accounts::prepare_requests_from_config(config)?;
    let group_states = accounts
        .groups
        .iter()
        .map(|group| (group.name.clone(), group.state))
        .collect::<HashMap<_, _>>();
    let user_states = accounts
        .users
        .iter()
        .map(|user| (user.name.clone(), user.state))
        .collect::<HashMap<_, _>>();
    for group in &accounts.groups {
        plan.insert(group.plan())?;
    }
    for user in &accounts.users {
        plan.insert(user.plan())?;
        if user.state == super::accounts::AccountState::Present {
            for group in user
                .group
                .iter()
                .chain(user.groups.iter().flat_map(|groups| groups.iter()))
            {
                if group_states.get(group) == Some(&super::accounts::AccountState::Present) {
                    plan.add_dependency(
                        &ResourceId::new("user", &user.name),
                        ResourceId::new("group", group),
                    )?;
                }
            }
        }
    }
    for group in accounts
        .groups
        .iter()
        .filter(|group| group.state == super::accounts::AccountState::Absent)
    {
        for user in accounts.users.iter().filter(|user| {
            user.state == super::accounts::AccountState::Absent
                || user.current_primary_group() == Some(group.name.as_str())
        }) {
            plan.add_dependency(
                &ResourceId::new("group", &group.name),
                ResourceId::new("user", &user.name),
            )?;
        }
    }
    for manager_packages in super::packages_from_config(config)? {
        let manager = manager_packages.manager;
        let manager_name = manager.name().to_string();
        let unavailable = if manager_packages.disabled {
            Some("excluded by system_packages.managers".to_string())
        } else {
            manager.unavailable_reason_async().await
        };

        if let Some(reason) = unavailable {
            for request in manager_packages.requests {
                plan.insert(ResourcePlan::new(
                    ResourceId::new("package", format!("{manager_name}:{}", request.name)),
                    format!("unavailable ({reason})"),
                    desired_package(&request),
                    ResourceAction::Unknown,
                ))?;
            }
            continue;
        }

        let supports_version_pins = manager.supports_version_pins();
        let supports_remove = manager.supports_remove();
        for status in manager
            .installed_with_options(&manager_packages.requests, &manager_packages.options)
            .await?
        {
            let id = ResourceId::new("package", format!("{manager_name}:{}", status.request.name));
            let desired = desired_package(&status.request);
            let (current, action) = package_resource_state(
                status.state,
                &status.request,
                supports_version_pins,
                supports_remove,
            );
            plan.insert(ResourcePlan::new(id, current, desired, action))?;
        }
    }
    for (manager_name, requests) in
        super::pending_plugin_packages_from_config_including_disabled(config)
    {
        let reason = if super::package_manager_is_enabled(&manager_name) {
            "package plugin is not installed"
        } else {
            "excluded by system_packages.managers"
        };
        for request in requests {
            plan.insert(ResourcePlan::new(
                ResourceId::new("package", format!("{manager_name}:{}", request.name)),
                format!("unavailable ({reason})"),
                desired_package(&request),
                ResourceAction::Unknown,
            ))?;
        }
    }
    let (files, directories, unavailable_files) =
        super::managed_files::status_requests_from_config(config, secrets)?;
    let validate = match principals {
        super::managed_files::PlannedPrincipals::MustExist => {
            super::managed_files::validate_principals
        }
        super::managed_files::PlannedPrincipals::CheckedByFilesStep => {
            super::managed_files::validate_account_principals
        }
    };
    validate(
        &files,
        &directories,
        super::accounts::SUPPORTED.then_some(&accounts),
        super::accounts::SUPPORTED,
    )?;
    let services = super::services::status_requests_from_config(config)?;
    let user_services = super::services_common::user_service_names(config)?;
    let mut plugin_services = super::plugin_services::requests_from_config(config)?;
    super::services::validate_notifications(
        &files,
        &directories,
        &services,
        &plugin_services,
        &user_services,
    )?;
    if include_plugin_services {
        super::plugin_services::inspect_requests(&mut plugin_services).await;
    } else {
        plugin_services.clear();
    }
    let notified_services = super::managed_files::pending_notifications(&files, &directories)?;
    let directory_states = directories
        .iter()
        .map(|directory| (directory.path.clone(), directory.state))
        .collect::<std::collections::HashMap<_, _>>();
    let (file_plans, directory_plans) = super::managed_files::plans(
        &files,
        &directories,
        super::managed_files::ApplyBatches::PerPhase,
    )?;
    for (directory, resource) in directories.iter().zip(directory_plans) {
        plan.insert(resource)?;
        plan.add_account_dependencies(
            &ResourceId::new("directory", directory.path.to_string_lossy()),
            directory.state,
            // The accounts of Windows follow.
            directory.owner.as_deref().filter(|_| !cfg!(windows)),
            directory.group.as_deref(),
            &user_states,
            &group_states,
        )?;
        #[cfg(windows)]
        add_windows_account_dependencies(
            &mut plan,
            &ResourceId::new("directory", directory.path.to_string_lossy()),
            directory.state,
            directory.owner.as_ref(),
            directory.acl.as_ref(),
            &accounts,
        )?;
    }
    for directory in &directories {
        let Some((parent, parent_state)) = directory
            .path
            .ancestors()
            .skip(1)
            .find_map(|parent| directory_states.get_key_value(parent))
        else {
            continue;
        };
        let id = ResourceId::new("directory", directory.path.to_string_lossy());
        plan.add_managed_parent_dependency(
            &id,
            &directory.path,
            directory.state,
            parent,
            *parent_state,
        )?;
    }
    for (file, resource) in files.iter().zip(file_plans) {
        let id = resource.id.clone();
        plan.insert(resource)?;
        plan.add_account_dependencies(
            &id,
            file.state,
            // The accounts of Windows follow.
            file.owner.as_deref().filter(|_| !cfg!(windows)),
            file.group.as_deref(),
            &user_states,
            &group_states,
        )?;
        #[cfg(windows)]
        add_windows_account_dependencies(
            &mut plan,
            &id,
            file.state,
            file.owner.as_ref(),
            file.acl.as_ref(),
            &accounts,
        )?;
        if let Some((parent, parent_state)) = file
            .path
            .ancestors()
            .skip(1)
            .find_map(|parent| directory_states.get_key_value(parent))
        {
            plan.add_managed_parent_dependency(&id, &file.path, file.state, parent, *parent_state)?;
        }
    }
    for resource in unavailable_files {
        plan.insert(resource)?;
    }
    let on_change = super::on_change::plans(
        config,
        &files,
        &directories,
        super::managed_files::ApplyBatches::PerPhase,
        include_on_change,
    )?;
    let on_change = insert_on_change(&mut plan, on_change)?;
    let builtin_packages = super::packages_from_config(config)?
        .into_iter()
        .filter(|packages| !packages.manager.is_plugin())
        .flat_map(|packages| {
            let manager = packages.manager.name().to_string();
            packages.requests.into_iter().map(move |request| {
                ResourceId::new("package", format!("{manager}:{}", request.name))
            })
        })
        .collect::<Vec<_>>();
    plan.add_file_phase_ordering(&builtin_packages)?;
    let service_dependencies = plan
        .ids()
        .filter(|id| match id.kind.as_str() {
            // plugin packages run after services, so services never wait for them
            "package" => builtin_packages.contains(id),
            "file" | "directory" => true,
            _ => false,
        })
        .cloned()
        .collect::<Vec<_>>();
    let mut environment = vec![];
    if include_windows_environment {
        for resource in
            super::windows_environment::plans(&super::windows_environment::from_config(config)?)
        {
            let id = resource.id.clone();
            plan.insert(resource)?;
            for predecessor in service_dependencies.iter().chain(&on_change) {
                plan.add_ordering(&id, predecessor.clone())?;
            }
            environment.push(id);
        }
    }
    let plugin_plans =
        super::plugin_services::plans_with_notifications(&plugin_services, &notified_services);
    // the firewall and Compose projects do not wait for these, which are applied last
    let plugin_service_ids = plugin_plans
        .iter()
        .map(|resource| resource.id.clone())
        .collect::<std::collections::HashSet<_>>();
    for resource in super::services::plans_with_notifications(&services, &notified_services)
        .into_iter()
        .chain(plugin_plans)
    {
        let id = resource.id.clone();
        plan.insert(resource)?;
        for variable in &environment {
            plan.add_ordering(&id, variable.clone())?;
        }
        for dependency in &service_dependencies {
            plan.add_dependency(&id, dependency.clone())?;
        }
        for command in &on_change {
            plan.add_ordering(&id, command.clone())?;
        }
    }
    let user_service_requests = super::user_services::requests_from_config(config)?;
    for status in super::user_services::status(&user_service_requests).await? {
        let resource = status.plan();
        let id = resource.id.clone();
        plan.insert(resource)?;
        for predecessor in on_change.iter().chain(&environment) {
            plan.add_ordering(&id, predecessor.clone())?;
        }
    }
    let firewall = if include_firewall {
        super::firewall::prepare_request_from_config(config)?
    } else {
        None
    };
    let mut firewall_policy = None;
    if let Some(mut firewall) = firewall {
        super::firewall::inspect_request(&mut firewall)?;
        let dependencies = plan
            .ids()
            .filter(|id| match id.kind.as_str() {
                "package" => builtin_packages.contains(id),
                "file" | "directory" => true,
                "service" => !plugin_service_ids.contains(id),
                _ => false,
            })
            .cloned()
            .collect::<Vec<_>>();
        let firewall_resources = firewall.plans();
        for resource in firewall_resources {
            plan.insert(resource)?;
        }
        let policy_id = firewall.policy_id();
        firewall_policy = Some(policy_id.clone());
        let rule_ids = plan
            .ids()
            .filter(|id| id.kind == "firewall-rule")
            .cloned()
            .collect::<Vec<_>>();
        for rule_id in &rule_ids {
            for dependency in &dependencies {
                plan.add_dependency(rule_id, dependency.clone())?;
            }
            for command in &on_change {
                plan.add_ordering(rule_id, command.clone())?;
            }
            // Backends apply allow rules before activating default-deny policy.
            plan.add_dependency(&policy_id, rule_id.clone())?;
        }
        for dependency in &dependencies {
            plan.add_dependency(&policy_id, dependency.clone())?;
        }
        for command in &on_change {
            plan.add_ordering(&policy_id, command.clone())?;
        }
    }
    let mut compose = super::compose::prepare_requests_from_config(config)?;
    if inspect_compose {
        super::compose::inspect_requests(config, secrets, &mut compose);
    }
    for request in &compose {
        let mut dependencies = request
            .path_dependencies()
            .iter()
            .filter(|dependency| plan.contains(dependency))
            .cloned()
            .collect::<IndexSet<_>>();
        if let Some(firewall) = &firewall_policy
            && plan.contains(firewall)
        {
            dependencies.insert(firewall.clone());
        }
        for dependency in request.explicit_dependencies() {
            if !plan.contains(dependency) {
                // nothing is waited for on a resource that `skip = true` leaves out
                if is_skipped_resource(config, dependency)? {
                    continue;
                }
                bail!(
                    "bootstrap compose project '{}' depends on missing resource '{}'",
                    request.name,
                    dependency
                );
            }
            dependencies.insert(dependency.clone());
        }
        let dependency_changed = dependencies.iter().any(|dependency| {
            plan.get(dependency).is_some_and(|resource| {
                matches!(
                    resource.action,
                    ResourceAction::Create | ResourceAction::Update | ResourceAction::Remove
                )
            })
        });
        let resource = request.plan_with_dependency_change(dependency_changed);
        let id = resource.id.clone();
        plan.insert(resource)?;
        for dependency in dependencies {
            plan.add_dependency(&id, dependency)?;
        }
        for command in &on_change {
            plan.add_ordering(&id, command.clone())?;
        }
    }
    // macOS power settings, and the host checks bootstrap cannot converge,
    // which plan as unknown when they fail.
    // A probe that fails plans as unknown, so a dry run that builds this
    // plan reaches the warning bootstrap gives for it instead of stopping.
    if super::power::is_available() {
        let settings = super::power::requests_from_config(config)?;
        match super::power::status(&settings) {
            Ok(statuses) => {
                for status in statuses {
                    plan.insert(status.plan())?;
                }
            }
            Err(err) => {
                for setting in &settings {
                    plan.insert(ResourcePlan::new(
                        ResourceId::new("power", &setting.name),
                        format!("unknown ({err})"),
                        setting.value.to_string(),
                        ResourceAction::Unknown,
                    ))?;
                }
            }
        }
    }
    let checks = super::expect::from_config(config)?;
    if super::expect::is_available() && !checks.is_empty() {
        match super::expect::status(&checks) {
            Ok(statuses) => {
                for status in statuses {
                    plan.insert(status.plan())?;
                }
            }
            Err(err) => {
                for (name, expected) in super::expect::expected(&checks) {
                    plan.insert(ResourcePlan::new(
                        ResourceId::new("expect", name),
                        format!("unknown ({err})"),
                        expected,
                        ResourceAction::Unknown,
                    ))?;
                }
            }
        }
    }
    // Spotlight indexing. A probe that fails plans as unknown, so a dry run
    // that builds this plan reaches the warning bootstrap gives for it
    // instead of stopping.
    if super::spotlight::is_available()
        && let Some(indexing) = super::spotlight::indexing_from_config(config)?
    {
        match super::spotlight::status(indexing) {
            Ok(status) => plan.insert(status.plan())?,
            Err(err) => plan.insert(ResourcePlan::new(
                super::spotlight::resource_id(),
                format!("unknown ({err})"),
                super::spotlight::on_off(indexing),
                ResourceAction::Unknown,
            ))?,
        }
    }
    // Validate dependency references and cycles even when callers only need JSON.
    plan.output()?;
    Ok(plan)
}

/// Add the `on_change` commands that are due, each after every file and
/// directory of its phase and after the commands before it.
fn insert_on_change(
    plan: &mut BootstrapPlan,
    commands: Vec<ResourcePlan>,
) -> Result<Vec<ResourceId>> {
    let mut ids: Vec<ResourceId> = vec![];
    for command in commands {
        let id = command.id.clone();
        let earlier = plan
            .values()
            .filter(|resource| resource.phase == command.phase)
            .filter(|resource| !command.depends_on.contains(&resource.id))
            .filter(|resource| {
                matches!(
                    resource.id.kind.as_str(),
                    "file" | "directory" | ON_CHANGE_KIND
                )
            })
            .map(|resource| resource.id.clone())
            .collect::<Vec<_>>();
        plan.insert(command)?;
        for resource in earlier {
            plan.add_ordering(&id, resource)?;
        }
        ids.push(id);
    }
    Ok(ids)
}

/// Add the `[bootstrap.repos]` repositories and, when `hooks_enabled`, the
/// `[bootstrap.hooks]` commands, which `plan` leaves out because they read
/// the network or run arbitrary commands rather than inspect local state.
///
/// Hooks are ordered as a bootstrap run executes them: by phase, then in
/// declaration order, with packages between the `packages` hooks and
/// repositories between the `repos` hooks.
pub async fn add_repos_and_hooks(
    plan: &mut BootstrapPlan,
    config: &Config,
    hooks_enabled: bool,
) -> Result<()> {
    use super::hooks::BootstrapHookPhase;
    use strum::IntoEnumIterator;

    // plugin packages run after tools, so they neither precede repos nor the
    // `post-packages` hook
    let builtin_packages = super::packages_from_config(config)?
        .into_iter()
        .filter(|packages| !packages.manager.is_plugin())
        .flat_map(|packages| {
            let manager = packages.manager.name().to_string();
            packages.requests.into_iter().map(move |request| {
                ResourceId::new("package", format!("{manager}:{}", request.name))
            })
        })
        .collect::<std::collections::HashSet<_>>();
    let packages = plan
        .ids()
        .filter(|id| builtin_packages.contains(id))
        .cloned()
        .collect::<Vec<_>>();
    // user services with `requires_tools` and the services of plugins run after tools and plugin
    // packages
    let late_names = super::user_services::requests_from_config(config)?
        .into_iter()
        .filter(|request| request.requires_tools)
        .map(|request| ResourceId::new("user-service", request.name))
        .chain(
            super::plugin_services::requests_from_config(config)?
                .into_iter()
                .map(|request| ResourceId::new("service", request.name)),
        )
        .collect::<std::collections::HashSet<_>>();
    let late = plan
        .ids()
        .filter(|id| late_names.contains(id))
        .cloned()
        .collect::<Vec<_>>();
    // macOS power settings, host checks, and Spotlight indexing run in the
    // defaults step, after repos and dotfiles, between the `defaults` hooks
    let is_macos_host =
        |id: &ResourceId| matches!(id.kind.as_str(), "power" | "expect" | "spotlight");
    let macos_host = plan
        .ids()
        .filter(|id| is_macos_host(id))
        .cloned()
        .collect::<Vec<_>>();
    // accounts, files, services, the firewall, and Compose all run before repos
    let earlier = plan
        .ids()
        .filter(|id| id.kind != "package" || builtin_packages.contains(id))
        .filter(|id| !late_names.contains(id))
        .filter(|id| !is_macos_host(id))
        .cloned()
        .collect::<Vec<_>>();
    // post-package files, services, the firewall, and Compose follow the
    // `post-packages` hook
    let after_packages_hook = plan
        .ids()
        .filter(|id| {
            matches!(
                id.kind.as_str(),
                "service"
                    | "user-service"
                    | "firewall"
                    | "firewall-rule"
                    | "compose"
                    | super::windows_environment::VARIABLE
                    | super::windows_environment::PATH_ENTRY
            ) && !late_names.contains(id)
                || plan.get(id).is_some_and(|r| {
                    r.phase == Some(mise_bootstrap::ManagedFilePhase::PostPackages)
                })
        })
        .cloned()
        .collect::<Vec<_>>();
    // bootstrap defers the `post-packages` hook until plugin packages finish
    // only for plugin managers that are enabled by `system_packages.managers`
    let mut enabled_plugin_packages = super::packages_from_config(config)?
        .into_iter()
        .filter(|packages| packages.manager.is_plugin() && !packages.disabled)
        .any(|packages| !packages.requests.is_empty());
    enabled_plugin_packages |= !super::pending_plugin_packages_from_config(config).is_empty();
    let defer_post_packages = enabled_plugin_packages;
    let requests = super::repos_from_config(config);
    let mut repos = vec![];
    for status in super::repos::status(&requests).await? {
        let resource = repo_plan(&status);
        repos.push(resource.id.clone());
        plan.insert(resource)?;
    }
    for repo in &repos {
        for resource in &earlier {
            order_after(plan, repo, resource)?;
        }
    }
    for resource in &macos_host {
        for predecessor in earlier.iter().chain(&repos) {
            order_after(plan, resource, predecessor)?;
        }
    }
    // plugin packages run after tools, so after everything planned here
    let plugin_packages = plan
        .ids()
        .filter(|id| id.kind == "package" && !builtin_packages.contains(id))
        .cloned()
        .collect::<Vec<_>>();
    for package in &plugin_packages {
        for resource in earlier.iter().chain(&repos).chain(&macos_host) {
            order_after(plan, package, resource)?;
        }
    }
    for service in &late {
        for resource in earlier
            .iter()
            .chain(&repos)
            .chain(&macos_host)
            .chain(&plugin_packages)
        {
            order_after(plan, service, resource)?;
        }
    }
    if !hooks_enabled {
        return Ok(());
    }
    // every package, plugin ones included, follows the `pre-packages` hooks
    let all_packages = packages
        .iter()
        .chain(&plugin_packages)
        .cloned()
        .collect::<Vec<_>>();
    let hooks = super::hooks_from_config(config);
    let mut previous: Option<ResourceId> = None;
    // resources the next hook to run must follow
    let mut pending: Vec<ResourceId> = vec![];
    let mut phases = BootstrapHookPhase::iter()
        .filter(|phase| !(defer_post_packages && *phase == BootstrapHookPhase::PostPackages))
        .collect::<Vec<_>>();
    if defer_post_packages {
        // it runs after plugin packages, just before the `final` hook
        let at = phases
            .iter()
            .position(|phase| *phase == BootstrapHookPhase::Final)
            .unwrap_or(phases.len());
        phases.insert(at, BootstrapHookPhase::PostPackages);
    }
    for phase in phases {
        let before_phase = previous.clone();
        match phase {
            BootstrapHookPhase::PostPackages if defer_post_packages => {
                // plugin packages install after every hook of the earlier phases
                if let Some(last) = &previous {
                    for package in &plugin_packages {
                        order_after(plan, package, last)?;
                    }
                }
                pending.extend(
                    plan.ids()
                        .filter(|id| id.kind != "hook" && !late_names.contains(id))
                        .cloned(),
                );
            }
            BootstrapHookPhase::PostPackages => pending.extend(packages.iter().cloned()),
            BootstrapHookPhase::PreRepos => pending.extend(earlier.iter().cloned()),
            BootstrapHookPhase::PostRepos => pending.extend(repos.iter().cloned()),
            BootstrapHookPhase::PostDefaults => pending.extend(macos_host.iter().cloned()),
            BootstrapHookPhase::Final => {
                // late user services run after every earlier hook
                if let Some(last) = &previous {
                    for service in &late {
                        order_after(plan, service, last)?;
                    }
                }
                pending.extend(late.iter().cloned());
            }
            _ => {}
        }
        let mut index = 0;
        for hook in hooks.iter().filter(|hook| hook.phase == phase) {
            index += 1;
            let name = phase.to_string();
            let id = ResourceId::new("hook", format!("{name}:{index}"));
            plan.insert(
                ResourcePlan::new(
                    id.clone(),
                    "not run",
                    super::hooks::planned_command(&hook.run, hook.as_root),
                    ResourceAction::Run,
                )
                .with_hook_phase(name),
            )?;
            if let Some(previous) = previous.take() {
                plan.add_ordering(&id, previous)?;
            }
            for anchor in pending.drain(..) {
                plan.add_ordering(&id, anchor)?;
            }
            previous = Some(id);
        }
        // packages and repos run after the hooks of their `pre-` phase
        let targets: &[ResourceId] = match phase {
            BootstrapHookPhase::PrePackages => &all_packages,
            BootstrapHookPhase::PreRepos => &repos,
            _ => &[],
        };
        // the defaults step follows every hook up to `pre-defaults`, whether
        // or not a `pre-defaults` hook is declared
        if phase == BootstrapHookPhase::PreDefaults
            && let Some(last) = &previous
        {
            for resource in &macos_host {
                order_after(plan, resource, last)?;
            }
        }
        if let Some(last) = previous
            .as_ref()
            .filter(|last| Some(*last) != before_phase.as_ref())
        {
            for target in targets {
                plan.add_ordering(target, last.clone())?;
            }
            if phase == BootstrapHookPhase::PostPackages {
                if !defer_post_packages {
                    for target in &after_packages_hook {
                        order_after(plan, target, last)?;
                    }
                }
                for service in &late {
                    order_after(plan, service, last)?;
                }
            }
        }
    }
    Ok(())
}

/// Order `resource` after `predecessor` unless `predecessor` already waits on
/// `resource`, which an explicit dependency may declare.
fn order_after(
    plan: &mut BootstrapPlan,
    resource: &ResourceId,
    predecessor: &ResourceId,
) -> Result<()> {
    if plan.waits_on(predecessor, resource) {
        return Ok(());
    }
    plan.add_ordering(resource, predecessor.clone())
}

fn repo_plan(status: &super::repos::RepoStatus) -> ResourcePlan {
    use super::repos::RepoState;

    let request = &status.request;
    // the plan is printed, so keep URL credentials out of it
    let url = mise_util::redactions::redact_url_credentials_in_arg(&request.url);
    let desired = match &request.git_ref {
        Some(git_ref) => format!("{url} at {git_ref}"),
        None => url.into_owned(),
    };
    let (current, action) = match &status.state {
        RepoState::Current => ("current".to_string(), ResourceAction::Noop),
        RepoState::Missing => ("missing".to_string(), ResourceAction::Create),
        RepoState::Differs => {
            let current = match (&status.current_ref, &status.current_sha) {
                (Some(git_ref), _) => git_ref.clone(),
                (None, Some(sha)) => sha.chars().take(12).collect(),
                (None, None) => "differs".to_string(),
            };
            (current, ResourceAction::Update)
        }
        // Bootstrap refuses these unless `--skip-dirty` leaves the repo alone,
        // so the plan cannot say what a run would do.
        RepoState::Dirty => ("dirty (local changes)".to_string(), ResourceAction::Unknown),
        RepoState::Conflict(reason) => (format!("conflict ({reason})"), ResourceAction::Unknown),
    };
    ResourcePlan::new(
        ResourceId::new("repo", request.path.to_string_lossy()),
        current,
        desired,
        action,
    )
}

fn desired_package(request: &super::packages::PackageRequest) -> String {
    if request.desired == super::packages::PackageDesiredState::Absent {
        return "absent".to_string();
    }
    request
        .version
        .as_ref()
        .map(|version| format!("installed ({version})"))
        .unwrap_or_else(|| "installed (any version)".to_string())
}

fn package_resource_state(
    state: PackageState,
    request: &PackageRequest,
    supports_version_pins: bool,
    supports_remove: bool,
) -> (String, ResourceAction) {
    if request.desired == super::packages::PackageDesiredState::Absent {
        return match state {
            PackageState::Missing => ("absent".to_string(), ResourceAction::Noop),
            #[cfg(unix)]
            PackageState::Unavailable { reason, .. } => {
                (format!("skipped ({reason})"), ResourceAction::Unknown)
            }
            PackageState::Unresolved { reason } => {
                (format!("error ({reason})"), ResourceAction::Unknown)
            }
            PackageState::Installed { version }
            | PackageState::NeedsRepair { installed: version }
            | PackageState::VersionMismatch { installed: version } => (
                format!("installed ({version})"),
                if supports_remove {
                    ResourceAction::Remove
                } else {
                    ResourceAction::Unknown
                },
            ),
            #[cfg(unix)]
            PackageState::InstalledAutoUpdates { version }
            | PackageState::OptionsMismatch { installed: version } => (
                format!("installed ({version})"),
                if supports_remove {
                    ResourceAction::Remove
                } else {
                    ResourceAction::Unknown
                },
            ),
        };
    }
    let unsupported_pin = request.version.is_some() && !supports_version_pins;
    match state {
        PackageState::Installed { version } => {
            (format!("installed ({version})"), ResourceAction::Noop)
        }
        #[cfg(unix)]
        PackageState::InstalledAutoUpdates { version } => {
            (format!("installed ({version})"), ResourceAction::Noop)
        }
        PackageState::Missing if unsupported_pin => (
            "missing (manager cannot install pinned versions)".to_string(),
            ResourceAction::Unknown,
        ),
        PackageState::Missing => ("missing".to_string(), ResourceAction::Create),
        PackageState::NeedsRepair { installed } => (
            format!("{installed} (needs repair)"),
            ResourceAction::Update,
        ),
        PackageState::VersionMismatch { installed } if unsupported_pin => (
            format!("{installed} (manager cannot install pinned versions)"),
            ResourceAction::Unknown,
        ),
        PackageState::VersionMismatch { installed } => (installed, ResourceAction::Update),
        #[cfg(unix)]
        PackageState::OptionsMismatch { installed } => (
            format!("{installed} (built with other options)"),
            ResourceAction::Update,
        ),
        #[cfg(unix)]
        PackageState::Unavailable { reason, .. } => {
            (format!("skipped ({reason})"), ResourceAction::Unknown)
        }
        PackageState::Unresolved { reason } => {
            (format!("error ({reason})"), ResourceAction::Unknown)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package_request(version: Option<&str>) -> PackageRequest {
        PackageRequest {
            name: "example".to_string(),
            version: version.map(str::to_string),
            tap_url: None,
            desired: crate::packages::PackageDesiredState::Present,
        }
    }

    #[test]
    fn unpinnable_missing_and_mismatched_packages_are_unknown() {
        let request = package_request(Some("1.2.3"));

        for state in [
            PackageState::Missing,
            PackageState::VersionMismatch {
                installed: "1.0.0".to_string(),
            },
        ] {
            let (current, action) = package_resource_state(state, &request, false, false);
            assert_eq!(action, ResourceAction::Unknown);
            assert!(current.contains("cannot install pinned versions"));
        }
    }

    #[test]
    fn unpinnable_package_repair_remains_actionable() {
        let request = package_request(Some("1.2.3"));
        let (_, action) = package_resource_state(
            PackageState::NeedsRepair {
                installed: "1.2.3".to_string(),
            },
            &request,
            false,
            false,
        );

        assert_eq!(action, ResourceAction::Update);
    }

    #[test]
    fn managers_with_pin_support_plan_missing_and_mismatched_packages() {
        let request = package_request(Some("1.2.3"));
        let (_, missing_action) =
            package_resource_state(PackageState::Missing, &request, true, false);
        let (_, mismatch_action) = package_resource_state(
            PackageState::VersionMismatch {
                installed: "1.0.0".to_string(),
            },
            &request,
            true,
            false,
        );

        assert_eq!(missing_action, ResourceAction::Create);
        assert_eq!(mismatch_action, ResourceAction::Update);
    }

    #[test]
    fn absent_package_plans_removal_only_when_supported() {
        let mut request = package_request(None);
        request.desired = crate::packages::PackageDesiredState::Absent;
        let (_, absent_action) =
            package_resource_state(PackageState::Missing, &request, false, true);
        let (_, remove_action) = package_resource_state(
            PackageState::Installed {
                version: "1.0.0".to_string(),
            },
            &request,
            false,
            true,
        );
        let (_, unsupported_action) = package_resource_state(
            PackageState::Installed {
                version: "1.0.0".to_string(),
            },
            &request,
            false,
            false,
        );

        assert_eq!(absent_action, ResourceAction::Noop);
        assert_eq!(remove_action, ResourceAction::Remove);
        assert_eq!(unsupported_action, ResourceAction::Unknown);
    }
}
