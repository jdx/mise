//! Bootstrap service declarations that are parsed the same way on every
//! platform. `services` (Linux), `services_windows` and `services_unsupported`
//! re-export these.

use std::path::Path;

use indexmap::{IndexMap, IndexSet};
use jdx_err::{Result, bail, err};
use mise_util::platform::os_selectors_match;

use crate::host::{Config, ConfigMap};
use crate::resources::{ResourceId, ResourceOrigin};
use crate::services::ServiceRequest;
pub use mise_config::services_common::{
    ServiceChangeAction, ServiceRestart, ServiceScope, ServiceState, ServiceTomlConfig,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServiceNotifications {
    pub(super) sources: IndexMap<String, IndexSet<ResourceId>>,
}

impl ServiceNotifications {
    pub fn extend(&mut self, other: Self) {
        for (service, sources) in other.sources {
            self.sources.entry(service).or_default().extend(sources);
        }
    }

    pub(crate) fn notify_file(&mut self, path: &Path, services: &[String]) {
        self.notify(ResourceId::new("file", path.to_string_lossy()), services);
    }

    pub(crate) fn notify_directory(&mut self, path: &Path, services: &[String]) {
        self.notify(
            ResourceId::new("directory", path.to_string_lossy()),
            services,
        );
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, service: &str) -> bool {
        self.sources.contains_key(service)
    }

    fn notify(&mut self, source: ResourceId, services: &[String]) {
        for service in services {
            self.sources
                .entry(service.clone())
                .or_default()
                .insert(source.clone());
        }
    }
}

/// System service changes that wait for their `restart_when` check, which
/// applying system services hands back instead of waiting for. Call
/// [`GatedServices::wait`] once the changes that need no check, user services
/// included, are applied, so that a busy system service holds none of them up.
#[must_use = "the gated system services are applied only by `wait`"]
#[derive(Default)]
pub struct GatedServices {
    pub(crate) wait: Option<Box<dyn FnOnce() -> Result<()> + Send>>,
}

impl GatedServices {
    /// Report only the system services' outcome, before `wait_after` combines
    /// it with the user services' result. With no pending restart, the
    /// system work is already complete.
    pub fn on_complete(mut self, report: impl FnOnce(bool) + Send + 'static) -> Self {
        if let Some(wait) = self.wait.take() {
            self.wait = Some(Box::new(move || {
                let result = wait();
                report(result.is_ok());
                result
            }));
        } else {
            report(true);
        }
        self
    }

    /// These and `other`'s, whose checks are waited for at the same time.
    pub fn and(self, other: Self) -> Self {
        let (first, second) = match (self.wait, other.wait) {
            (Some(first), Some(second)) => (first, second),
            (wait, None) | (None, wait) => return Self { wait },
        };
        Self {
            wait: Some(Box::new(move || {
                std::thread::scope(|scope| {
                    let second = scope.spawn(second);
                    let first = first();
                    let second = second
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                    match (first, second) {
                        (Err(first), Err(second)) => Err(err!("{first:#}\n{second:#}")),
                        (first, second) => first.and(second),
                    }
                })
            })),
        }
    }

    /// Wait for each gated service's check and apply it once its check
    /// passes. Fails after the others when a check with `on_timeout = "fail"`
    /// times out.
    pub fn wait(self) -> Result<()> {
        self.wait.map_or(Ok(()), |wait| wait())
    }

    /// Wait for the gated services as [`wait`](Self::wait) does, after
    /// `before`, the user services, was applied, and return `before`'s error
    /// first. The gated services are waited for even when `before` failed:
    /// a restart that a managed file's `notify` asked for is not asked for
    /// again by a later run. A failure is reported as soon as it happens, so
    /// the wait does not hide it.
    pub fn wait_after<T>(self, before: Result<T>) -> Result<T> {
        let Some(wait) = self.wait else {
            return before;
        };
        if let Err(err) = &before {
            warn!(
                "services: {err:#}; system services that wait for restart_when are applied first, \
                 then this error is reported"
            );
        }
        let waited = wait();
        match (before, waited) {
            (Ok(value), waited) => waited.map(|()| value),
            (Err(err), Ok(())) => Err(err),
            (Err(err), Err(waited)) => {
                warn!("{waited:#}");
                Err(err)
            }
        }
    }
}

/// Reject the settings that contradict `masked = true`.
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn validate_masked(name: &str, config: &ServiceTomlConfig) -> Result<()> {
    if config.masked && config.state == ServiceState::Running {
        bail!("bootstrap service '{name}' cannot be both masked and running");
    }
    if config.masked && config.state == ServiceState::Unchanged {
        bail!(
            "bootstrap service '{name}' cannot be both masked and `state = \"unchanged\"`, because masking stops the unit; set `state = \"stopped\"`"
        );
    }
    if config.masked && config.enabled() {
        bail!("bootstrap service '{name}' cannot be both masked and enabled");
    }
    Ok(())
}

/// The system-scope entries of `[bootstrap.services]`, validated: fields that
/// only apply to user services are rejected here so a typo in `scope` cannot
/// silently turn a user service into a lookup of a system unit.
pub(crate) fn compose_system_declarations(
    config: &Config,
) -> Result<IndexMap<String, (ServiceTomlConfig, ResourceOrigin)>> {
    let mut out = IndexMap::new();
    for (name, (declaration, origin)) in compose_declarations(config)? {
        // `plugin_services` has those of plugins
        if declaration.scope() != ServiceScope::System
            || declaration.plugin_service(&name).is_some()
        {
            continue;
        }
        let user_only = declaration.user_only_fields();
        if !user_only.is_empty() {
            bail!(
                "bootstrap service '{name}' sets {}, which only applies to `scope = \"user\"` services",
                user_only.join(", ")
            );
        }
        out.insert(name, (declaration, origin));
    }
    Ok(out)
}

/// The `scope = "user"` entries that manage a unit already present in the systemd user manager
/// instead of defining a service: fields that configure a definition are rejected, since there
/// is none to configure.
pub(crate) fn compose_existing_user_unit_declarations(
    config: &Config,
) -> Result<IndexMap<String, (ServiceTomlConfig, ResourceOrigin)>> {
    let mut out = IndexMap::new();
    for (name, (declaration, origin)) in compose_declarations(config)? {
        if !declaration.adopts_existing_unit() {
            continue;
        }
        let defined = declaration.user_only_fields();
        if !defined.is_empty() {
            bail!(
                "bootstrap service '{name}' sets {} without `command` or `builtin`, so it manages an existing systemd user unit, which has no definition for mise to change; set `command` to define the service",
                defined.join(", ")
            );
        }
        out.insert(name, (declaration, origin));
    }
    Ok(out)
}

/// The user-scope entries of `[bootstrap.services]` that mise defines.
pub fn compose_user_declarations(
    config: &Config,
) -> Result<IndexMap<String, (ServiceTomlConfig, ResourceOrigin)>> {
    Ok(compose_declarations(config)?
        .into_iter()
        .filter(|(_, (declaration, _))| {
            declaration.scope() == ServiceScope::User && !declaration.adopts_existing_unit()
        })
        .collect())
}

/// Names of every user-scope service, for notification validation.
pub fn user_service_names(config: &Config) -> Result<Vec<String>> {
    Ok(compose_declarations(config)?
        .into_iter()
        .filter(|(_, (declaration, _))| declaration.scope() == ServiceScope::User)
        .map(|(name, _)| name)
        .collect())
}

/// `[bootstrap.services]` from every config map, rejecting redeclarations that
/// disagree.
pub(crate) fn compose_declarations(
    config: &Config,
) -> Result<IndexMap<String, (ServiceTomlConfig, ResourceOrigin)>> {
    let declarations = raw_declarations(config, |_| None)?;
    #[cfg(target_os = "linux")]
    {
        let mut declarations = declarations;
        let mut units = if declarations
            .values()
            .any(|(service, _)| service.scope() == ServiceScope::User)
        {
            crate::raw_systemd_units(config)
        } else {
            vec![]
        };
        crate::services::share_required_paths(&mut declarations, &mut units);
        Ok(declarations)
    }
    #[cfg(not(target_os = "linux"))]
    Ok(declarations)
}

pub(crate) type Declaration = (String, (ServiceTomlConfig, ResourceOrigin));

pub(crate) fn raw_declarations(
    config: &Config,
    select: impl FnOnce(&[Declaration]) -> Option<IndexSet<String>>,
) -> Result<IndexMap<String, (ServiceTomlConfig, ResourceOrigin)>> {
    let mut composed: IndexMap<String, (ServiceTomlConfig, ResourceOrigin)> = IndexMap::new();
    let declarations = config
        .bootstrap_config_maps()
        .into_iter()
        .flat_map(|files| services_from_config_files(&files))
        .filter(|(name, (service, _))| {
            let supported = os_selectors_match(&service.os);
            if !supported {
                debug!("[bootstrap.services]: skipping '{name}', not enabled for this platform");
            }
            supported && !service.skip
        })
        .collect::<Vec<_>>();
    // Select names first. A conflicting declaration of a selected name
    // must still be checked even if it has a different scope or no paths.
    let selected = select(&declarations);
    for (name, declaration) in declarations {
        if selected
            .as_ref()
            .is_some_and(|names| !names.contains(&name))
        {
            continue;
        }
        if let Some(existing) = composed.get(&name) {
            if existing.0.is_same_as(&declaration.0, &name) {
                continue;
            }
            bail!(
                "conflicting bootstrap service declarations for {name}\n\n  first:\n    {}\n\n  second:\n    {}",
                existing.1.conflict_description(),
                declaration.1.conflict_description(),
            );
        }
        composed.insert(name, declaration);
    }
    Ok(composed)
}

/// Names that `skip = true` or `os` leaves out and no other config map declares.
pub(crate) fn skipped_service_names(config: &Config) -> std::collections::HashSet<String> {
    let mut skipped = std::collections::HashSet::new();
    let mut declared = std::collections::HashSet::new();
    for config_files in config.bootstrap_config_maps() {
        for (name, (service, _)) in services_from_config_files(&config_files) {
            if service.skip || !os_selectors_match(&service.os) {
                skipped.insert(name);
            } else {
                declared.insert(name);
            }
        }
    }
    skipped.retain(|name| !declared.contains(name));
    skipped
}

/// Remove each `skip = true` whose `os` leaves out this machine, so that it does not hide the
/// entry below it. Packages do the same. Any other entry replaces the one below it everywhere.
pub(crate) fn drop_skips_for_other_platforms(services: &mut IndexMap<String, ServiceTomlConfig>) {
    services.retain(|_, service| !service.skip || os_selectors_match(&service.os));
}

fn services_from_config_files(
    config_files: &ConfigMap,
) -> IndexMap<String, (ServiceTomlConfig, ResourceOrigin)> {
    let mut merged = IndexMap::new();
    for (path, cf) in config_files {
        if let Some(bootstrap) = cf.bootstrap_config() {
            let origin = ResourceOrigin {
                config: path.clone(),
                config_root: cf.config_root(),
                environment: crate::host::environments_for_config_path(path),
                source: None,
            };
            let mut services = bootstrap.services;
            drop_skips_for_other_platforms(&mut services);
            for (name, service) in services {
                merged
                    .entry(name)
                    .or_insert_with(|| (service, origin.clone()));
            }
        }
    }
    merged
}

pub fn validate_notifications(
    files: &[super::managed_files::ManagedFileRequest],
    directories: &[super::managed_files::ManagedDirectoryRequest],
    services: &[ServiceRequest],
    plugin_services: &[crate::plugin_services::PluginServiceRequest],
    user_services: &[String],
) -> Result<()> {
    let configured = services
        .iter()
        .map(|service| service.name.as_str())
        .chain(plugin_services.iter().map(|service| service.name.as_str()))
        .collect::<IndexSet<_>>();
    for (resource, notification) in files
        .iter()
        .flat_map(|file| {
            file.notify
                .iter()
                .map(move |notification| (file.path.as_path(), notification))
        })
        .chain(directories.iter().flat_map(|directory| {
            directory
                .notify
                .iter()
                .map(move |notification| (directory.path.as_path(), notification))
        }))
    {
        if user_services.iter().any(|name| name == notification) {
            bail!(
                "managed path '{}' notifies user-scope bootstrap service '{}'; notifications apply to system services and services of plugins only",
                resource.display(),
                notification
            );
        }
        if !configured.contains(notification.as_str()) {
            bail!(
                "managed path '{}' notifies unconfigured bootstrap service '{}'",
                resource.display(),
                notification
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod os_tests {
    use mise_config::bootstrap::BootstrapTomlConfig;

    use super::*;
    use crate::BootstrapMerge;
    use crate::test_host::config_with_files;
    use crate::user_services;

    const HERE: &str = std::env::consts::OS;
    const LOCAL: &str = "/project/mise.toml";
    const GLOBAL: &str = "/home/config.toml";

    fn service(os: &str, command: &str) -> String {
        format!(
            "[bootstrap.services.agent]\nscope = \"user\"\ncommand = \"{command}\"\nos = [\"{os}\"]"
        )
    }

    /// The command of each user service that applies here; the first file is the most local.
    fn commands(files: &[(&str, &str)]) -> Vec<String> {
        let files = files
            .iter()
            .map(|(path, body)| (Path::new(*path), *body))
            .collect::<Vec<_>>();
        user_services::requests_from_config(config_with_files(&files).as_ref())
            .unwrap()
            .into_iter()
            .filter_map(|request| request.command)
            .collect()
    }

    #[test]
    fn a_service_applies_only_where_os_matches() {
        assert_eq!(commands(&[(LOCAL, &service(HERE, "/bin/a"))]), ["/bin/a"]);
        assert!(commands(&[(LOCAL, &service("plan9", "/bin/a"))]).is_empty());
        // one for another platform is not validated
        let other = "[bootstrap.services.\"a b\"]\nbuiltin = \"nope\"\nos = \"plan9\"";
        assert!(commands(&[(LOCAL, other)]).is_empty());
    }

    #[test]
    fn a_system_service_applies_only_where_os_matches() {
        for (os, applies) in [(HERE, true), ("plan9", false)] {
            let body = format!("[bootstrap.services.web]\nos = \"{os}\"");
            let config = config_with_files(&[(Path::new(LOCAL), &body)]);
            let found = compose_system_declarations(config.as_ref()).unwrap();
            assert_eq!(found.contains_key("web"), applies);
            assert_eq!(
                skipped_service_names(config.as_ref()).contains("web"),
                !applies
            );
        }
    }

    #[test]
    fn an_entry_for_another_platform_replaces_the_lower_one_but_its_skip_does_not() {
        let lower = service(HERE, "/bin/lower");
        let higher = service("plan9", "/bin/higher");
        let skip = |os: &str| format!("[bootstrap.services.agent]\nskip = true\nos = \"{os}\"");
        assert!(commands(&[(LOCAL, &higher), (GLOBAL, &lower)]).is_empty());
        assert!(commands(&[(LOCAL, &skip(HERE)), (GLOBAL, &lower)]).is_empty());
        assert_eq!(
            commands(&[(LOCAL, &skip("plan9")), (GLOBAL, &lower)]),
            ["/bin/lower"]
        );
    }

    #[test]
    fn a_skip_for_another_platform_keeps_the_service_of_an_included_file() {
        let parse = |toml: &str| toml::from_str::<BootstrapTomlConfig>(toml).unwrap();
        for (os, skip) in [(HERE, true), ("plan9", false)] {
            let mut own = parse(&format!("[services.web]\nskip = true\nos = \"{os}\""));
            own.merge_below(parse("[services.web]\nstate = \"stopped\""));
            assert_eq!(own.services["web"].skip, skip);
        }
    }
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    #[test]
    fn system_completion_is_independent_of_user_service_errors() {
        use std::sync::mpsc;
        let (tx, rx) = mpsc::channel();
        let immediate = GatedServices::default().on_complete(move |ok| tx.send(ok).unwrap());
        assert!(rx.try_recv().unwrap());
        assert!(
            immediate
                .wait_after::<()>(Err(jdx_err::err!("user")))
                .is_err()
        );

        for success in [true, false] {
            let (tx, rx) = mpsc::channel();
            let gated = GatedServices {
                wait: Some(Box::new(move || {
                    if !success {
                        bail!("system");
                    }
                    Ok(())
                })),
            }
            .on_complete(move |ok| tx.send(ok).unwrap());
            assert!(rx.try_recv().is_err());
            let err = gated
                .wait_after::<()>(Err(jdx_err::err!("user")))
                .unwrap_err();
            assert_eq!(err.to_string(), "user");
            assert_eq!(rx.try_recv().unwrap(), success);
        }
    }

    #[test]
    fn gated_services_wait_at_the_same_time() {
        let gated =
            |wait: Box<dyn FnOnce() -> Result<()> + Send>| GatedServices { wait: Some(wait) };
        let (tx, rx) = std::sync::mpsc::channel();
        // the first ends only once the second has run
        gated(Box::new(move || Ok(rx.recv()?)))
            .and(gated(Box::new(move || Ok(tx.send(())?))))
            .wait()
            .unwrap();
        let fails = |text: &'static str| gated(Box::new(move || bail!(text)));
        let err = fails("one").and(fails("two")).wait().unwrap_err();
        assert_eq!(err.to_string(), "one\ntwo");
        assert!(GatedServices::default().and(fails("x")).wait().is_err());
        assert!(fails("x").and(GatedServices::default()).wait().is_err());
    }

    #[test]
    fn merges_notifications_from_both_file_phases() {
        let mut early = ServiceNotifications::default();
        early.notify_file(Path::new("/etc/early"), &["web".into()]);
        let mut late = ServiceNotifications::default();
        late.notify_file(Path::new("/etc/late"), &["web".into(), "worker".into()]);
        early.extend(late);
        assert_eq!(early.sources["web"].len(), 2);
        assert_eq!(early.sources["worker"].len(), 1);
    }
}
