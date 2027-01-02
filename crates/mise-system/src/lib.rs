//! `[bootstrap]` config section: machine-global bootstrapping.
//!
//! This is `[bootstrap.groups]` and `[bootstrap.users]` — declarative Linux
//! accounts — `[bootstrap.services]` — declarative Linux system service
//! lifecycle — `[bootstrap.linux.firewall]` — declarative Linux host
//! firewall policy — `[bootstrap.compose]` — declarative Compose projects —
//! `[bootstrap.packages]` — declarative system packages installed by
//! `mise bootstrap packages apply` — `[bootstrap.files]` and
//! `[bootstrap.directories]` — privileged filesystem resources —
//! `[bootstrap.repos]` — declarative git checkouts — `[dotfiles]` —
//! declarative config files applied by
//! `mise dot apply` — `[bootstrap.mise_shell_activate]`
//! shell activation setup — `[bootstrap.macos.defaults]` — declarative macOS
//! user defaults — `[bootstrap.macos.launchd.agents]` — declarative macOS
//! LaunchAgents — `[bootstrap.macos.launchd.daemons]` — declarative macOS
//! LaunchDaemons — `[bootstrap.linux.systemd.units]` — declarative Linux
//! systemd user services — `[bootstrap.user].login_shell` — and
//! `[bootstrap.hooks]` bootstrap phase hooks.
//! These are intentionally not part of `[tools]`: they're unversioned,
//! machine-global settings and resources, not mise's per-project toolset.

pub use mise_config::bootstrap::{
    BootstrapLinuxSystemdTomlConfig, BootstrapLinuxTomlConfig, BootstrapMacosDefaultsEntry,
    BootstrapMacosLaunchdTomlConfig, BootstrapMacosTomlConfig, BootstrapTomlConfig,
    BootstrapUserTomlConfig, SystemAptTomlConfig, SystemBrewTomlConfig, SystemDnfTomlConfig,
    hook_commands, merge_hook_commands,
};
pub use mise_config::packages::{
    PackageDesiredStateTomlConfig, PackageOptionsTomlConfig, PackageTomlConfig,
    deserialize_package_os,
};
#[macro_use]
mod macros;
use package_config::PackageTomlConfigExt;
#[cfg(test)]
mod test_host;

use std::collections::BTreeMap;
#[cfg(unix)]
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use jdx_err::Result;
use jdx_err::bail;
use serde::Deserialize;

use crate::defaults::{DefaultsRequest, DefaultsScope, DefaultsValue, HostScope, canonical_domain};
use crate::host::{Config, ConfigMap};
use crate::launchd::{LaunchdRequest, LaunchdTomlConfig};
use crate::launchd_daemons::{LaunchdDaemonRequest, LaunchdDaemonTomlConfig};
use crate::packages::{PackageRequest, SystemPackageManager};
use crate::repos::{RepoRequest, RepoTomlConfig};
use crate::shell_activation::{
    ShellActivationMode, ShellActivationRequest, ShellActivationShell, ShellActivationTarget,
};
use crate::systemd::{SystemdRequest, SystemdTomlConfig};
use crate::templating::Templated;
use crate::templating::TemplatedExt;

pub mod account_tools;
#[cfg_attr(windows, path = "accounts_windows.rs")]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    path = "accounts_unsupported.rs"
)]
pub mod accounts;
mod apply_backup;
pub mod bootstrap_user;
pub mod command_line_tools;
pub mod compose;
pub mod copied_dirs;
mod copied_links;
mod created_dirs;
pub mod defaults;
pub mod deps;
pub mod dotfile_groups;
pub mod driver;
pub mod edits;
pub mod expect;
pub mod files;
#[cfg_attr(windows, path = "firewall_windows.rs")]
#[cfg_attr(not(any(target_os = "linux", windows)), path = "firewall_non_linux.rs")]
pub mod firewall;
pub mod git_prerequisites;
pub mod history;
pub mod hooks;
pub mod host;
pub mod host_context;
pub mod host_settings;
pub mod last_applied;
pub mod launchd;
pub mod launchd_daemons;
pub mod login_items;
pub mod login_shell;
#[cfg(target_os = "macos")]
mod macos_acl;
pub mod macos_firewall;
pub mod managed_files;
mod merge_records;
pub mod on_change;
pub mod outdated;
mod package_config;
pub use mise_system_packages as packages;
#[cfg(unix)]
pub use packages::options::{AppDeclaration, AppSpec};
pub use packages::options::{
    ManagerPackageOptions, brew_formula_key, brew_tap_name, validate_app_cask,
    validate_app_declaration,
};
pub mod power;
// Deleted with the cleanup it guards, which lives in `packages::apt_sources`.
pub mod first_run_grant;
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) mod pending_reloads;
pub mod pull;
pub mod remote;
pub mod remote_exec;
pub mod remote_first_run;
pub mod remote_fleet;
pub mod remote_hooks;
pub mod remote_repository;
pub mod remote_rollout;
pub mod remote_status;
pub mod remote_sudo;
pub mod remote_task;
pub mod repeat;
pub mod repos;
pub mod resources;
pub mod restart_gate;
pub(crate) mod scheduled_tasks;
pub mod secrets;
#[cfg(any(target_os = "linux", windows))]
mod service_apply;
pub mod service_exec;
#[cfg_attr(windows, path = "services_windows.rs")]
#[cfg_attr(
    not(any(target_os = "linux", windows)),
    path = "services_unsupported.rs"
)]
pub mod services;
pub mod services_common;
pub mod shell_activation;
pub mod spotlight;
pub mod ssh;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod subordinate_ids;
pub use mise_ui::sudo;
pub mod systemd;
pub mod target_filter;
pub(crate) mod templating;
pub mod tool_path;
pub mod unapply;
mod unit_conflicts;
pub mod user_services;
#[cfg(windows)]
mod windows_accounts;
pub mod windows_environment;
#[cfg(windows)]
mod windows_firewall;
#[cfg(windows)]
mod windows_host;
#[cfg(windows)]
mod windows_lock;
#[cfg(windows)]
mod windows_security;
#[cfg(windows)]
mod windows_service_manager;

/// A `[bootstrap.plugins]` entry and the config file that declares it.
#[derive(Debug, Clone)]
pub struct DeclaredPlugin {
    pub url: String,
    pub version: Option<PluginVersion>,
    pub config: PathBuf,
}

/// The source of each `[bootstrap.plugins]` entry.
pub fn plugins_from_config(config: &Config) -> IndexMap<String, String> {
    plugin_declarations_from_config(config)
        .into_iter()
        .map(|(name, declared)| (name, declared.url))
        .collect()
}

pub fn plugin_declarations_from_config(config: &Config) -> IndexMap<String, DeclaredPlugin> {
    let mut plugins = IndexMap::new();
    for cf in config.config_files().values().rev() {
        if let Some(bootstrap) = cf.bootstrap_config() {
            for (name, plugin) in bootstrap.plugins {
                let declared = DeclaredPlugin {
                    url: plugin.url,
                    version: plugin.version,
                    config: cf.get_path().to_path_buf(),
                };
                plugins.insert(name, declared);
            }
        }
    }
    plugins
}

pub use mise_config::bootstrap::PluginVersion;

pub use mise_config::dotfiles::DotfilesTomlConfig;

/// Put `higher`'s settings over `base`, leaving `base` as one table of dotted keys.
/// `appearance = { blur = .. }` and `"appearance.blur"` are the same setting, so a higher file's
/// value wins however either file spells it. A key that continues another with a dot, such as
/// `"com.example.overlay"` beside `"com.example"`, is a separate setting. An empty table is kept
/// as a value: it declares no key, but replaces a lower value at its path, including in a later
/// merge.
pub fn merge_settings_table(base: &mut toml::Table, higher: toml::Table) {
    let lower = std::mem::take(base);
    let mut insert = |key, value| {
        base.insert(key, value);
    };
    for_each_setting(None, lower, &mut insert);
    for_each_setting(None, higher, &mut insert);
}

fn for_each_setting(
    prefix: Option<&str>,
    table: toml::Table,
    insert: &mut impl FnMut(String, toml::Value),
) {
    for (key, value) in table {
        let key = match prefix {
            Some(prefix) => format!("{prefix}.{key}"),
            None => key,
        };
        match value {
            toml::Value::Table(table) if !table.is_empty() => {
                for_each_setting(Some(&key), table, insert)
            }
            value => {
                insert(key, value);
            }
        }
    }
}

/// Fold every spelling of a plugin name into one section over the lower-priority values.
fn merge_plugin_settings(
    settings: &mut IndexMap<String, toml::Table>,
    id: String,
    mut merged: toml::Table,
    merge: fn(&mut toml::Table, toml::Table),
) {
    settings.retain(|name, table| {
        if plugin_identity(name) != id {
            return true;
        }
        merge(&mut merged, std::mem::take(table));
        false
    });
    settings.insert(id, merged);
}

fn merge_nested_tables(base: &mut toml::Table, higher: toml::Table) {
    for (key, value) in higher {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(lower)), toml::Value::Table(higher)) => {
                merge_nested_tables(lower, higher)
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Combining a file's `[bootstrap]` with the one it includes; it applies mise's macOS-defaults
/// normalization, so it lives here rather than with the type.
pub trait BootstrapMerge {
    fn merge_below(&mut self, lower: Self);
}

impl BootstrapMerge for BootstrapTomlConfig {
    /// Add the entries of `lower`, the `[bootstrap]` of an included file, below
    /// this one's own: a key this file declares keeps its own value, a list gets
    /// the shared entries first, and an unset option takes the shared one.
    fn merge_below(&mut self, lower: Self) {
        fn fill<K: std::hash::Hash + Eq, V>(own: &mut IndexMap<K, V>, lower: IndexMap<K, V>) {
            for (key, value) in lower {
                own.entry(key).or_insert(value);
            }
        }
        fn below<T>(own: &mut Vec<T>, mut lower: Vec<T>) {
            lower.append(own);
            *own = lower;
        }
        fn or<T>(own: &mut Option<T>, lower: Option<T>) {
            if own.is_none() {
                *own = lower;
            }
        }
        or(&mut self.config_roots, lower.config_roots);
        or(&mut self.dotfile_groups, lower.dotfile_groups);
        fill(&mut self.secrets, lower.secrets);
        fill(&mut self.groups, lower.groups);
        fill(&mut self.users, lower.users);
        fill(&mut self.tools, lower.tools);
        or(&mut self.health.os_updates, lower.health.os_updates);
        fill(&mut self.health.checks, lower.health.checks);
        services_common::drop_skips_for_other_platforms(&mut self.services);
        fill(&mut self.services, lower.services);
        fill(&mut self.compose, lower.compose);
        fill(&mut self.plugins, lower.plugins);
        merge_packages_below(self, lower.packages, |_| {});
        fill(&mut self.files, lower.files);
        fill(&mut self.directories, lower.directories);
        fill(&mut self.repos, lower.repos);
        // blocks of the same name both expand, the included one filling in keys below; every
        // block of `lower` ranks below every block already here
        fn ranks(block: &mise_config::repeat::RepeatTomlConfig) -> impl Iterator<Item = u32> + '_ {
            std::iter::once(block.rank).chain(block.included.iter().map(|b| b.rank))
        }
        fn lower_rank(block: &mut mise_config::repeat::RepeatTomlConfig, by: u32) {
            block.rank += by;
            for included in &mut block.included {
                included.rank += by;
            }
        }
        let rank_below = 1 + self.repeat.values().flat_map(ranks).max().unwrap_or(0);
        for (name, mut shared) in lower.repeat {
            lower_rank(&mut shared, rank_below);
            match self.repeat.entry(name) {
                indexmap::map::Entry::Occupied(mut own) => own.get_mut().included.push(shared),
                indexmap::map::Entry::Vacant(slot) => {
                    slot.insert(shared);
                }
            }
        }
        fill(&mut self.apt.sources, lower.apt.sources);
        fill(&mut self.dnf.repos, lower.dnf.repos);
        fill(&mut self.mise_shell_activate, lower.mise_shell_activate);
        // settings tables merge key by key, this file's own values winning, and every spelling
        // of a plugin's name is the same section
        for (plugin, shared) in lower.settings {
            let id = plugin_identity(&plugin);
            // a Git table key is one Git level, and a subsection such as "git@github.com:" may
            // hold dots, so Git keys are not joined at their dots; the built-in host section has
            // fixed keys, and a table where it expects a string stays a table to be rejected
            let merge_settings_table = if id == "git" || id == "host" {
                merge_nested_tables
            } else {
                merge_settings_table
            };
            let mut merged = toml::Table::new();
            merge_settings_table(&mut merged, shared);
            merge_plugin_settings(&mut self.settings, id, merged, merge_settings_table);
        }
        // hooks add up across files, the shared commands running first
        for (phase, shared) in lower.hooks {
            match self.hooks.entry(phase) {
                indexmap::map::Entry::Occupied(mut own) => {
                    if let (Some(shared), Some(own_commands)) =
                        (hook_commands(shared), hook_commands(own.get().clone()))
                    {
                        own.insert(merge_hook_commands(shared, own_commands));
                    }
                }
                indexmap::map::Entry::Vacant(slot) => {
                    slot.insert(shared);
                }
            }
        }

        let remote = lower.remote;
        or(&mut self.remote.source, remote.source);
        or(&mut self.remote.ssh_config, remote.ssh_config);
        or(&mut self.remote.mise_env, remote.mise_env);
        or(&mut self.remote.install_mise, remote.install_mise);
        or(&mut self.remote.copy_links, remote.copy_links);
        below(&mut self.remote.copy_link, remote.copy_link);
        below(&mut self.remote.exclude, remote.exclude);
        fill(&mut self.remote.vars, remote.vars);
        fill(&mut self.remote.hosts, remote.hosts);
        fill(&mut self.remote.forward, remote.forward);
        self.remote.hooks.merge_below(remote.hooks);
        self.remote.rollout = mise_config::remote::RemoteRolloutTomlConfig::merged(
            self.remote.rollout.take(),
            remote.rollout,
        );

        let macos = lower.macos;
        // keys this file sets itself, taken before the shared ones are merged in
        let mut own_keys = IndexMap::new();
        merge_friendly_macos_defaults(&mut own_keys, &self.macos);
        for (domain, entries) in &self.macos.defaults {
            if let toml::Value::Table(entries) = entries {
                for key in entries.keys() {
                    own_keys.insert((domain.clone(), key.clone()), toml::Value::Boolean(true));
                }
            }
        }
        let own_keys: std::collections::HashSet<_> = own_keys
            .into_keys()
            .map(|(domain, key)| (canonical_domain(&domain).to_string(), key))
            .collect();
        fill(&mut self.macos.dock, macos.dock);
        fill(&mut self.macos.finder, macos.finder);
        fill(&mut self.macos.keyboard, macos.keyboard);
        fill(&mut self.macos.trackpad, macos.trackpad);
        // preferences merge per key within a domain, and a shared explicit
        // entry never beats a preference this file sets for the same key
        for (domain, shared) in macos.defaults {
            match (self.macos.defaults.entry(domain), shared) {
                (indexmap::map::Entry::Occupied(mut own), toml::Value::Table(shared)) => {
                    if let toml::Value::Table(own) = own.get_mut() {
                        for (key, value) in shared {
                            own.entry(key).or_insert(value);
                        }
                    }
                }
                (indexmap::map::Entry::Vacant(slot), shared) => {
                    slot.insert(shared);
                }
                _ => {}
            }
        }
        let mut shared_entries = macos.defaults_entries;
        shared_entries.retain(|entry| {
            !(entry.host == HostScope::Any
                && entry.scope == DefaultsScope::User
                && entry.path.is_none()
                && own_keys.contains(&(
                    canonical_domain(&entry.domain).to_string(),
                    entry.key.clone(),
                )))
        });
        below(&mut self.macos.defaults_entries, shared_entries);
        or(&mut self.macos.command_line_tools, macos.command_line_tools);
        fill(&mut self.macos.launchd.agents, macos.launchd.agents);
        self.macos.spotlight.indexing = self.macos.spotlight.indexing.or(macos.spotlight.indexing);
        fill(&mut self.macos.launchd.daemons, macos.launchd.daemons);
        fill(&mut self.macos.power, macos.power);
        self.macos.expect.fill(macos.expect);
        match (&mut self.macos.login_items, macos.login_items) {
            (Some(own), Some(mut lower)) => {
                lower.apps.append(&mut own.apps);
                own.apps = lower.apps;
                own.exclusive = own.exclusive.or(lower.exclusive);
            }
            (own @ None, lower) => *own = lower,
            _ => {}
        }

        or(&mut self.linux.firewall, lower.linux.firewall);
        // the firewall merges key by key, as it does across config files
        self.macos.firewall = match (self.macos.firewall.take(), macos.firewall) {
            (Some(own), Some(lower)) => Some(macos_firewall::merge_toml_config(
                lower,
                own,
                Some(&mise_util::dirs::HOME),
            )),
            (own, lower) => own.or(lower),
        };
        self.windows.firewall = match (self.windows.firewall.take(), lower.windows.firewall) {
            (Some(own), Some(lower)) => Some(lower.merge(own)),
            (own, lower) => own.or(lower),
        };
        let mut environment = lower.windows.environment;
        let own = &self.windows.environment.variables;
        environment.variables.retain(|name, _| {
            !own.keys()
                .any(|own| windows_environment::same_name(own, name))
        });
        fill(
            &mut self.windows.environment.variables,
            environment.variables,
        );
        self.windows.environment.path.extend(environment.path);
        fill(&mut self.linux.systemd.units, lower.linux.systemd.units);
        or(&mut self.user.login_shell, lower.user.login_shell);
        or(&mut self.brew.adopt, lower.brew.adopt);
        or(
            &mut self.brew.homebrew_metadata,
            lower.brew.homebrew_metadata,
        );
        fill(&mut self.brew.taps, lower.brew.taps);
    }
}

/// Packages for one manager, aggregated across the config hierarchy
#[derive(Clone)]
pub struct ManagerPackages {
    pub manager: Arc<dyn SystemPackageManager>,
    pub requests: Vec<PackageRequest>,
    pub options: ManagerPackageOptions,
    /// excluded by the `system_packages.managers` setting — surfaced by
    /// status/doctor (nothing is silently invisible), skipped by install
    /// and the missing-packages hint
    pub disabled: bool,
}

/// Split a `"manager:package"` spec (config key or CLI argument). Only the
/// first `:` separates — apt arch qualifiers ("apt:gcc:arm64") and brew
/// versioned formula names ("brew:postgresql@17") stay part of the package.
pub fn parse_spec(spec: &str) -> jdx_err::Result<(String, String)> {
    match spec.split_once(':') {
        Some((mgr, pkg)) if !mgr.is_empty() && !pkg.is_empty() => {
            Ok((mgr.to_string(), pkg.to_string()))
        }
        _ => bail!(
            "invalid system package spec '{spec}': expected '<manager>:<package>' (e.g. \"apt:curl\")"
        ),
    }
}

/// Managers an unprefixed key tries when `system_packages.prefer` is unset: the
/// distribution's own manager before Homebrew, which also runs on Linux, and
/// before the Windows ones.
const DEFAULT_MANAGER_PREFERENCE: &[&str] = &[
    "apt", "dnf", "pacman", "zypper", "apk", "brew", "winget", "scoop", "choco",
];

/// Names of the managers an unprefixed key may choose: built-in managers that
/// can run on this machine, and package manager plugins.
///
/// A plugin's binaries can come from mise's global toolset, which only the
/// async availability check resolves, and selection here is synchronous. A
/// plugin is therefore a candidate as declared, and `status` and `apply`
/// report it as unavailable when it cannot run, as for a prefixed entry.
/// Nothing moves on to the next manager. `system_packages.managers` still
/// excludes managers.
fn available_manager_names() -> Vec<String> {
    #[cfg(test)]
    if let Some(names) = TEST_AVAILABLE_MANAGERS.with_borrow(Clone::clone) {
        return names;
    }
    let builtin: std::collections::HashSet<String> = packages::builtin_managers()
        .iter()
        .map(|manager| manager.name().to_string())
        .collect();
    packages::all_managers()
        .into_iter()
        .filter(|manager| {
            package_manager_is_enabled(manager.name())
                && (manager.is_available() || !builtin.contains(manager.name()))
        })
        .map(|manager| manager.name().to_string())
        .collect()
}

#[cfg(test)]
thread_local! {
    /// Stands in for the host's managers, so a test plans the same everywhere.
    static TEST_AVAILABLE_MANAGERS: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Pick the one manager for a `[bootstrap.packages]` key without a prefix.
///
/// The choice depends only on which managers are available, never on the
/// package repositories, so the same config plans the same way on every
/// machine with the same managers. A failed install is an error; it does not
/// move on to the next manager.
fn resolve_unprefixed(
    key: &str,
    package: &PackageTomlConfig,
    available: &[String],
) -> jdx_err::Result<(String, String)> {
    let settings = mise_settings::Settings::get();
    let configured = settings.system_packages.prefer.as_deref();
    let candidates: Vec<&str> = match configured {
        Some(list) => list.iter().map(String::as_str).collect(),
        None => DEFAULT_MANAGER_PREFERENCE.to_vec(),
    };
    let Some(manager) = candidates
        .iter()
        .find(|name| available.iter().any(|a| a == **name))
    else {
        bail!(
            "no package manager is available for '{key}': tried {}. Prefix the key with a manager such as \"apt:{key}\"",
            candidates.join(", ")
        );
    };
    let reason = if configured.is_some() {
        "system_packages.prefer"
    } else {
        "default order"
    };
    let name = package.name_for(manager).unwrap_or(key);
    debug!("[bootstrap.packages]: '{key}' uses {manager}:{name} ({reason})");
    Ok(((*manager).to_string(), name.to_string()))
}

/// Split a `mise bootstrap packages use` spec `manager:package[@version]` into its parts.
///
/// `@version` mirrors `mise use tool@version`; `@latest` (or no `@`) means no
/// pin. brew and brew-cask are exempt from `@` parsing: `@` is part of
/// Homebrew names (`postgresql@17` — that name IS brew's versioning
/// mechanism), and bottles/casks can't be installed at a pinned version
/// anyway. mas uses numeric ADAM IDs only.
pub fn parse_use_spec(spec: &str) -> jdx_err::Result<(String, PackageRequest)> {
    let (written, rest) = parse_spec(spec)?;
    // `brew_cask:` follows the rules of `brew-cask:`, also where mise has no such manager. The
    // result keeps the spelling.
    let hyphenated = written.replace('_', "-");
    let mgr = if ["brew-cask", "windows-capability"].contains(&hyphenated.as_str()) {
        hyphenated
    } else {
        written.clone()
    };
    let rest = normalize_use_spec_package_name(&mgr, &rest)?;
    validate_package_name(&mgr, rest)?;
    if is_opaque_package_manager(&mgr) {
        return Ok((
            written,
            PackageRequest {
                name: rest.to_string(),
                version: None,
                tap_url: None,
                desired: packages::PackageDesiredState::Present,
            },
        ));
    }
    // a leading `@` names a dnf group (`dnf:@development-tools`), not a version
    let group_prefix = if mgr == "dnf" && rest.starts_with('@') {
        "@"
    } else {
        ""
    };
    match rest[group_prefix.len()..].rsplit_once('@') {
        Some((name, version)) if !name.is_empty() && !version.is_empty() => Ok((
            written,
            PackageRequest {
                name: format!("{group_prefix}{name}"),
                version: (version != "latest").then(|| version.to_string()),
                tap_url: None,
                desired: packages::PackageDesiredState::Present,
            },
        )),
        Some(_) => {
            bail!("invalid system package spec '{spec}': expected '<manager>:<package>[@version]'")
        }
        None => Ok((
            written,
            PackageRequest {
                name: rest.to_string(),
                version: None,
                tap_url: None,
                desired: packages::PackageDesiredState::Present,
            },
        )),
    }
}

/// Build [`ManagerPackages`] from already-parsed requests (used by
/// `mise bootstrap packages use`, where version pins come from the CLI spec). Unknown or
/// settings-excluded managers are hard errors.
pub fn packages_from_requests(
    by_mgr: IndexMap<String, Vec<PackageRequest>>,
    config: &Config,
) -> jdx_err::Result<Vec<ManagerPackages>> {
    let known = all_manager_names();
    let mut canonical: IndexMap<String, Vec<PackageRequest>> = IndexMap::new();
    for (mgr, requests) in by_mgr {
        canonical
            .entry(canonical_manager_name(mgr, &known))
            .or_default()
            .extend(requests);
    }
    let brew_taps = brew_taps_from_config(config);
    for mgr in ["brew", "brew-cask"] {
        if let Some(requests) = canonical.get_mut(mgr) {
            for request in requests {
                if let Some(url) = brew_tap_name(&request.name).and_then(|tap| brew_taps.get(tap)) {
                    request.tap_url = Some(url.clone());
                }
            }
        }
    }
    resolve_managers(
        canonical,
        IndexMap::new(),
        &brew_taps,
        ResolveOpts { strict: true },
    )
}

/// Aggregate `[bootstrap.packages]` across all loaded config files.
///
/// Keys union global -> local; a more local config overrides the declaration
/// of a key the global config declared. Malformed keys and unknown managers
/// warn (forward compatibility) and are skipped. The
/// `system_packages.managers` setting restricts which managers are used at
/// all.
pub fn packages_from_config(config: &Config) -> Result<Vec<ManagerPackages>> {
    let brew_taps = brew_taps_from_config(config);
    packages_from_config_files_with_brew_taps(&config.config_files(), &brew_taps)
}

/// An unprefixed `[bootstrap.packages]` key that no manager can take.
pub struct UnresolvedPackage {
    pub key: String,
    pub reason: String,
    /// the declared version, `"latest"` when none
    pub version: String,
    pub absent: bool,
}

/// Like [`packages_from_config`], and also the unprefixed keys that no manager
/// can take on this machine, with why, for `status` to list as skipped. Keys
/// the platform or config environment disables are not listed. One resolution
/// pass yields both, so they cannot disagree.
pub fn packages_and_unresolved_from_config(
    config: &Config,
) -> Result<(Vec<ManagerPackages>, Vec<UnresolvedPackage>)> {
    let brew_taps = brew_taps_from_config(config);
    let mut unresolved = vec![];
    let packages =
        packages_from_config_files_collecting(&config.config_files(), &brew_taps, &mut unresolved)?;
    Ok((packages, unresolved))
}

/// Merge raw `[bootstrap.packages]` declarations inherited by `target` without
/// applying host filters. Configs more local than the target are excluded.
#[cfg(unix)]
pub fn package_configs_for_target(
    config: &Config,
    target: &Path,
) -> IndexMap<String, PackageTomlConfig> {
    package_configs_from_config_files_for_target(&config.config_files(), target)
}

/// Package requests for declared package plugins that are not installed yet.
///
/// During a bootstrap dry run, plugin installation is intentionally not
/// persisted, but the later package phase still needs to show the packages
/// that the newly declared plugins would manage.
pub fn pending_plugin_packages_from_config(
    config: &Config,
) -> IndexMap<String, Vec<PackageRequest>> {
    pending_plugin_packages_from_config_including_disabled(config)
        .into_iter()
        .filter(|(name, _)| package_manager_is_enabled(name))
        .collect()
}

/// All package requests for declared, not-yet-installed package plugins,
/// including managers excluded by `system_packages.managers`. Resource plans
/// use this broader view so excluded declarations remain visible as unknown.
pub(crate) fn pending_plugin_packages_from_config_including_disabled(
    config: &Config,
) -> IndexMap<String, Vec<PackageRequest>> {
    let declared = plugins_from_config(config);
    let brew_taps = brew_taps_from_config(config);
    let installed = packages::all_managers()
        .into_iter()
        .map(|manager| manager.name().to_string())
        .collect::<std::collections::HashSet<_>>();
    package_requests_from_config_files(&config.config_files(), &brew_taps, true)
        .0
        .into_iter()
        .filter(|(name, _)| declared.contains_key(name) && !installed.contains(name))
        .collect()
}

pub(crate) fn package_manager_is_enabled(name: &str) -> bool {
    mise_settings::Settings::get()
        .system_packages
        .managers
        .as_ref()
        .is_none_or(|names| names.iter().any(|enabled| enabled == name))
}

/// Paths of the current and tracked config files whose `[bootstrap.packages]`
/// declares `manager:name`, so prune errors can point at a stale entry in
/// another project.
#[cfg(unix)]
pub async fn config_files_declaring_package(
    config: &Config,
    manager: &str,
    name: &str,
) -> Result<Vec<PathBuf>> {
    let tracked = config.get_tracked_config_files().await?;
    Ok(config_files_declaring_package_in(
        config.config_files().iter().chain(&tracked),
        manager,
        name,
    ))
}

/// The package `spec` declares for `manager`, if it declares one. An unprefixed
/// key declares its package for the manager it would select, with `names`
/// applied.
#[cfg(unix)]
fn declared_spec(
    spec: &str,
    package: &PackageTomlConfig,
    manager: &str,
    available: &[String],
) -> Option<String> {
    let (mgr, pkg) = if spec.contains(':') {
        parse_spec(spec).ok()?
    } else {
        resolve_unprefixed(spec, package, available).ok()?
    };
    (mgr == manager).then_some(pkg)
}

#[cfg(unix)]
fn config_files_declaring_package_in<'a>(
    config_files: impl Iterator<Item = (&'a PathBuf, &'a Arc<dyn crate::host::ConfigFileView>)>,
    manager: &str,
    name: &str,
) -> Vec<PathBuf> {
    // brew resolves `homebrew/core/<name>` to the bare formula name
    let core_name = format!("homebrew/core/{name}");
    let available = std::cell::LazyCell::new(available_manager_names);
    let mut paths: Vec<PathBuf> = vec![];
    for (path, cf) in config_files {
        let declares = cf.bootstrap_config().is_some_and(|sys| {
            sys.packages.iter().any(|(spec, package)| {
                // skipped declarations never reach prune's keep-list
                package.is_os_supported()
                    && package.desired() == mise_system_packages::PackageDesiredState::Present
                    && declared_spec(spec, package, manager, &available)
                        .is_some_and(|pkg| pkg == name || (manager == "brew" && pkg == core_name))
            })
        });
        if declares && !paths.contains(path) {
            paths.push(path.clone());
        }
    }
    paths
}

/// What the current and every tracked config declare for some managers, for a
/// prune that removes everything else.
#[derive(Debug, Default)]
pub struct PruneDeclarations {
    requests: IndexMap<String, Vec<PackageRequest>>,
    /// The managers some config declares a package for without skipping it.
    declared: std::collections::HashSet<String>,
    /// The brew tap URLs of every config, also for dependencies of a declared
    /// package.
    pub brew_taps: BTreeMap<String, String>,
    /// The brew packages of each config with that config's own formula options,
    /// so the kept closure is the one each of those builds resolves.
    #[cfg(unix)]
    pub brew_groups: Vec<mise_system_packages::brew::PruneGroup>,
}

impl PruneDeclarations {
    /// The packages some config declares present for `manager`.
    pub fn take(&mut self, manager: &str) -> Vec<PackageRequest> {
        self.requests.shift_remove(manager).unwrap_or_default()
    }

    /// Whether some config declares a package of `manager`. A `skip = true`
    /// entry is kept but is not a declaration.
    pub fn declares(&self, manager: &str) -> bool {
        self.declared.contains(manager)
    }
}

/// Collect what the current and every tracked config declare for `managers`.
///
/// Fails when a tracked config cannot be read, since it may declare any of the
/// packages a prune would remove. `prune` names the prune in that error.
pub async fn prune_declarations(
    config: &Config,
    prune: &str,
    managers: &[&str],
) -> Result<PruneDeclarations> {
    let (tracked, unread) = config.get_tracked_config_files_and_unread().await?;
    if !unread.is_empty() {
        bail!(
            "{prune}: cannot tell what these configs declare: {}\n\
             trust or fix them, or add them to the ignored_config_paths setting",
            unread
                .iter()
                .map(mise_util::file::display_path)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    prune_declarations_from_config_files(&config.config_files(), &tracked, managers)
}

/// Each file is read on its own. Merging files of unrelated projects would let
/// one project's `state = "absent"` or `os` filter hide what another needs.
/// Fails when a file's `[bootstrap]` cannot be read whole.
fn prune_declarations_from_config_files(
    current: &ConfigMap,
    tracked: &ConfigMap,
    managers: &[&str],
) -> Result<PruneDeclarations> {
    let mut brew_taps = brew_taps_from_config_files(current);
    brew_taps.extend(brew_taps_from_config_files(tracked));
    let mut requests: IndexMap<String, Vec<PackageRequest>> = IndexMap::new();
    let mut declared = std::collections::HashSet::new();
    #[cfg(unix)]
    let mut brew_groups: Vec<mise_system_packages::brew::PruneGroup> = vec![];
    for (path, cf) in current.iter().chain(tracked) {
        cf.check_bootstrap_config()?;
        let file = ConfigMap::from_iter([(path.clone(), cf.clone())]);
        // a file's own tap URL wins over another project's for the same tap
        let mut file_taps = brew_taps.clone();
        file_taps.extend(brew_taps_from_config_files(&file));
        // a skip is read alone like the rest of its file, but names what the
        // entry below it in the current hierarchy does. A tracked file outside
        // that hierarchy takes nothing from it: its skip keeps its own key.
        let below = current
            .get_index_of(path)
            .map(|index| merge_package_configs(current.values().skip(index + 1)))
            .unwrap_or_default();
        let (mut by_mgr, file_options) = package_requests_collecting(
            &file,
            &file_taps,
            false,
            Skipped::Keep(&below),
            &mut vec![],
        );
        // Projects can select different options for one formula, which turn
        // its dependencies on and off, so a config's packages are resolved with
        // that config's options only.
        #[cfg(unix)]
        {
            let mut options: BTreeMap<String, Vec<String>> = file_options
                .get("brew")
                .and_then(|options| options.brew_formula_options())
                .cloned()
                .unwrap_or_default();
            for selected in options.values_mut() {
                selected.sort();
                selected.dedup();
            }
            let present: Vec<PackageRequest> = by_mgr
                .get("brew")
                .into_iter()
                .flatten()
                .filter(|request| {
                    request.desired == mise_system_packages::PackageDesiredState::Present
                })
                .cloned()
                .collect();
            // projects that repeat a declaration are resolved once
            let group = (present, options);
            if !group.0.is_empty() && !brew_groups.contains(&group) {
                brew_groups.push(group);
            }
        }
        #[cfg(not(unix))]
        let _ = file_options;
        // A file with skips is read again without them: the name a skip
        // resolves to need not be its key, so it cannot be recognized above.
        let real = cf
            .bootstrap_config()
            .is_some_and(|sys| {
                // A malformed direct RPM also protects its name without
                // authorizing a prune of all the other installed packages.
                sys.packages.iter().any(|(key, package)| {
                    package.is_skip()
                        || (key.starts_with("dnf:") && package.has_app_download_fields())
                })
            })
            .then(|| {
                package_requests_collecting(&file, &file_taps, false, Skipped::Leave, &mut vec![]).0
            });
        for manager in managers {
            let declares = real.as_ref().and_then(|real| real.get(*manager));
            if declares.into_iter().flatten().any(|request| {
                request.desired == mise_system_packages::PackageDesiredState::Present
            }) {
                declared.insert(manager.to_string());
            }
            let merged = requests.entry(manager.to_string()).or_default();
            for request in by_mgr.shift_remove(*manager).unwrap_or_default() {
                if real.is_none()
                    && request.desired == mise_system_packages::PackageDesiredState::Present
                {
                    declared.insert(manager.to_string());
                }
                if request.desired == mise_system_packages::PackageDesiredState::Present
                    && !merged.iter().any(|existing| {
                        existing.name == request.name
                            && existing.version == request.version
                            && existing.tap_url == request.tap_url
                    })
                {
                    merged.push(request);
                }
            }
        }
    }
    Ok(PruneDeclarations {
        requests,
        declared,
        brew_taps: brew_taps.into_iter().collect(),
        #[cfg(unix)]
        brew_groups,
    })
}

/// Aggregate `[bootstrap.packages]` across a specific set of config files.
pub fn packages_from_config_files(config_files: &ConfigMap) -> Result<Vec<ManagerPackages>> {
    packages_from_config_files_with_brew_taps(config_files, &IndexMap::new())
}

fn packages_from_config_files_with_brew_taps(
    config_files: &ConfigMap,
    brew_taps: &IndexMap<String, String>,
) -> Result<Vec<ManagerPackages>> {
    packages_from_config_files_collecting(config_files, brew_taps, &mut vec![])
}

fn packages_from_config_files_collecting(
    config_files: &ConfigMap,
    brew_taps: &IndexMap<String, String>,
    unresolved: &mut Vec<UnresolvedPackage>,
) -> Result<Vec<ManagerPackages>> {
    let (requests, options) =
        package_requests_collecting(config_files, brew_taps, true, Skipped::Leave, unresolved);
    resolve_managers(requests, options, brew_taps, ResolveOpts { strict: false })
}

fn package_requests_from_config_files(
    config_files: &ConfigMap,
    brew_taps: &IndexMap<String, String>,
    filter_env: bool,
) -> (
    IndexMap<String, Vec<PackageRequest>>,
    IndexMap<String, ManagerPackageOptions>,
) {
    package_requests_collecting(
        config_files,
        brew_taps,
        filter_env,
        Skipped::Leave,
        &mut vec![],
    )
}

/// What [`package_requests_collecting`] does with `skip = true` entries.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Skipped<'a> {
    /// Leave them out: a run does nothing with a skipped package.
    Leave,
    /// Request them as present: prune must not remove a skipped package. Holds
    /// the entries below the file being read, which name what a skip covers.
    Keep(&'a IndexMap<String, PackageTomlConfig>),
}

/// Resolve the declared packages, also pushing each unprefixed key that no
/// manager can take onto `unresolved`.
fn package_requests_collecting(
    config_files: &ConfigMap,
    brew_taps: &IndexMap<String, String>,
    filter_env: bool,
    skipped: Skipped<'_>,
    unresolved: &mut Vec<UnresolvedPackage>,
) -> (
    IndexMap<String, Vec<PackageRequest>>,
    IndexMap<String, ManagerPackageOptions>,
) {
    let mut merged = match skipped {
        Skipped::Leave => package_configs_from_config_files(config_files),
        // prune keeps what a skip names even where its `env` does not select it
        Skipped::Keep(below) => config_files
            .values()
            .rev()
            .filter_map(|cf| cf.bootstrap_config())
            .flat_map(|mut sys| {
                for (spec, package) in &mut sys.packages {
                    if !sys.bound_skips.contains(spec)
                        && let Some(lower) = below.get(spec)
                    {
                        inherit_skip_names(package, lower);
                    }
                }
                sys.packages
            })
            .collect(),
    };
    // `manager:package` keys that are skipped, which an unprefixed key that
    // resolves to the same package yields to
    let skipped_specs = match skipped {
        Skipped::Leave => {
            let specs = skipped_package_specs(&merged);
            merged.retain(|_, package| !package.is_skip());
            specs
        }
        Skipped::Keep(_) => {
            for package in merged.values_mut().filter(|package| package.is_skip()) {
                if let PackageTomlConfig::Options(options) = package {
                    options.state = mise_config::packages::PackageDesiredStateTomlConfig::Present;
                }
            }
            Default::default()
        }
    };
    #[cfg(unix)]
    let formula_options = configured_formula_options(&merged, filter_env);
    let mut by_mgr: IndexMap<String, Vec<PackageRequest>> = IndexMap::new();
    #[cfg(unix)]
    let brew_adopt = brew_adopt_from_config_files(config_files);
    #[cfg(unix)]
    let brew_homebrew_metadata = brew_homebrew_metadata_from_config_files(config_files);
    #[cfg(unix)]
    let mut cask_adopt = BTreeSet::new();
    #[cfg(unix)]
    let mut cask_homebrew_metadata = false;
    #[cfg(unix)]
    let mut cask_appdirs = BTreeMap::new();
    #[cfg(unix)]
    let mut app_specs: BTreeMap<String, AppDeclaration> = BTreeMap::new();
    #[cfg(unix)]
    let mut app_adopt = BTreeSet::new();
    let mut rpms = BTreeMap::new();
    let mut snap_options = BTreeMap::new();
    let mut winget_options = BTreeMap::new();
    let available_managers = std::cell::LazyCell::new(available_manager_names);
    let manager_names = std::cell::LazyCell::new(all_manager_names);
    // (manager, package) pairs an unprefixed key declared
    let mut bare_origin: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    // Entries with a prefix go first, so an unprefixed key that resolves to the
    // same package as one of them yields to it.
    // Among unprefixed keys, those that install a package go before those that
    // remove it, so when two disagree the one that installs it wins.
    let (explicit, mut unprefixed): (Vec<_>, Vec<_>) =
        merged.into_iter().partition(|(spec, _)| spec.contains(':'));
    unprefixed.sort_by_key(|(_, package)| {
        package.desired() == mise_system_packages::PackageDesiredState::Absent
    });
    for (spec, package) in explicit.into_iter().chain(unprefixed) {
        if !package.is_os_supported() {
            debug!("[bootstrap.packages]: skipping '{spec}', not enabled for this platform");
            continue;
        }
        if filter_env && !package.is_env_supported(crate::host::mise_env_with_auto()) {
            debug!("[bootstrap.packages]: skipping '{spec}', not enabled for this environment");
            continue;
        }
        let parsed = if spec.contains(':') {
            parse_spec(&spec)
        } else {
            resolve_unprefixed(&spec, &package, &available_managers)
        };
        match parsed {
            Ok((mgr, name)) => {
                // Key every request by the manager's own spelling, so status, apply and prune
                // all find `foo_bar:pkg` under a plugin named `foo-bar`.
                let mgr = canonical_manager_name(mgr, &manager_names);
                let version = package.version();
                let version = (version != "latest").then(|| version.to_string());
                // Validated before any conflict handling can drop an earlier request
                let incoming_snap = match snap_options_for(&mgr, &name, &package) {
                    Ok(options) => options,
                    Err(err) => {
                        warn!("[bootstrap.packages]: {err}");
                        continue;
                    }
                };
                let incoming_winget = match winget_options_for(&mgr, &name, &package) {
                    Ok(options) => options,
                    Err(err) => {
                        warn!("[bootstrap.packages]: {err}");
                        continue;
                    }
                };
                let is_bare = !spec.contains(':');
                let is_skipped = || {
                    skipped_specs.iter().any(|(skipped_mgr, skipped)| {
                        *skipped_mgr == mgr && is_same_package_name(&mgr, skipped, &name)
                    })
                };
                if is_bare && is_skipped() {
                    debug!("[bootstrap.packages]: '{spec}' is skipped as {mgr}:{name}");
                    continue;
                }
                if is_bare {
                    let existing = by_mgr.get(&mgr).and_then(|requests| {
                        requests
                            .iter()
                            .find(|request| is_same_package_name(&mgr, &request.name, &name))
                    });
                    if let Some(existing) = existing {
                        let key = (mgr.clone(), existing.name.clone());
                        let same = existing.version == version
                            && existing.desired == package.desired()
                            && snap_options.get(&name) == incoming_snap.as_ref()
                            && winget_options.get(&existing.name) == incoming_winget.as_ref();
                        if same {
                            debug!("[bootstrap.packages]: '{spec}' repeats {mgr}:{name}");
                        } else if bare_origin.contains(&key) {
                            // Two unprefixed keys disagree about one package. The one that
                            // installs it was processed first, and the package is never
                            // dropped, which would also drop it from prune's keep-list.
                            warn!(
                                "[bootstrap.packages]: '{spec}' and another unprefixed entry both resolve to '{mgr}:{name}' with a different state or version; keeping the one that installs it"
                            );
                        } else {
                            warn!(
                                "[bootstrap.packages]: '{spec}' resolves to '{mgr}:{name}', which another entry already declares; using that entry"
                            );
                        }
                        continue;
                    }
                    bare_origin.insert((mgr.clone(), name.clone()));
                }
                if let Err(err) = validate_package_name(&mgr, &name) {
                    warn!("[bootstrap.packages]: {err}");
                    continue;
                }
                let tap_url = if is_brew_manager(&mgr) {
                    brew_tap_name(&name).and_then(|tap| brew_taps.get(tap).cloned())
                } else {
                    None
                };
                let adopt_requested = package.adopt();
                let appdir_requested = package.appdir();
                if adopt_requested.is_some() && mgr != "brew-cask" && mgr != "macos-app" {
                    warn!(
                        "[bootstrap.packages]: adopt is only supported for brew-cask and macos-app entries; ignoring it for '{spec}'"
                    );
                }
                if appdir_requested.is_some() && mgr != "brew-cask" {
                    warn!(
                        "[bootstrap.packages]: appdir is only supported for brew-cask entries; ignoring it for '{spec}'"
                    );
                }
                if !package.formula_options().is_empty() && mgr != "brew" {
                    warn!(
                        "[bootstrap.packages]: options is only supported for brew entries; ignoring it for '{spec}'"
                    );
                }
                #[cfg(unix)]
                if mgr == "brew-cask" && adopt_requested.unwrap_or(brew_adopt) {
                    cask_adopt.insert(name.clone());
                }
                #[cfg(unix)]
                if mgr == "brew-cask" && brew_homebrew_metadata {
                    cask_homebrew_metadata = true;
                }
                #[cfg(unix)]
                if mgr == "brew-cask"
                    && let Some(appdir) = appdir_requested
                {
                    match crate::packages::brew::package_app_dir(appdir) {
                        Ok(appdir) => {
                            cask_appdirs.insert(name.clone(), appdir.clone());
                            if let Some(alias) = official_cask_alias(&name) {
                                cask_appdirs.entry(alias).or_insert(appdir);
                            }
                        }
                        Err(err) => {
                            warn!("[bootstrap.packages]: {err}");
                            // Keep the cask request: invalid per-cask options
                            // fall back to the normal appdir, like unsupported
                            // options on the other package managers.
                        }
                    }
                }
                // Shape is validated on every platform: a config shared across
                // machines should report a misplaced or incomplete declaration
                // wherever it is read, not only where macos-app can run.
                let app_declaration = package.app_fields();
                let app_cask = package.app_cask();
                if mgr != "macos-app" {
                    if mgr == "dnf" && !is_bare {
                        // Protect present names during prune, including skips.
                        // An invalid absent entry must still yield to a bare
                        // package that apply would install.
                        let protect = matches!(skipped, Skipped::Keep(_))
                            && package.desired()
                                == mise_system_packages::PackageDesiredState::Present;
                        match rpm_download(&name, &package) {
                            Err(_) if protect => {}
                            Ok(Some(download)) => {
                                rpms.insert(name.clone(), download);
                            }
                            Ok(None) => {}
                            Err(err) => {
                                warn!("[bootstrap.packages]: {err}");
                                continue;
                            }
                        }
                    } else if app_declaration.is_some() {
                        warn!(
                            "[bootstrap.packages]: download fields require a macos-app or explicit dnf: entry; ignoring them for '{spec}'"
                        );
                    }
                    if app_cask.is_some() {
                        warn!(
                            "[bootstrap.packages]: cask is only supported for macos-app entries; ignoring it for '{spec}'"
                        );
                    }
                } else if app_cask.is_some() && package.has_app_download_fields() {
                    warn!(
                        "[bootstrap.packages]: macos-app entry '{spec}' sets both 'cask' and url/sha256/artifact; use one or the other"
                    );
                    continue;
                } else if app_declaration.is_none() && app_cask.is_none() {
                    warn!(
                        "[bootstrap.packages]: macos-app entry '{spec}' needs 'cask', or 'url', 'sha256', 'artifact', and 'version'"
                    );
                    continue;
                }
                if mgr == "macos-app"
                    && let Some((cask, declared_version)) = app_cask
                {
                    if let Err(err) = validate_app_cask(&name, cask, declared_version) {
                        warn!("[bootstrap.packages]: {err}");
                        continue;
                    }
                    #[cfg(unix)]
                    {
                        app_specs.insert(name.clone(), AppDeclaration::Cask(cask.to_string()));
                        if adopt_requested.unwrap_or(false) {
                            app_adopt.insert(name.clone());
                        }
                    }
                }
                if mgr == "macos-app"
                    && let Some((url, sha256, artifact, declared_version)) = app_declaration
                {
                    // Validated on every platform, exactly once: AppSpec::parse
                    // runs the same checks, so off unix — where no spec is built
                    // — the validator is called directly instead.
                    #[cfg(not(unix))]
                    if let Err(err) =
                        validate_app_declaration(&name, url, sha256, artifact, declared_version)
                    {
                        warn!("[bootstrap.packages]: {err}");
                        continue;
                    }
                    #[cfg(unix)]
                    match AppSpec::parse(&name, url, sha256, artifact, declared_version) {
                        Ok(spec) => {
                            app_specs.insert(name.clone(), AppDeclaration::Download(spec));
                            if adopt_requested.unwrap_or(false) {
                                app_adopt.insert(name.clone());
                            }
                        }
                        Err(err) => {
                            warn!("[bootstrap.packages]: {err}");
                            continue;
                        }
                    }
                }
                if let Some(options) = incoming_snap {
                    snap_options.insert(name.clone(), options);
                }
                if let Some(options) = incoming_winget {
                    winget_options.insert(name.clone(), options);
                }
                by_mgr.entry(mgr).or_default().push(PackageRequest {
                    name,
                    version,
                    tap_url,
                    desired: package.desired(),
                });
            }
            Err(err) => {
                warn!("[bootstrap.packages]: {err}");
                if !spec.contains(':') {
                    unresolved.push(UnresolvedPackage {
                        version: package.version().to_string(),
                        absent: package.desired()
                            == mise_system_packages::PackageDesiredState::Absent,
                        key: spec,
                        reason: err.to_string(),
                    });
                }
            }
        }
    }
    #[cfg(unix)]
    let mut options = {
        let mut options = IndexMap::new();
        if !cask_adopt.is_empty() || !cask_appdirs.is_empty() || cask_homebrew_metadata {
            options.insert(
                "brew-cask".to_string(),
                ManagerPackageOptions::BrewCask {
                    adopt: cask_adopt,
                    appdirs: cask_appdirs,
                    homebrew_metadata: cask_homebrew_metadata,
                },
            );
        }
        if !app_specs.is_empty() {
            options.insert(
                "macos-app".to_string(),
                ManagerPackageOptions::MacosApp {
                    specs: app_specs,
                    adopt: app_adopt,
                },
            );
        }
        insert_formula_options(formula_options, &mut options);
        options
    };
    #[cfg(not(unix))]
    let mut options = IndexMap::new();
    insert_package_sources(config_files, &mut options);
    if !rpms.is_empty() {
        attach_rpms(options.entry("dnf".to_string()).or_default(), rpms);
    }
    insert_snap_options(snap_options, &mut options);
    insert_winget_options(winget_options, &mut options);
    (by_mgr, options)
}

/// The formula build options of the enabled brew entries, keyed by formula.
/// One entry decides for each formula, chosen as the request loop chooses:
/// entries with a prefix first, the later (more local) spelling winning, then
/// unprefixed ones, those that install before those that remove. The winner
/// decides even when it has no options.
#[cfg(unix)]
fn configured_formula_options(
    package_configs: &IndexMap<String, PackageTomlConfig>,
    filter_env: bool,
) -> BTreeMap<String, Vec<String>> {
    let available_managers = std::cell::LazyCell::new(available_manager_names);
    let manager_names = std::cell::LazyCell::new(all_manager_names);
    let absent = |package: &PackageTomlConfig| {
        package.desired() == mise_system_packages::PackageDesiredState::Absent
    };
    let (explicit, mut unprefixed): (Vec<_>, Vec<_>) = package_configs
        .iter()
        .filter(|(_, package)| package.is_os_supported())
        .filter(|(_, package)| {
            !filter_env || package.is_env_supported(crate::host::mise_env_with_auto())
        })
        .partition(|(spec, _)| spec.contains(':'));
    unprefixed.sort_by_key(|(_, package)| absent(package));
    let brew_formula = |spec: &str, package: &PackageTomlConfig| {
        let parsed = if spec.contains(':') {
            parse_spec(spec)
        } else {
            resolve_unprefixed(spec, package, &available_managers)
        };
        // an entry that does not resolve is reported where it is requested
        let (mgr, name) = parsed.ok()?;
        (canonical_manager_name(mgr, &manager_names) == "brew")
            .then(|| brew_formula_key(&name).to_string())
    };
    let mut winners: BTreeMap<String, &PackageTomlConfig> = BTreeMap::new();
    for (spec, package) in explicit {
        if let Some(formula) = brew_formula(spec, package) {
            winners.insert(formula, package);
        }
    }
    for (spec, package) in unprefixed {
        if let Some(formula) = brew_formula(spec, package) {
            winners.entry(formula).or_insert(package);
        }
    }
    winners
        .into_iter()
        .filter(|(_, package)| !absent(package) && !package.formula_options().is_empty())
        .map(|(formula, package)| (formula, package.formula_options().to_vec()))
        .collect()
}

#[cfg(unix)]
fn insert_formula_options(
    formula_options: BTreeMap<String, Vec<String>>,
    options: &mut IndexMap<String, ManagerPackageOptions>,
) {
    if !formula_options.is_empty() {
        options.insert(
            "brew".to_string(),
            ManagerPackageOptions::Brew {
                taps: BTreeMap::new(),
                formula_options,
            },
        );
    }
}

fn insert_snap_options(
    packages: BTreeMap<String, packages::snap::SnapOptions>,
    options: &mut IndexMap<String, ManagerPackageOptions>,
) {
    if !packages.is_empty() {
        options.insert("snap".to_string(), ManagerPackageOptions::Snap { packages });
    }
}

fn insert_winget_options(
    packages: packages::winget::WingetPackages,
    options: &mut IndexMap<String, ManagerPackageOptions>,
) {
    if !packages.is_empty() {
        options.insert(
            "winget".to_string(),
            ManagerPackageOptions::Winget { packages },
        );
    }
}

/// Whether `skip = true` leaves out the package a `manager:package` id names,
/// under its key or as what an unprefixed key resolves to.
pub(crate) fn is_skipped_package(config: &Config, id: &str) -> bool {
    skipped_package_id(
        &package_configs_from_config_files(&config.config_files()),
        id,
    )
}

fn skipped_package_id(packages: &IndexMap<String, PackageTomlConfig>, id: &str) -> bool {
    let Some((manager, name)) = id.split_once(':') else {
        return false;
    };
    // an unprefixed skip that resolves to a manager covers only that one; one
    // that resolves to none says nothing about which, so it covers any
    let unresolved = packages.get(name).is_some_and(|package| {
        let available = std::cell::LazyCell::new(available_manager_names);
        package.is_skip() && resolve_unprefixed(name, package, &available).is_err()
    });
    unresolved
        || skipped_package_identities(packages).contains(&(manager.to_string(), name.to_string()))
}

/// The `(manager, package)` pairs that `skip = true` entries name, resolving
/// unprefixed keys the way their requests are.
pub fn skipped_package_identities(
    packages: &IndexMap<String, PackageTomlConfig>,
) -> std::collections::HashSet<(String, String)> {
    let available = std::cell::LazyCell::new(available_manager_names);
    let mut identities = skipped_package_specs(packages);
    identities.extend(
        packages
            .iter()
            .filter(|(spec, package)| package.is_skip() && !spec.contains(':'))
            .filter_map(|(spec, package)| resolve_unprefixed(spec, package, &available).ok()),
    );
    identities
}

/// The `(manager, package)` pairs that prefixed `skip = true` keys name.
fn skipped_package_specs(
    package_configs: &IndexMap<String, PackageTomlConfig>,
) -> std::collections::HashSet<(String, String)> {
    let manager_names = std::cell::LazyCell::new(all_manager_names);
    package_configs
        .iter()
        .filter(|(spec, package)| package.is_skip() && spec.contains(':'))
        .filter_map(|(spec, _)| parse_spec(spec).ok())
        .map(|(mgr, name)| (canonical_manager_name(mgr, &manager_names), name))
        .collect()
}

fn package_configs_from_config_files(
    config_files: &ConfigMap,
) -> IndexMap<String, PackageTomlConfig> {
    merge_package_configs(config_files.values())
}

#[cfg(unix)]
fn package_configs_from_config_files_for_target(
    config_files: &ConfigMap,
    target: &Path,
) -> IndexMap<String, PackageTomlConfig> {
    let target_index = config_files.get_index_of(target).unwrap_or(0);
    merge_package_configs(config_files.values().skip(target_index))
}

fn merge_package_configs<'a>(
    config_files: impl DoubleEndedIterator<Item = &'a Arc<dyn crate::host::ConfigFileView>>,
) -> IndexMap<String, PackageTomlConfig> {
    let mut merged: IndexMap<String, PackageTomlConfig> = IndexMap::new();
    // config_files is ordered local -> global; reverse for global -> local
    for cf in config_files.rev() {
        if let Some(sys) = cf.bootstrap_config() {
            for (spec, mut version) in sys.packages {
                // a skip limited to other platforms or environments leaves the
                // lower entry in place
                if version.is_skip() && !skip_applies(&version) {
                    continue;
                }
                if let Some(lower) = merged.get(&spec)
                    && !sys.bound_skips.contains(&spec)
                {
                    inherit_skip_names(&mut version, lower);
                }
                merged.insert(spec, version);
            }
        }
    }
    merged
}

fn merge_packages_below(
    config: &mut BootstrapTomlConfig,
    lower: IndexMap<String, PackageTomlConfig>,
    mut on_collision: impl FnMut(&str),
) {
    for (key, value) in lower {
        match config.packages.entry(key) {
            indexmap::map::Entry::Occupied(mut own) => {
                // an entry whose selectors do not match is as if it were not there
                if value.is_skip() && !skip_applies(&value) {
                    continue;
                }
                if own.get().is_skip() && !skip_applies(own.get()) {
                    own.insert(value);
                    continue;
                }
                on_collision(own.key());
                if own.get().is_skip() && !config.bound_skips.contains(own.key()) {
                    inherit_skip_names(own.get_mut(), &value);
                    // a lower skip without names says nothing about them
                    if !value.is_skip() {
                        config.bound_skips.insert(own.key().clone());
                    }
                }
            }
            indexmap::map::Entry::Vacant(slot) => {
                slot.insert(value);
            }
        }
    }
}

/// A skip still names the package the entry it replaces did.
fn inherit_skip_names(skip: &mut PackageTomlConfig, lower: &PackageTomlConfig) {
    if let PackageTomlConfig::Options(skip) = skip
        && skip.skip
        && skip.names.is_empty()
        && let PackageTomlConfig::Options(lower) = lower
    {
        skip.names = lower.names.clone();
    }
}

/// The packages `bootstrap packages import` leaves alone when it writes to
/// `target`: those skipped by `target` or a config below it. A skip in a more
/// local config only applies there.
pub fn skipped_packages_for_import(
    config: &Config,
    target: &Path,
    target_packages: &IndexMap<String, PackageTomlConfig>,
    ranks_below_unloaded: impl Fn(&Path) -> bool,
) -> std::collections::HashSet<(String, String)> {
    let config_files = config.config_files();
    skipped_identities_for_target(&config_files, target, target_packages, ranks_below_unloaded)
}

fn skipped_identities_for_target(
    config_files: &ConfigMap,
    target: &Path,
    target_packages: &IndexMap<String, PackageTomlConfig>,
    ranks_below_unloaded: impl Fn(&Path) -> bool,
) -> std::collections::HashSet<(String, String)> {
    let mut packages = match config_files.get_index_of(target) {
        Some(index) => merge_package_configs(config_files.values().skip(index)),
        // nothing says where a file that is not loaded ranks: count only the
        // configs the caller knows are not more local than it
        None => merge_package_configs(
            config_files
                .iter()
                .filter(|(path, _)| ranks_below_unloaded(path))
                .map(|(_, cf)| cf),
        ),
    };
    for (key, package) in target_packages {
        // any entry of the target replaces the one below it, unless it is a
        // skip whose selectors do not match
        if !package.is_skip() || skip_applies(package) {
            let mut package = package.clone();
            if let Some(lower) = packages.get(key) {
                inherit_skip_names(&mut package, lower);
            }
            packages.insert(key.clone(), package);
        }
    }
    skipped_package_identities(&packages)
}

/// Whether a `skip = true` entry's `os` and `env` selectors select this run.
pub fn skip_applies(package: &PackageTomlConfig) -> bool {
    let env_applies = match package {
        PackageTomlConfig::Options(options) if !options.env.is_empty() => {
            package.is_env_supported(crate::host::mise_env_with_auto())
        }
        _ => true,
    };
    package.is_os_supported() && env_applies
}

/// Aggregate macOS defaults across all loaded config files.
///
/// Within each host scope, (domain, key, path) entries union global -> local;
/// a more local config overrides the value a global config declared. String
/// values of raw defaults and explicit entries are templates. Unsupported value
/// shapes warn (forward compatibility) and are skipped, as are values that fail
/// to render.
pub fn defaults_from_config(config: &Config) -> Vec<DefaultsRequest> {
    defaults_from_config_files(config, &config.config_files())
}

/// [`defaults_from_config`] against a specific set of config files.
fn defaults_from_config_files(config: &Config, config_files: &ConfigMap) -> Vec<DefaultsRequest> {
    let mut merged = IndexMap::new();
    // config_files is ordered local -> global; reverse for global -> local
    for (config_path, cf) in config_files.iter().rev() {
        if let Some(sys) = cf.bootstrap_config() {
            let mut friendly: IndexMap<(String, String), toml::Value> = IndexMap::new();
            let mut raw: IndexMap<(String, String), toml::Value> = IndexMap::new();
            merge_friendly_macos_defaults(&mut friendly, &sys.macos);
            for (domain, entries) in sys.macos.defaults {
                match entries {
                    toml::Value::Table(entries) => {
                        for (key, value) in entries {
                            raw.insert((domain.clone(), key), value);
                        }
                    }
                    _ => warn!(
                        "[bootstrap.settings.macos.defaults]: expected a table of key/value pairs for domain '{domain}'"
                    ),
                }
            }
            let dock_apps = sys.macos.dock.contains_key("apps")
                && !raw.contains_key(&("com.apple.dock".into(), "persistent-apps".into()));
            let raw_keys: std::collections::HashSet<_> = raw.keys().cloned().collect();
            for (key, value) in merge_raw_over_friendly_macos_defaults(friendly, raw) {
                // named settings are not templates, raw defaults are
                let template_path = raw_keys.contains(&key).then(|| config_path.clone());
                let is_dock_apps =
                    dock_apps && key.0 == "com.apple.dock" && key.1 == "persistent-apps";
                merged.insert(
                    (
                        canonical_domain(&key.0).into(),
                        key.1,
                        HostScope::Any,
                        DefaultsScope::User,
                        None,
                    ),
                    (value, is_dock_apps, template_path),
                );
            }
            for entry in sys.macos.defaults_entries {
                merged.insert(
                    (
                        canonical_domain(&entry.domain).into(),
                        entry.key,
                        entry.host,
                        entry.scope,
                        entry.path,
                    ),
                    (entry.value, false, Some(config_path.clone())),
                );
            }
        }
    }
    let mut out = vec![];
    for ((domain, key, host, scope, path), (mut value, dock_apps, template_path)) in merged {
        // rendered after merging, so an overridden value is never rendered
        if let Some(template_path) = template_path
            && let Err(err) = templating::render_preference(&mut value, config, &template_path)
        {
            warn!("[bootstrap.settings.macos.defaults]: {domain} {key}: {err}");
            continue;
        }
        match DefaultsValue::from_toml(&value) {
            Some(value) => out.push(DefaultsRequest {
                dock_apps,
                domain,
                key,
                host,
                scope,
                path,
                value,
            }),
            None => {
                warn!(
                    "[bootstrap.settings.macos.defaults]: unsupported value type for {domain} {key} \
                     (expected bool, integer, float, string, array, or table)"
                );
            }
        }
    }
    out
}

/// Aggregate `[bootstrap.macos.login_items]` across all loaded config files.
///
/// Apps union global -> local. Within one config hierarchy `exclusive` takes the
/// most local value that sets it; across independent selected roots it applies
/// only when every root that sets it says true. Invalid entries warn and are
/// skipped.
pub fn login_items_from_config(config: &Config) -> login_items::LoginItemsRequest {
    let mut apps: Vec<String> = vec![];
    let mut declared: Vec<bool> = vec![];
    for config_files in config.bootstrap_config_maps() {
        // config_files is ordered local -> global; reverse for global -> local
        let mut map_exclusive = None;
        for cf in config_files.values().rev() {
            if let Some(sys) = cf.bootstrap_config()
                && let Some(items) = sys.macos.login_items
            {
                apps.extend(items.apps);
                map_exclusive = items.exclusive.or(map_exclusive);
            }
        }
        declared.extend(map_exclusive);
    }
    // independent roots must all agree before undeclared items are removed
    let mut exclusive = !declared.is_empty() && declared.iter().all(|e| *e);
    let mut valid = vec![];
    let mut invalid = false;
    let mut seen = std::collections::HashSet::new();
    for app in apps {
        match login_items::app_path(&app) {
            Ok(path) => {
                if seen.insert(mise_util::file::canonicalize_or_self(&path)) {
                    valid.push(path);
                }
            }
            Err(err) => {
                warn!("{err}");
                invalid = true;
            }
        }
    }
    if invalid && exclusive {
        // an incomplete declaration must not decide which items are undeclared
        warn!(
            "[bootstrap.settings.macos.login_items]: ignoring exclusive because an entry is invalid"
        );
        exclusive = false;
    }
    login_items::LoginItemsRequest {
        apps: valid,
        exclusive,
    }
}

/// Aggregate `[bootstrap.macos.launchd.agents]` across all loaded config files.
///
/// Agent names union global -> local; a more local config replaces the full
/// agent declaration from a global config. Invalid entries warn and are
/// skipped.
pub fn launchd_from_config(config: &Config) -> Vec<LaunchdRequest> {
    let mut merged: IndexMap<String, (Templated<LaunchdTomlConfig>, PathBuf)> = IndexMap::new();
    // config_files is ordered local -> global; reverse for global -> local
    for (path, cf) in config.config_files().iter().rev() {
        if let Some(sys) = cf.bootstrap_config() {
            for (name, agent) in sys.macos.launchd.agents {
                // Report before merging: a typo in an agent a more local config
                // shadows is still a typo in the file that declared it.
                for field in agent.ignored_fields() {
                    warn!(
                        "unknown field in {}: bootstrap.macos.launchd.agents.{name}.{field}",
                        mise_util::file::display_path(path)
                    );
                }
                merged.insert(name, (agent, path.clone()));
            }
        }
    }
    merged.retain(|_, (agent, _)| !agent.skip);
    let mut out = vec![];
    for (name, (agent, config_path)) in merged {
        let agent = match agent.render(config, &config_path) {
            Ok(agent) => agent,
            Err(err) => {
                warn!("[bootstrap.macos.launchd.agents.{name}]: {err}");
                continue;
            }
        };
        match LaunchdRequest::from_toml(name, agent) {
            Ok(request) => out.push(request),
            Err(err) => warn!("[bootstrap.macos.launchd.agents]: {err}"),
        }
    }
    out
}

/// Aggregate `[bootstrap.macos.launchd.daemons]` across all loaded config
/// files, merged like agents: a more local config replaces a daemon's whole
/// declaration, and an invalid entry warns and is skipped.
pub fn launchd_daemons_from_config(config: &Config) -> Vec<LaunchdDaemonRequest> {
    let mut merged: IndexMap<String, (Templated<LaunchdDaemonTomlConfig>, PathBuf)> =
        IndexMap::new();
    // config_files is ordered local -> global; reverse for global -> local
    for (path, cf) in config.config_files().iter().rev() {
        if let Some(sys) = cf.bootstrap_config() {
            for (name, mut daemon) in sys.macos.launchd.daemons {
                // `flatten` hides unknown keys from `Templated`; record them so
                // rendering drops them, as it does an agent's, instead of failing
                // on template syntax in a key nothing reads.
                daemon.ignored = LaunchdDaemonTomlConfig::ignored_fields(&daemon.raw);
                for field in daemon.ignored_fields() {
                    warn!(
                        "unknown field in {}: bootstrap.macos.launchd.daemons.{name}.{field}",
                        mise_util::file::display_path(path)
                    );
                }
                merged.insert(name, (daemon, path.clone()));
            }
        }
    }
    merged.retain(|_, (daemon, _)| !daemon.job.skip);
    let mut out = vec![];
    for (name, (daemon, config_path)) in merged {
        let daemon = match daemon.render(config, &config_path) {
            Ok(daemon) => daemon,
            Err(err) => {
                warn!("[bootstrap.macos.launchd.daemons.{name}]: {err}");
                continue;
            }
        };
        match LaunchdDaemonRequest::from_toml(name, daemon) {
            Ok(request) => out.push(request),
            Err(err) => warn!("[bootstrap.macos.launchd.daemons]: {err}"),
        }
    }
    out
}

/// Render a `[bootstrap.repos]` key, `url`, or `ref` as a template, so a
/// checkout can use `{{ vars.name }}`, without `exec()` so a preview cannot run
/// commands. Reading a var never prompts: an unanswered one resolves to
/// its `default`.
fn render_repo_str(config: &Config, config_path: &Path, path_raw: &str) -> Result<String> {
    if !mise_util::tera::contains_template_syntax(path_raw) {
        return Ok(path_raw.to_string());
    }
    let mut ctx = config.bootstrap_tera_ctx(config_path).clone();
    if ctx.get("config_root").is_none() {
        let config_root = crate::host::config_root(config_path);
        ctx.insert("config_root", &config_root.to_string_lossy());
    }
    crate::host_context::insert(&mut ctx);
    let mut tera = mise_util::tera::get_tera_without_exec(config_path.parent());
    Ok(crate::host::render_config_str(
        &mut tera,
        path_raw,
        &ctx,
        config_path,
    )?)
}

/// Aggregate `[bootstrap.repos]` across all loaded config files.
///
/// Repo paths union global -> local; a more local config replaces the full
/// repo declaration for the same expanded path. Invalid entries warn and are
/// skipped.
pub fn repos_from_config(config: &Config) -> Vec<RepoRequest> {
    repos_from_config_files(config, config.config_files())
}

/// [`repos_from_config`] without the global, system and override config files,
/// for `--no-global`. As for tools, a file is left out before the merge, so a
/// path that a project config declares too keeps the project's declaration.
pub fn project_repos_from_config(config: &Config) -> Vec<RepoRequest> {
    let mut files = config.config_files();
    files.retain(|_, cf| !crate::host::is_global_config(cf.get_path()));
    repos_from_config_files(config, files)
}

fn repos_from_config_files(config: &Config, files: ConfigMap) -> Vec<RepoRequest> {
    let mut merged: IndexMap<PathBuf, RepoRequest> = IndexMap::new();
    // config_files is ordered local -> global; reverse for global -> local
    for cf in files.values().rev() {
        if let Some(sys) = cf.bootstrap_config() {
            for (path_raw, repo) in sys.repos {
                // a skip names only a path, whatever its other keys hold
                let skip = repo.skip;
                let repo = if skip {
                    // a request needs a URL to be built from: one never used
                    RepoTomlConfig {
                        url: Some("skip".to_string()),
                        rendered: repo.rendered,
                        ..Default::default()
                    }
                } else {
                    repo
                };
                let render = |value: &str| {
                    if repo.rendered {
                        Ok(value.to_string())
                    } else {
                        render_repo_str(config, cf.get_path(), value)
                    }
                };
                let rendered = render(&path_raw).and_then(|path| {
                    let url = repo.url.as_deref().map(render).transpose()?;
                    let git_ref = repo.git_ref.as_deref().map(render).transpose()?;
                    Ok((path, url, git_ref))
                });
                let (path_raw, repo) = match rendered {
                    Ok((path_raw, url, git_ref)) => (
                        path_raw,
                        RepoTomlConfig {
                            url,
                            git_ref,
                            ..repo
                        },
                    ),
                    Err(err) => {
                        warn!("[bootstrap.repos].\"{path_raw}\": {err}");
                        continue;
                    }
                };
                match RepoRequest::from_toml(path_raw.clone(), repo, cf.project_root().as_deref()) {
                    Ok(request) if skip => {
                        merged.shift_remove(&request.path);
                    }
                    Ok(request) => {
                        merged.insert(request.path.clone(), request);
                    }
                    Err(err) => warn!("[bootstrap.repos].\"{path_raw}\": {err}"),
                }
            }
        }
    }
    merged.into_values().collect()
}

/// Count macOS defaults declared in one config file, including friendly
/// sections that compile into raw defaults entries.
pub fn macos_defaults_entry_count(macos: &BootstrapMacosTomlConfig) -> usize {
    let mut friendly: IndexMap<(String, String), toml::Value> = IndexMap::new();
    let mut raw: IndexMap<(String, String), toml::Value> = IndexMap::new();
    let mut malformed_domains = 0usize;
    merge_friendly_macos_defaults(&mut friendly, macos);
    for (domain, entries) in &macos.defaults {
        match entries {
            toml::Value::Table(entries) => {
                for (key, value) in entries {
                    raw.insert((domain.clone(), key.clone()), value.clone());
                }
            }
            _ => malformed_domains += 1,
        }
    }
    let mut merged: IndexMap<_, _> = merge_raw_over_friendly_macos_defaults(friendly, raw)
        .into_iter()
        .map(|((domain, key), value)| {
            (
                (
                    canonical_domain(&domain).to_owned(),
                    key,
                    HostScope::Any,
                    DefaultsScope::User,
                    None,
                ),
                value,
            )
        })
        .collect();
    for entry in &macos.defaults_entries {
        merged.insert(
            (
                canonical_domain(&entry.domain).to_owned(),
                entry.key.clone(),
                entry.host,
                entry.scope,
                entry.path.clone(),
            ),
            entry.value.clone(),
        );
    }
    merged.len() + malformed_domains
}

fn merge_raw_over_friendly_macos_defaults(
    mut friendly: IndexMap<(String, String), toml::Value>,
    raw: IndexMap<(String, String), toml::Value>,
) -> IndexMap<(String, String), toml::Value> {
    for (key, value) in raw {
        friendly.insert(key, value);
    }
    friendly
}

fn merge_friendly_macos_defaults(
    out: &mut IndexMap<(String, String), toml::Value>,
    macos: &BootstrapMacosTomlConfig,
) {
    merge_dock_defaults(out, &macos.dock);
    merge_finder_defaults(out, &macos.finder);
    merge_keyboard_defaults(out, &macos.keyboard);
    merge_trackpad_defaults(out, &macos.trackpad);
}

#[derive(Clone, Copy)]
struct FriendlyDefaultSpec<'a> {
    section: &'a str,
    key: &'a str,
    defaults_key: &'a str,
    expected: fn(&toml::Value) -> bool,
    expected_type: &'a str,
}

fn insert_friendly_default(
    out: &mut IndexMap<(String, String), toml::Value>,
    domain: &str,
    spec: FriendlyDefaultSpec<'_>,
    value: toml::Value,
) {
    if (spec.expected)(&value) {
        out.insert((domain.to_string(), spec.defaults_key.to_string()), value);
    } else {
        let FriendlyDefaultSpec {
            section,
            key,
            expected_type,
            ..
        } = spec;
        warn!(
            "[bootstrap.settings.macos.{section}].{key}: unsupported value type \
             (expected {expected_type})"
        );
    }
}

fn insert_friendly_multi_domain_default(
    out: &mut IndexMap<(String, String), toml::Value>,
    domains: &[&str],
    spec: FriendlyDefaultSpec<'_>,
    value: toml::Value,
) {
    if (spec.expected)(&value) {
        for domain in domains {
            out.insert(
                (domain.to_string(), spec.defaults_key.to_string()),
                value.clone(),
            );
        }
    } else {
        let FriendlyDefaultSpec {
            section,
            key,
            expected_type,
            ..
        } = spec;
        warn!(
            "[bootstrap.settings.macos.{section}].{key}: unsupported value type \
             (expected {expected_type})"
        );
    }
}

fn is_bool(value: &toml::Value) -> bool {
    matches!(value, toml::Value::Boolean(_))
}

fn is_number(value: &toml::Value) -> bool {
    matches!(value, toml::Value::Integer(_) | toml::Value::Float(_))
}

fn is_integer(value: &toml::Value) -> bool {
    matches!(value, toml::Value::Integer(_))
}

fn merge_dock_defaults(
    out: &mut IndexMap<(String, String), toml::Value>,
    entries: &IndexMap<String, toml::Value>,
) {
    for (key, value) in entries {
        match key.as_str() {
            "apps" => insert_friendly_default(
                out,
                "com.apple.dock",
                FriendlyDefaultSpec {
                    section: "dock",
                    key,
                    defaults_key: "persistent-apps",
                    expected: |value| {
                        value
                            .as_array()
                            .is_some_and(|apps| apps.iter().all(|app| app.as_str().is_some()))
                    },
                    expected_type: "array of application paths",
                },
                value.clone(),
            ),
            "autohide_delay" => insert_friendly_default(
                out,
                "com.apple.dock",
                FriendlyDefaultSpec {
                    section: "dock",
                    key,
                    defaults_key: "autohide-delay",
                    expected: is_number,
                    expected_type: "number",
                },
                value.clone(),
            ),
            "autohide_time_modifier" => insert_friendly_default(
                out,
                "com.apple.dock",
                FriendlyDefaultSpec {
                    section: "dock",
                    key,
                    defaults_key: "autohide-time-modifier",
                    expected: is_number,
                    expected_type: "number",
                },
                value.clone(),
            ),
            "autohide" => insert_friendly_default(
                out,
                "com.apple.dock",
                FriendlyDefaultSpec {
                    section: "dock",
                    key,
                    defaults_key: "autohide",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "orientation" => match value {
                toml::Value::String(s) if matches!(s.as_str(), "bottom" | "left" | "right") => {
                    out.insert(
                        ("com.apple.dock".to_string(), "orientation".to_string()),
                        value.clone(),
                    );
                }
                toml::Value::String(_) => warn!(
                    "[bootstrap.settings.macos.dock].orientation: invalid value \
                     (expected bottom, left, or right)"
                ),
                _ => warn!(
                    "[bootstrap.settings.macos.dock].orientation: unsupported value type (expected string)"
                ),
            },
            "tilesize" => insert_friendly_default(
                out,
                "com.apple.dock",
                FriendlyDefaultSpec {
                    section: "dock",
                    key,
                    defaults_key: "tilesize",
                    expected: is_integer,
                    expected_type: "integer",
                },
                value.clone(),
            ),
            "magnification" => insert_friendly_default(
                out,
                "com.apple.dock",
                FriendlyDefaultSpec {
                    section: "dock",
                    key,
                    defaults_key: "magnification",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "largesize" => insert_friendly_default(
                out,
                "com.apple.dock",
                FriendlyDefaultSpec {
                    section: "dock",
                    key,
                    defaults_key: "largesize",
                    expected: is_integer,
                    expected_type: "integer",
                },
                value.clone(),
            ),
            "show_recents" => insert_friendly_default(
                out,
                "com.apple.dock",
                FriendlyDefaultSpec {
                    section: "dock",
                    key,
                    defaults_key: "show-recents",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "mru_spaces" => insert_friendly_default(
                out,
                "com.apple.dock",
                FriendlyDefaultSpec {
                    section: "dock",
                    key,
                    defaults_key: "mru-spaces",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            _ => warn!("[bootstrap.settings.macos.dock].{key}: unknown key, ignoring entry"),
        }
    }
}

fn merge_finder_defaults(
    out: &mut IndexMap<(String, String), toml::Value>,
    entries: &IndexMap<String, toml::Value>,
) {
    for (key, value) in entries {
        match key.as_str() {
            "sort_folders_first" => insert_friendly_default(
                out,
                "com.apple.finder",
                FriendlyDefaultSpec {
                    section: "finder",
                    key,
                    defaults_key: "_FXSortFoldersFirst",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "save_new_documents_to_cloud" => insert_friendly_default(
                out,
                "NSGlobalDomain",
                FriendlyDefaultSpec {
                    section: "finder",
                    key,
                    defaults_key: "NSDocumentSaveNewDocumentsToCloud",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "show_all_files" => insert_friendly_default(
                out,
                "com.apple.finder",
                FriendlyDefaultSpec {
                    section: "finder",
                    key,
                    defaults_key: "AppleShowAllFiles",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "show_pathbar" => insert_friendly_default(
                out,
                "com.apple.finder",
                FriendlyDefaultSpec {
                    section: "finder",
                    key,
                    defaults_key: "ShowPathbar",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "show_status_bar" => insert_friendly_default(
                out,
                "com.apple.finder",
                FriendlyDefaultSpec {
                    section: "finder",
                    key,
                    defaults_key: "ShowStatusBar",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "show_extensions_warning" => insert_friendly_default(
                out,
                "com.apple.finder",
                FriendlyDefaultSpec {
                    section: "finder",
                    key,
                    defaults_key: "FXEnableExtensionChangeWarning",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "preferred_view_style" => match value {
                toml::Value::String(s) => {
                    let mapped = match s.as_str() {
                        "icon" => Some("icnv"),
                        "list" => Some("Nlsv"),
                        "column" => Some("clmv"),
                        "gallery" => Some("glyv"),
                        _ => None,
                    };
                    if let Some(mapped) = mapped {
                        out.insert(
                            (
                                "com.apple.finder".to_string(),
                                "FXPreferredViewStyle".to_string(),
                            ),
                            toml::Value::String(mapped.to_string()),
                        );
                    } else {
                        warn!(
                            "[bootstrap.settings.macos.finder].preferred_view_style: invalid value \
                             (expected icon, list, column, or gallery)"
                        );
                    }
                }
                _ => warn!(
                    "[bootstrap.settings.macos.finder].preferred_view_style: unsupported value type \
                     (expected string)"
                ),
            },
            _ => warn!("[bootstrap.settings.macos.finder].{key}: unknown key, ignoring entry"),
        }
    }
}

fn merge_keyboard_defaults(
    out: &mut IndexMap<(String, String), toml::Value>,
    entries: &IndexMap<String, toml::Value>,
) {
    for (key, value) in entries {
        match key.as_str() {
            "automatic_capitalization" => insert_friendly_default(
                out,
                "NSGlobalDomain",
                FriendlyDefaultSpec {
                    section: "keyboard",
                    key,
                    defaults_key: "NSAutomaticCapitalizationEnabled",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "automatic_spelling_correction" => insert_friendly_default(
                out,
                "NSGlobalDomain",
                FriendlyDefaultSpec {
                    section: "keyboard",
                    key,
                    defaults_key: "NSAutomaticSpellingCorrectionEnabled",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "key_repeat" => insert_friendly_default(
                out,
                "NSGlobalDomain",
                FriendlyDefaultSpec {
                    section: "keyboard",
                    key,
                    defaults_key: "KeyRepeat",
                    expected: is_integer,
                    expected_type: "integer",
                },
                value.clone(),
            ),
            "initial_key_repeat" => insert_friendly_default(
                out,
                "NSGlobalDomain",
                FriendlyDefaultSpec {
                    section: "keyboard",
                    key,
                    defaults_key: "InitialKeyRepeat",
                    expected: is_integer,
                    expected_type: "integer",
                },
                value.clone(),
            ),
            "press_and_hold" => insert_friendly_default(
                out,
                "NSGlobalDomain",
                FriendlyDefaultSpec {
                    section: "keyboard",
                    key,
                    defaults_key: "ApplePressAndHoldEnabled",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "fn_state" => insert_friendly_default(
                out,
                "NSGlobalDomain",
                FriendlyDefaultSpec {
                    section: "keyboard",
                    key,
                    defaults_key: "com.apple.keyboard.fnState",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            _ => warn!("[bootstrap.settings.macos.keyboard].{key}: unknown key, ignoring entry"),
        }
    }
}

fn merge_trackpad_defaults(
    out: &mut IndexMap<(String, String), toml::Value>,
    entries: &IndexMap<String, toml::Value>,
) {
    for (key, value) in entries {
        match key.as_str() {
            "tap_to_click" => insert_friendly_multi_domain_default(
                out,
                &[
                    "com.apple.AppleMultitouchTrackpad",
                    "com.apple.driver.AppleBluetoothMultitouch.trackpad",
                ],
                FriendlyDefaultSpec {
                    section: "trackpad",
                    key,
                    defaults_key: "Clicking",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            "three_finger_drag" => insert_friendly_multi_domain_default(
                out,
                &[
                    "com.apple.AppleMultitouchTrackpad",
                    "com.apple.driver.AppleBluetoothMultitouch.trackpad",
                ],
                FriendlyDefaultSpec {
                    section: "trackpad",
                    key,
                    defaults_key: "TrackpadThreeFingerDrag",
                    expected: is_bool,
                    expected_type: "bool",
                },
                value.clone(),
            ),
            _ => warn!("[bootstrap.settings.macos.trackpad].{key}: unknown key, ignoring entry"),
        }
    }
}

/// Aggregate `[bootstrap.linux.systemd.units]` across all loaded config files.
///
/// Unit names union global -> local; a more local config replaces the full
/// unit declaration from a global config. Invalid entries warn and are skipped.
/// A unit that shares its name with a user service is an error.
pub fn systemd_from_config(config: &Config) -> Result<Vec<SystemdRequest>> {
    let units = raw_systemd_units(config);
    unit_conflicts::check_units(config, &units)?;
    #[cfg(target_os = "linux")]
    if !units.is_empty() {
        let mut units = units;
        let mut services = services_common::raw_declarations(config, |all| {
            Some(services::prerequisite_sources(all, &units))
        })?;
        services::share_required_paths(&mut services, &mut units);
        return Ok(units);
    }
    Ok(units)
}

fn raw_systemd_units(config: &Config) -> Vec<SystemdRequest> {
    let mut merged: IndexMap<String, (Templated<SystemdTomlConfig>, PathBuf)> = IndexMap::new();
    // config_files is ordered local -> global; reverse for global -> local
    for (path, cf) in config.config_files().iter().rev() {
        if let Some(sys) = cf.bootstrap_config() {
            for (name, unit) in sys.linux.systemd.units {
                // Report before merging: a typo in a unit a more local config
                // shadows is still a typo in the file that declared it.
                for field in unit.ignored_fields() {
                    warn!(
                        "unknown field in {}: bootstrap.linux.systemd.units.{name}.{field}",
                        mise_util::file::display_path(path)
                    );
                }
                merged.insert(name, (unit, path.clone()));
            }
        }
    }
    merged.retain(|_, (unit, _)| !unit.skip);
    let mut out = vec![];
    for (name, (unit, config_path)) in merged {
        let unit = match unit.render(config, &config_path) {
            Ok(unit) => unit,
            Err(err) => {
                warn!("[bootstrap.linux.systemd.units.{name}]: {err}");
                continue;
            }
        };
        match SystemdRequest::from_toml(name, unit) {
            Ok(request) => out.push(request),
            Err(err) => warn!("[bootstrap.linux.systemd.units]: {err}"),
        }
    }
    out
}

/// `[bootstrap.macos] command_line_tools` from the most local config that sets it.
pub fn command_line_tools_from_config(config: &Config) -> bool {
    let mut wanted = false;
    // config_files is ordered local -> global; reverse for global -> local
    for cf in config.config_files().values().rev() {
        if let Some(sys) = cf.bootstrap_config()
            && let Some(value) = sys.macos.command_line_tools
        {
            wanted = value;
        }
    }
    wanted
}

/// Desired login shell from the most local config that declares it.
pub fn login_shell_from_config(config: &Config) -> Option<login_shell::LoginShellRequest> {
    let mut shell = None;
    // config_files is ordered local -> global; reverse for global -> local
    for cf in config.config_files().values().rev() {
        if let Some(sys) = cf.bootstrap_config()
            && let Some(login_shell) = sys.user.login_shell
        {
            let login_shell = match render_repo_str(config, cf.get_path(), &login_shell) {
                Ok(rendered) => rendered.trim().to_string(),
                Err(err) => {
                    warn!("[bootstrap.user].login_shell: {err}, ignoring entry");
                    continue;
                }
            };
            if login_shell.is_empty() {
                warn!("[bootstrap.user].login_shell: must not be empty, ignoring entry");
                continue;
            }
            if !Path::new(&login_shell).is_absolute() && login_shell.contains(['/', '\\']) {
                warn!(
                    "[bootstrap.user].login_shell: shell must be an absolute path or a bare shell name, ignoring entry"
                );
                continue;
            }
            shell = Some(login_shell);
        }
    }
    shell.map(|shell| login_shell::LoginShellRequest { shell })
}

/// Aggregate `[bootstrap.mise_shell_activate]` across all loaded config files.
///
/// Target keys merge global -> local, with local config overriding broader
/// config. Shell keys are shortcuts that expand to that shell's default target
/// files before target-specific keys in the same config are applied. Explicit
/// `[dotfiles]` edits for the same rc file/id win over the generated shell
/// activation edit.
pub fn shell_activation_from_config(config: &Config) -> Vec<ShellActivationRequest> {
    shell_activation_from_config_files(&config.config_files())
}

pub fn shell_activation_from_config_files(config_files: &ConfigMap) -> Vec<ShellActivationRequest> {
    // a declaration owns its target even while its source does not render
    let (explicit_files, explicit_edits) = files::keeping_failed_sources(|| {
        (
            files::files_from_config_files(config_files),
            edits::edits_from_config_files(config_files),
        )
    });
    let mut merged: IndexMap<ShellActivationTarget, Option<ShellActivationMode>> = IndexMap::new();
    // config_files is ordered local -> global; reverse for global -> local
    for cf in config_files.values().rev() {
        if let Some(sys) = cf.bootstrap_config() {
            let mut shell_entries = vec![];
            let mut target_entries = vec![];
            for (key, value) in sys.mise_shell_activate {
                if let Some(shell) = ShellActivationShell::parse(&key) {
                    shell_entries.push((key, shell, value));
                } else if let Some(target) = ShellActivationTarget::parse(&key) {
                    target_entries.push((key, target, value));
                } else {
                    warn!(
                        "[bootstrap.mise_shell_activate]: unknown target '{key}' \
                         (expected {}), ignoring entry",
                        ShellActivationTarget::expected_keys()
                    );
                    continue;
                };
            }
            for (key, shell, value) in shell_entries {
                match shell_activation_setting(&key, value)
                    .filter(|setting| shell_activation_mode_supported(&key, shell, setting))
                {
                    Some(setting) => {
                        for &target in shell.default_targets() {
                            merge_shell_activation_target(&mut merged, target, setting);
                        }
                    }
                    None => {
                        warn_shell_activation_invalid_shell_retains_broader(&merged, &key, shell);
                    }
                }
            }
            for (key, target, value) in target_entries {
                match shell_activation_setting(&key, value).filter(|setting| {
                    shell_activation_mode_supported(&key, target.shell(), setting)
                }) {
                    Some(setting) => {
                        merge_shell_activation_target(&mut merged, target, setting);
                    }
                    None => {
                        warn_shell_activation_invalid_target_retains_broader(&merged, &key, target);
                    }
                }
            }
        }
    }
    merged
        .into_iter()
        .filter_map(|(target, mode)| {
            mode.and_then(|mode| {
                let request = ShellActivationRequest::new(target, mode);
                // Tracking only observes a file; it writes nothing, so the
                // activation block still belongs to bootstrap.
                if explicit_files.iter().any(|file| {
                    file.mode != files::FileMode::Track && file.target == request.edit.path
                }) {
                    debug!(
                        "bootstrap: shell activation for {} skipped because [dotfiles] owns {}",
                        target.name(),
                        request.edit.path_raw
                    );
                    return None;
                }
                if explicit_edits
                    .iter()
                    .any(|edit| edit.path == request.edit.path && edit.id == request.edit.id)
                {
                    debug!(
                        "bootstrap: shell activation for {} skipped because [dotfiles] owns {}/{}",
                        target.name(),
                        request.edit.path_raw,
                        request.edit.id
                    );
                    None
                } else {
                    Some(request)
                }
            })
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct ShellActivationSetting {
    enabled: bool,
    mode: Option<ShellActivationMode>,
}

fn merge_shell_activation_target(
    merged: &mut IndexMap<ShellActivationTarget, Option<ShellActivationMode>>,
    target: ShellActivationTarget,
    setting: ShellActivationSetting,
) {
    let mode = setting
        .enabled
        .then(|| setting.mode.unwrap_or_else(|| target.default_mode()));
    merged.insert(target, mode);
}

fn shell_activation_mode_supported(
    key: &str,
    shell: ShellActivationShell,
    setting: &ShellActivationSetting,
) -> bool {
    let Some(mode) = setting.mode.filter(|mode| !mode.supported_by(shell)) else {
        return true;
    };
    warn!(
        "[bootstrap.mise_shell_activate.{key}]: mode \"{}\" is only supported for fish, \
         ignoring entry",
        mode.name()
    );
    false
}

fn shell_activation_setting(key: &str, value: toml::Value) -> Option<ShellActivationSetting> {
    match value {
        toml::Value::Boolean(enabled) => Some(ShellActivationSetting {
            enabled,
            mode: None,
        }),
        toml::Value::String(mode) => {
            let Some(mode) = ShellActivationMode::parse(&mode) else {
                warn!(
                    "[bootstrap.mise_shell_activate.{key}]: expected \"activate\", \"shims\", or \"auto\", \
                     ignoring entry"
                );
                return None;
            };
            Some(ShellActivationSetting {
                enabled: true,
                mode: Some(mode),
            })
        }
        toml::Value::Table(table) => {
            let unknown = table
                .keys()
                .filter(|key| !matches!(key.as_str(), "enabled" | "mode"))
                .cloned()
                .collect::<Vec<_>>();
            if !unknown.is_empty() {
                warn!(
                    "[bootstrap.mise_shell_activate.{key}]: unknown field(s) {}, ignoring entry",
                    unknown.join(", ")
                );
                return None;
            }
            let enabled = match table.get("enabled") {
                Some(toml::Value::Boolean(enabled)) => *enabled,
                Some(_) => {
                    warn!(
                        "[bootstrap.mise_shell_activate.{key}].enabled: expected bool, \
                         ignoring entry"
                    );
                    return None;
                }
                None => {
                    warn!("[bootstrap.mise_shell_activate.{key}]: missing enabled, ignoring entry");
                    return None;
                }
            };
            let mode = match table.get("mode") {
                Some(toml::Value::String(mode)) => {
                    let Some(mode) = ShellActivationMode::parse(mode) else {
                        warn!(
                            "[bootstrap.mise_shell_activate.{key}].mode: expected \"activate\", \
                             \"shims\", or \"auto\", ignoring entry"
                        );
                        return None;
                    };
                    Some(mode)
                }
                Some(_) => {
                    warn!(
                        "[bootstrap.mise_shell_activate.{key}].mode: expected string, ignoring entry"
                    );
                    return None;
                }
                None => None,
            };
            Some(ShellActivationSetting { enabled, mode })
        }
        _ => {
            warn!(
                "[bootstrap.mise_shell_activate.{key}]: expected bool, \"activate\", \"shims\", \
                 \"auto\", or table, ignoring entry"
            );
            None
        }
    }
}

fn warn_shell_activation_invalid_shell_retains_broader(
    merged: &IndexMap<ShellActivationTarget, Option<ShellActivationMode>>,
    key: &str,
    shell: ShellActivationShell,
) {
    let retained = shell
        .default_targets()
        .iter()
        .filter_map(|target| {
            merged.get(target).map(|mode| {
                format!(
                    "{}={}",
                    target.name(),
                    shell_activation_setting_display(*mode)
                )
            })
        })
        .collect::<Vec<_>>();
    if !retained.is_empty() {
        warn!(
            "[bootstrap.mise_shell_activate.{key}]: invalid entry ignored; keeping broader config \
             values {}",
            retained.join(", ")
        );
    }
}

fn warn_shell_activation_invalid_target_retains_broader(
    merged: &IndexMap<ShellActivationTarget, Option<ShellActivationMode>>,
    key: &str,
    target: ShellActivationTarget,
) {
    if let Some(mode) = merged.get(&target) {
        warn!(
            "[bootstrap.mise_shell_activate.{key}]: invalid entry ignored; keeping broader config \
             value {}",
            shell_activation_setting_display(*mode)
        );
    }
}

fn shell_activation_setting_display(setting: Option<ShellActivationMode>) -> &'static str {
    match setting {
        Some(ShellActivationMode::Activate) => "activate",
        Some(ShellActivationMode::Shims) => "shims",
        Some(ShellActivationMode::Auto) => "auto",
        None => "disabled",
    }
}

/// Aggregate `[bootstrap.hooks]` across all loaded config files.
///
/// Hooks are additive and ordered global -> local. A hook value can be a string
/// command, an array of string commands, or a table with a `run` and/or `run_windows`
/// string/array.
pub fn hooks_from_config(config: &Config) -> Vec<hooks::BootstrapHook> {
    hooks_from_config_files(&config.config_files())
}

pub(crate) fn hooks_from_config_files(config_files: &ConfigMap) -> Vec<hooks::BootstrapHook> {
    let mut out = vec![];
    for cf in config_files.values().rev() {
        if let Some(sys) = cf.bootstrap_config() {
            for (phase, value) in sys.hooks {
                match hooks::BootstrapHook::from_toml(&phase, value, cf.get_path().to_path_buf()) {
                    Ok(hooks) => out.extend(hooks),
                    Err(err) => warn!("[bootstrap.hooks.{phase}]: {err}"),
                }
            }
        }
    }
    out
}

/// Build [`ManagerPackages`] from explicit CLI specs, attaching configured
/// brew tap URLs when a config is available.
///
/// Unlike the config path, malformed specs and unknown managers are hard
/// errors. CLI specs carry no version pin — pins live in the config value.
pub fn packages_from_specs_with_config(
    specs: &[String],
    config: Option<&Config>,
) -> jdx_err::Result<Vec<ManagerPackages>> {
    let config_files = config
        .map(|config| config.config_files())
        .unwrap_or_default();
    packages_from_specs_with_config_files(specs, &config_files)
}

#[cfg(unix)]
/// The unprefixed entry that declares the app `macos-app:<name>`, under its own spelling or the
/// one it gives that manager.
///
/// Only an entry with a cask or a download can declare an app. One that is valid wins over one
/// the whole config would skip, then one enabled here over one for another OS or environment,
/// and one that installs over one that removes.
fn unprefixed_app_declaration<'a>(
    package_configs: &'a IndexMap<String, PackageTomlConfig>,
    name: &str,
) -> Option<&'a PackageTomlConfig> {
    package_configs
        .iter()
        .filter(|(key, package)| {
            !key.contains(':')
                && package.name_for("macos-app").unwrap_or(key) == name
                && (package.app_cask().is_some() || package.app_fields().is_some())
        })
        .map(|(_, package)| package)
        .min_by_key(|package| {
            // the checks a named package goes through, so that a bad entry hides no good one
            let valid = match package.app_cask() {
                Some((cask, version)) => {
                    !package.has_app_download_fields()
                        && validate_app_cask(name, cask, version).is_ok()
                }
                None => package
                    .app_fields()
                    .is_some_and(|(url, sha256, artifact, version)| {
                        AppSpec::parse(name, url, sha256, artifact, version).is_ok()
                    }),
            };
            let active = package.is_os_supported()
                && package.is_env_supported(crate::host::mise_env_with_auto());
            (
                !valid,
                !active,
                package.desired() == mise_system_packages::PackageDesiredState::Absent,
            )
        })
}

/// `packages_from_specs_with_config` against a specific set of config files.
///
/// An explicit spec is not filtered by `os`/`env` — naming a package on the
/// command line is the decision — but brew-cask options still come from the
/// config so that `mise bootstrap packages apply brew-cask:firefox` adopts
/// exactly what a full `mise bootstrap` would. Adoption is the documented way
/// to migrate an app bundle without replacing it, and replacing it is what
/// puts macOS Privacy & Security grants at risk.
fn packages_from_specs_with_config_files(
    specs: &[String],
    config_files: &ConfigMap,
) -> jdx_err::Result<Vec<ManagerPackages>> {
    let brew_taps = brew_taps_from_config_files(config_files);
    #[cfg(unix)]
    let brew_adopt = brew_adopt_from_config_files(config_files);
    #[cfg(unix)]
    let brew_homebrew_metadata = brew_homebrew_metadata_from_config_files(config_files);
    // Naming a package installs it, so a skip does not hide how it is declared.
    // The declaration it skips stays as it is; a skipped entry's own keys count
    // only when no entry that is not skipped declares that key: of those, one
    // that applies here beats one that does not, then the higher one wins.
    let mut package_configs: IndexMap<String, PackageTomlConfig> = IndexMap::new();
    let mut from_skip = std::collections::HashSet::new();
    for (spec, mut package) in config_files
        .values()
        .rev()
        .filter_map(|cf| cf.bootstrap_config())
        .flat_map(|sys| sys.packages)
    {
        if package.is_skip() {
            let applies = |package: &PackageTomlConfig| {
                package.is_os_supported()
                    && package.is_env_supported(crate::host::mise_env_with_auto())
            };
            let keep = package_configs.get(&spec).is_some_and(|lower| {
                !from_skip.contains(&spec) || (applies(lower) && !applies(&package))
            });
            if keep || !package.declares_options() {
                continue;
            }
            from_skip.insert(spec.clone());
            if let PackageTomlConfig::Options(options) = &mut package {
                options.skip = false;
            }
        } else {
            from_skip.remove(&spec);
        }
        package_configs.insert(spec, package);
    }
    let mut rpms = BTreeMap::new();
    let mut snap_options = BTreeMap::new();
    let mut winget_options = BTreeMap::new();
    #[cfg(unix)]
    let mut cask_adopt = BTreeSet::new();
    #[cfg(unix)]
    let mut cask_homebrew_metadata = false;
    #[cfg(unix)]
    let mut cask_appdirs = BTreeMap::new();
    #[cfg(unix)]
    for (spec, configured) in &package_configs {
        let Some(name) = spec.strip_prefix("brew-cask:") else {
            continue;
        };
        if !configured.is_os_supported()
            || !configured.is_env_supported(crate::host::mise_env_with_auto())
        {
            continue;
        }
        let Some(appdir) = configured.appdir() else {
            continue;
        };
        match crate::packages::brew::package_app_dir(appdir) {
            Ok(appdir) => {
                cask_appdirs.insert(name.to_string(), appdir.clone());
                if let Some(alias) = official_cask_alias(name) {
                    cask_appdirs.entry(alias).or_insert(appdir);
                }
            }
            Err(err) => {
                warn!("[bootstrap.packages]: {err}");
            }
        }
    }
    #[cfg(unix)]
    let mut app_specs: BTreeMap<String, AppDeclaration> = BTreeMap::new();
    #[cfg(unix)]
    let mut app_adopt = BTreeSet::new();
    // every configured formula, not only those named on the command line: one
    // of them may be installed as a dependency
    #[cfg(unix)]
    let formula_options = configured_formula_options(&package_configs, true);
    let mut by_mgr: IndexMap<String, Vec<PackageRequest>> = IndexMap::new();
    let manager_names = std::cell::LazyCell::new(all_manager_names);
    for spec in specs {
        let (mgr, name) = parse_spec(spec)?;
        let mgr = canonical_manager_name(mgr, &manager_names);
        validate_package_name(&mgr, &name)?;
        if mgr == "dnf"
            && let Some(package) = package_configs.get(&format!("dnf:{name}"))
            && let Some(download) = rpm_download(&name, package)?
        {
            rpms.insert(name.clone(), download);
        }
        // An explicit `snap:<name>` installs from the channel the config
        // declares, the same as a full `mise bootstrap` would.
        if mgr == "snap"
            && let Some(options) = configured_snap_options(&package_configs, &name)?
        {
            snap_options.insert(name.clone(), options);
        }
        if mgr == "winget"
            && let Some(options) = named_winget_options(
                &package_configs,
                &name,
                &available_manager_names(),
                &from_skip,
            )?
        {
            winget_options.insert(name.clone(), options);
        }
        // An explicit `macos-app:<name>` still needs its declaration, which
        // only the config carries. Without it there is no URL to install from,
        // and no Homebrew cask to fall back to.
        #[cfg(unix)]
        let mut app_version = None;
        #[cfg(unix)]
        if mgr == "macos-app" {
            // The prefixed key wins. Failing that, an unprefixed key may declare it.
            let configured = package_configs
                .get(&format!("{mgr}:{name}"))
                .or_else(|| unprefixed_app_declaration(&package_configs, &name))
                .ok_or_else(|| {
                    jdx_err::err!(
                        "macos-app:{name} is not declared in [bootstrap.packages]; it needs a cask, or url, sha256, artifact, and an explicit version"
                    )
                })?;
            if let Some((cask, version)) = configured.app_cask() {
                if configured.has_app_download_fields() {
                    jdx_err::bail!(
                        "macos-app:{name} sets both 'cask' and url/sha256/artifact; use one or the other"
                    );
                }
                validate_app_cask(&name, cask, version)?;
                // No version: the cask's current one is what gets installed.
                app_specs.insert(name.clone(), AppDeclaration::Cask(cask.to_string()));
            } else {
                let (url, sha256, artifact, version) =
                    configured.app_fields().ok_or_else(|| {
                        jdx_err::err!(
                            "macos-app:{name} is missing 'url'; macos-app entries need a cask, or url, sha256, artifact, and an explicit version"
                        )
                    })?;
                let parsed = AppSpec::parse(&name, url, sha256, artifact, version)?;
                app_version = Some(parsed.version.clone());
                app_specs.insert(name.clone(), AppDeclaration::Download(parsed));
            }
            if configured.adopt().unwrap_or(false) {
                app_adopt.insert(name.clone());
            }
        }
        let tap_url = if is_brew_manager(&mgr) {
            brew_tap_name(&name).and_then(|tap| brew_taps.get(tap).cloned())
        } else {
            None
        };
        #[cfg(unix)]
        if mgr == "brew-cask" {
            // The config key as written wins. Failing that, the one other
            // spelling that provably names the same cask is consulted, so a
            // spec and a config entry that disagree only about the official
            // tap prefix still line up. A spec matching neither gets the
            // `[bootstrap.brew]` default.
            let alias = official_cask_alias(&name);
            let configured = package_configs.get(&format!("{mgr}:{name}")).or_else(|| {
                alias
                    .as_deref()
                    .and_then(|alias| package_configs.get(&format!("{mgr}:{alias}")))
            });
            if configured
                .and_then(PackageTomlConfig::adopt)
                .unwrap_or(brew_adopt)
            {
                cask_adopt.insert(name.clone());
            }
            if brew_homebrew_metadata {
                cask_homebrew_metadata = true;
            }
            if let Some(appdir) = configured.and_then(PackageTomlConfig::appdir) {
                match crate::packages::brew::package_app_dir(appdir) {
                    Ok(appdir) => {
                        cask_appdirs.insert(name.clone(), appdir.clone());
                        if let Some(alias) = official_cask_alias(&name) {
                            cask_appdirs.entry(alias).or_insert(appdir);
                        }
                    }
                    Err(err) => {
                        // Explicit package selection preserves the same
                        // fallback as a full bootstrap: the invalid override
                        // is ignored while the cask itself is still applied.
                        warn!("[bootstrap.packages]: {err}");
                    }
                }
            }
        }
        #[cfg(unix)]
        let version = app_version;
        #[cfg(not(unix))]
        let version = None;
        let requests = by_mgr.entry(mgr).or_default();
        let request = PackageRequest {
            name,
            version,
            tap_url,
            desired: packages::PackageDesiredState::Present,
        };
        if !requests.contains(&request) {
            requests.push(request);
        }
    }
    #[cfg(unix)]
    let mut options = {
        let mut options = IndexMap::new();
        if !cask_adopt.is_empty() || !cask_appdirs.is_empty() || cask_homebrew_metadata {
            options.insert(
                "brew-cask".to_string(),
                ManagerPackageOptions::BrewCask {
                    adopt: cask_adopt,
                    appdirs: cask_appdirs,
                    homebrew_metadata: cask_homebrew_metadata,
                },
            );
        }
        if !app_specs.is_empty() {
            options.insert(
                "macos-app".to_string(),
                ManagerPackageOptions::MacosApp {
                    specs: app_specs,
                    adopt: app_adopt,
                },
            );
        }
        insert_formula_options(formula_options, &mut options);
        options
    };
    #[cfg(not(unix))]
    let mut options = IndexMap::new();
    insert_package_sources(config_files, &mut options);
    if !rpms.is_empty() {
        attach_rpms(options.entry("dnf".to_string()).or_default(), rpms);
    }
    insert_snap_options(snap_options, &mut options);
    insert_winget_options(winget_options, &mut options);
    resolve_managers(by_mgr, options, &brew_taps, ResolveOpts { strict: true })
}

/// The equivalent spelling of a cask from the official tap, if it has one.
///
/// `brew_tap_name` reports no tap for `homebrew/cask/<token>`, so it and the
/// bare `<token>` resolve to the same cask from the same API URL, and a
/// per-package option written against either applies to both. No other tap
/// has that property: two taps can ship the same token, and each is a
/// different cask from a different source, so their names are not
/// interchangeable.
#[cfg(unix)]
fn official_cask_alias(name: &str) -> Option<String> {
    match name.split('/').collect::<Vec<_>>()[..] {
        ["homebrew", "cask", token] if !token.is_empty() => Some(token.to_string()),
        [token] if !token.is_empty() => Some(format!("homebrew/cask/{token}")),
        _ => None,
    }
}

fn is_brew_manager(mgr: &str) -> bool {
    matches!(mgr, "brew" | "brew-cask")
}

fn is_opaque_package_manager(mgr: &str) -> bool {
    is_brew_manager(mgr) || matches!(mgr, "mas" | "nix")
}

fn normalize_use_spec_package_name<'a>(mgr: &str, name: &'a str) -> jdx_err::Result<&'a str> {
    if ["mas", "windows-capability"].contains(&mgr)
        && let Some(name) = name.strip_suffix("@latest")
    {
        if name.is_empty() {
            bail!("invalid system package spec: expected '<manager>:<package>[@version]'");
        }
        return Ok(name);
    }
    Ok(name)
}

fn validate_package_name(mgr: &str, name: &str) -> jdx_err::Result<()> {
    if mgr == "nix" {
        packages::nix::Installable::parse(name)?;
    }
    if mgr == "mas" && !packages::mas::is_adam_id(name) {
        bail!("mas app IDs must be numeric ADAM IDs (e.g. \"mas:497799835\")");
    }
    if mgr == "snap" {
        packages::snap::validate_name(name)?;
    }
    if mgr == "windows-capability" {
        packages::windows_capability::validate_name(name)?;
    }
    if mgr == "macports" {
        // `use` passes `name@version`; the version is split off later
        packages::macports::validate_name(name.rsplit_once('@').map_or(name, |(name, _)| name))?;
    }
    Ok(())
}

/// The snap options on a `[bootstrap.packages]` entry, checked. Options on
/// another manager's entry warn and are ignored. A bad channel is an error
/// rather than ignored, because installing from the default channel instead
/// would put the wrong build on the machine.
fn snap_options_for(
    mgr: &str,
    name: &str,
    package: &PackageTomlConfig,
) -> jdx_err::Result<Option<packages::snap::SnapOptions>> {
    let Some(options) = package.snap_options() else {
        return Ok(None);
    };
    if mgr != "snap" {
        warn!(
            "[bootstrap.packages]: channel and classic are only supported for snap entries; ignoring them for '{mgr}:{name}'"
        );
        return Ok(None);
    }
    if let Some(channel) = &options.channel {
        packages::snap::validate_channel(name, channel)?;
    }
    Ok(Some(options))
}

/// The winget options on a `[bootstrap.packages]` entry, checked. Options on
/// another manager's entry warn and are ignored. A bad value is an error, since
/// installing without it could put the package in the wrong place.
fn winget_options_for(
    mgr: &str,
    name: &str,
    package: &PackageTomlConfig,
) -> jdx_err::Result<Option<packages::winget::WingetOptions>> {
    let Some(options) = package.winget_options() else {
        return Ok(None);
    };
    if mgr != "winget" {
        warn!(
            "[bootstrap.packages]: scope, installer_type and override are only supported for winget entries; ignoring them for '{mgr}:{name}'"
        );
        return Ok(None);
    }
    options.validate(name)?;
    Ok(Some(options))
}

/// Collect export declarations before manager validation can warn and skip an
/// invalid entry. Export must either represent the entire selection or fail.
pub fn nix_packages_for_export(config: &Config) -> Vec<(String, PackageTomlConfig)> {
    let environments = crate::host::mise_env_with_auto();
    package_configs_from_config_files(&config.config_files())
        .into_iter()
        .filter(|(spec, package)| {
            spec.starts_with("nix:")
                && package.is_os_supported()
                && package.is_env_supported(environments)
                && package.desired() == packages::PackageDesiredState::Present
                && !package.is_skip()
        })
        .collect()
}

pub fn brew_taps_from_config(config: &Config) -> IndexMap<String, String> {
    brew_taps_from_config_files(&config.config_files())
}

/// `[bootstrap.apt.sources]` across `config_files`: a more local config
/// replaces a source of the same name. An invalid entry warns and is skipped,
/// as an invalid package entry is.
fn apt_sources_from_config_files(
    config_files: &ConfigMap,
) -> Vec<packages::apt_sources::AptSource> {
    let mut merged: IndexMap<String, toml::Value> = IndexMap::new();
    for cf in config_files.values().rev() {
        if let Some(sys) = cf.bootstrap_config() {
            for (name, source) in sys.apt.sources {
                merged.insert(name, source);
            }
        }
    }
    merged
        .into_iter()
        .filter_map(|(name, value)| {
            let parsed = value
                .try_into::<packages::apt_sources::AptSourceTomlConfig>()
                .map_err(|err| jdx_err::err!("{name}: {err}"))
                .and_then(|config| packages::apt_sources::AptSource::parse(&name, config));
            match parsed {
                Ok(source) => Some(source),
                Err(err) => {
                    warn!("[bootstrap.apt.sources]: {err:#}");
                    None
                }
            }
        })
        .collect()
}

/// `[bootstrap.dnf.repos]` across `config_files`: a more local config replaces
/// a repository of the same name. An invalid entry warns and is skipped.
fn dnf_repos_from_config_files(config_files: &ConfigMap) -> Vec<packages::dnf_repos::DnfRepo> {
    let mut merged: IndexMap<String, toml::Value> = IndexMap::new();
    for cf in config_files.values().rev() {
        if let Some(sys) = cf.bootstrap_config() {
            for (name, repo) in sys.dnf.repos {
                merged.insert(name, repo);
            }
        }
    }
    merged
        .into_iter()
        .filter_map(|(name, value)| {
            let parsed = value
                .try_into::<packages::dnf_repos::DnfRepoTomlConfig>()
                .map_err(|err| jdx_err::err!("{name}: {err}"))
                .and_then(|config| packages::dnf_repos::DnfRepo::parse(&name, config));
            match parsed {
                Ok(repo) => Some(repo),
                Err(err) => {
                    warn!("[bootstrap.dnf.repos]: {err:#}");
                    None
                }
            }
        })
        .collect()
}

/// The repository options of each manager that declares repositories:
/// `[bootstrap.apt.sources]` and `[bootstrap.dnf.repos]`.
fn package_sources_from_config_files(
    config_files: &ConfigMap,
) -> Vec<(&'static str, ManagerPackageOptions)> {
    let mut out = vec![];
    let sources = apt_sources_from_config_files(config_files);
    if cfg!(target_os = "android") {
        // They are written under /etc/apt for Debian and Ubuntu packages, which
        // cannot run in Termux. Skipped so a shared config still applies.
        if !sources.is_empty() {
            debug!("[bootstrap.apt.sources] skipped (not supported on android)");
        }
    } else if !sources.is_empty() {
        out.push(("apt", ManagerPackageOptions::Apt { sources }));
    }
    let repos = dnf_repos_from_config_files(config_files);
    if !repos.is_empty() {
        out.push((
            "dnf",
            ManagerPackageOptions::Dnf {
                repos,
                rpms: BTreeMap::new(),
            },
        ));
    }
    out
}

fn insert_package_sources(
    config_files: &ConfigMap,
    options: &mut IndexMap<String, ManagerPackageOptions>,
) {
    for (manager, sources) in package_sources_from_config_files(config_files) {
        options.insert(manager.to_string(), sources);
    }
}

fn rpm_download(
    name: &str,
    package: &PackageTomlConfig,
) -> Result<Option<packages::dnf::RpmDownload>> {
    if !package.has_app_download_fields() {
        return Ok(None);
    }
    let Some((url, Some(sha256), None, "latest")) = package.app_fields() else {
        bail!(
            "dnf:{name}: an RPM download requires url and sha256 without artifact or a version pin"
        );
    };
    packages::dnf::RpmDownload::new(name, url, sha256).map(Some)
}

fn attach_rpms(
    options: &mut ManagerPackageOptions,
    rpms: BTreeMap<String, packages::dnf::RpmDownload>,
) {
    if let ManagerPackageOptions::Dnf { rpms: current, .. } = options {
        *current = rpms;
    } else {
        *options = ManagerPackageOptions::Dnf {
            repos: vec![],
            rpms,
        };
    }
}

/// The checked snap options that the config declares for `snap:<name>`.
fn configured_snap_options(
    package_configs: &IndexMap<String, PackageTomlConfig>,
    name: &str,
) -> jdx_err::Result<Option<packages::snap::SnapOptions>> {
    match package_configs.get(&format!("snap:{name}")) {
        Some(configured) => snap_options_for("snap", name, configured),
        None => Ok(None),
    }
}

/// An entry that declares a winget package.
struct WingetEntry<'a> {
    key: &'a str,
    /// The package ID, as this entry spells it.
    id: &'a str,
    package: &'a PackageTomlConfig,
}

impl WingetEntry<'_> {
    /// Whether a full apply would act on the entry instead of skipping it.
    fn applies(&self) -> bool {
        !self.package.is_skip()
            && self.package.is_os_supported()
            && self
                .package
                .is_env_supported(crate::host::mise_env_with_auto())
            && self
                .package
                .winget_options()
                .is_none_or(|options| options.validate(self.id).is_ok())
    }
}

/// The `winget:` entries for `name`, in any case: WinGet IDs ignore it.
fn prefixed_winget_entries<'a>(
    package_configs: &'a IndexMap<String, PackageTomlConfig>,
    name: &str,
) -> Vec<WingetEntry<'a>> {
    let wanted = format!("winget:{name}");
    package_configs
        .iter()
        .filter(|(key, _)| is_same_package(key, &wanted))
        .filter_map(|(key, package)| {
            let (_, id) = key.split_once(':')?;
            Some(WingetEntry { key, id, package })
        })
        .collect()
}

/// The unprefixed entries for `name` that use winget when the managers in
/// `available` are there. As in a full apply, the ones that install the package
/// go before the ones that remove it.
fn unprefixed_winget_entries<'a>(
    package_configs: &'a IndexMap<String, PackageTomlConfig>,
    name: &str,
    available: &[String],
) -> Vec<WingetEntry<'a>> {
    let mut entries = package_configs
        .iter()
        .filter(|(key, _)| !key.contains(':'))
        .map(|(key, package)| WingetEntry {
            key,
            id: package.name_for("winget").unwrap_or(key),
            package,
        })
        .filter(|entry| entry.id.eq_ignore_ascii_case(name))
        .filter(|entry| {
            resolve_unprefixed(entry.key, entry.package, available)
                .is_ok_and(|(manager, _)| manager == "winget")
        })
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.package.desired() == packages::PackageDesiredState::Absent);
    entries
}

/// Reject entries for one package that set different options.
fn check_winget_entries_agree<'a>(
    entries: impl IntoIterator<Item = &'a WingetEntry<'a>>,
) -> jdx_err::Result<()> {
    let mut entries = entries.into_iter();
    let Some(first) = entries.next() else {
        return Ok(());
    };
    if let Some(other) =
        entries.find(|other| other.package.winget_options() != first.package.winget_options())
    {
        bail!(
            "'{}' and '{}' in [bootstrap.packages] name the same package but set a different scope, installer_type or override; declare it once",
            first.key,
            other.key
        );
    }
    Ok(())
}

/// The options that a full apply would use for `winget:<name>`, for a package
/// named on the command line. `skipped` are the keys that `skip = true` takes
/// out of a full apply. Like a full apply, it skips entries that do not apply
/// here, rejects prefixed ones that disagree, and uses the first unprefixed one
/// when there is no prefixed one. Naming a package also installs one whose
/// entries all do not apply here, so then those count.
fn named_winget_options(
    package_configs: &IndexMap<String, PackageTomlConfig>,
    name: &str,
    available: &[String],
    skipped: &std::collections::HashSet<String>,
) -> jdx_err::Result<Option<packages::winget::WingetOptions>> {
    let prefixed = prefixed_winget_entries(package_configs, name);
    let unprefixed = unprefixed_winget_entries(package_configs, name, available);
    let applies = |entry: &&WingetEntry| entry.applies() && !skipped.contains(entry.key);
    check_winget_entries_agree(prefixed.iter().filter(applies))?;
    let entries = || prefixed.iter().chain(&unprefixed);
    let entry = entries()
        .find(applies)
        .or_else(|| entries().find(|entry| entry.id == name))
        .or_else(|| entries().next());
    match entry {
        Some(entry) => winget_options_for("winget", name, entry.package),
        None => Ok(None),
    }
}

/// The options of the entry that `use` updates in the file it writes: the one
/// with the same spelling, or else the first. Other spellings in that file must
/// agree with it, or the next full apply would fail.
fn written_winget_options(
    declared: &IndexMap<String, PackageTomlConfig>,
    name: &str,
) -> jdx_err::Result<Option<packages::winget::WingetOptions>> {
    let entries = prefixed_winget_entries(declared, name);
    let Some(written) = entries
        .iter()
        .find(|entry| entry.id == name)
        .or_else(|| entries.first())
    else {
        return Ok(None);
    };
    // `use` replaces a skipped entry with a plain one, without its options
    let plain = PackageTomlConfig::Version("latest".to_string());
    let written = &WingetEntry {
        package: if written.package.is_skip() {
            &plain
        } else {
            written.package
        },
        ..*written
    };
    let others = entries.iter().filter(|entry| entry.applies());
    check_winget_entries_agree(std::iter::once(written).chain(others))?;
    winget_options_for("winget", name, written.package)
}

/// The `[bootstrap.packages]` table written in the config file at `path`, or
/// an empty one when the file does not exist.
///
/// Reads the TOML directly instead of loading the config: loading runs the
/// trust check, which a dry run must not prompt for or record. Nothing here
/// acts on the file; a real `use` loads it, trust check included, before it
/// installs. Safe mode skips that trust check, so a project file's packages
/// are dropped here as loading would drop its `[bootstrap]` section.
pub fn declared_packages_in_file(
    path: &Path,
) -> jdx_err::Result<IndexMap<String, PackageTomlConfig>> {
    #[derive(Default, Deserialize)]
    struct File {
        #[serde(default)]
        bootstrap: Bootstrap,
    }
    #[derive(Default, Deserialize)]
    struct Bootstrap {
        #[serde(default)]
        packages: IndexMap<String, PackageTomlConfig>,
    }
    use jdx_err::WrapErr;

    if !path.exists() || crate::host::safe_mode_ignores_bootstrap(path) {
        return Ok(IndexMap::new());
    }
    let file: File = toml::from_str(&mise_util::file::read_to_string(path)?)
        .wrap_err_with(|| format!("failed to parse {}", mise_util::file::display_path(path)))?;
    Ok(file.bootstrap.packages)
}

/// Give the snap and winget entries of `mgrs` the options of the entry `use`
/// writes, for `use`, which builds its requests without the config.
/// `declared` is the `[bootstrap.packages]` table of the file `use` writes.
///
/// `use` keeps a table entry's options when that file already declares the
/// package and writes a plain `"latest"` entry otherwise, so the options come
/// from the file's own declaration and nothing else. Inheriting from other
/// configs would install with options the written entry does not carry.
pub fn attach_entry_options(
    declared: &IndexMap<String, PackageTomlConfig>,
    mgrs: &mut [ManagerPackages],
) -> jdx_err::Result<()> {
    for mp in mgrs.iter_mut().filter(|mp| mp.manager.name() == "dnf") {
        let mut rpms = BTreeMap::new();
        for request in &mp.requests {
            if let Some(package) = declared.get(&format!("dnf:{}", request.name))
                && !package.is_skip()
                && let Some(download) = rpm_download(&request.name, package)?
            {
                if request.version.is_some() {
                    bail!(
                        "dnf:{}: an RPM download cannot be pinned to a version",
                        request.name
                    );
                }
                rpms.insert(request.name.clone(), download);
            }
        }
        attach_rpms(&mut mp.options, rpms);
    }
    for mp in mgrs.iter_mut().filter(|mp| mp.manager.name() == "snap") {
        let mut packages = BTreeMap::new();
        for request in &mp.requests {
            if let Some(options) = configured_snap_options(declared, &request.name)? {
                packages.insert(request.name.clone(), options);
            }
        }
        if !packages.is_empty() {
            mp.options = ManagerPackageOptions::Snap { packages };
        }
    }
    for mp in mgrs.iter_mut().filter(|mp| mp.manager.name() == "winget") {
        let mut packages = BTreeMap::new();
        for request in &mp.requests {
            if let Some(options) = written_winget_options(declared, &request.name)? {
                packages.insert(request.name.clone(), options);
            }
        }
        if !packages.is_empty() {
            mp.options = ManagerPackageOptions::Winget { packages };
        }
        packages::winget::check_option_conflicts(&mp.requests, &mp.options)?;
    }
    Ok(())
}

/// What a dry run of `use` would write: the file, its entries now, and the
/// `(key, version)` entries to be written.
#[cfg(unix)]
pub struct UnwrittenPackages<'a> {
    pub path: &'a Path,
    pub declared: &'a IndexMap<String, PackageTomlConfig>,
    pub written: &'a [(String, String)],
}

/// Attach the configured formula options to the brew requests of `use`, as a
/// later apply would read them from every loaded config. Unlike snap options
/// these are inherited, since they also decide how a dependency that another
/// config declares is built. `config` is the one loaded after writing; a dry
/// run passes `unwritten` to preview the change.
#[cfg(unix)]
pub fn attach_formula_options(
    config: &Config,
    unwritten: Option<UnwrittenPackages>,
    mgrs: &mut [ManagerPackages],
) {
    let config_files = config.config_files();
    let merged = match unwritten {
        None => package_configs_from_config_files(&config_files),
        Some(change) => preview_package_configs(&config_files, change),
    };
    let formula_options = configured_formula_options(&merged, true);
    for mp in mgrs.iter_mut().filter(|mp| mp.manager.name() == "brew") {
        match &mut mp.options {
            ManagerPackageOptions::Brew {
                formula_options: current,
                ..
            } => *current = formula_options.clone(),
            _ if !formula_options.is_empty() => {
                mp.options = ManagerPackageOptions::Brew {
                    taps: BTreeMap::new(),
                    formula_options: formula_options.clone(),
                };
            }
            _ => {}
        }
    }
}

/// The loaded package entries with a dry run's change applied. A file that is
/// loaded is changed where it ranks; one that is not yet loaded is previewed
/// as overriding the others for the entries it writes.
#[cfg(unix)]
fn preview_package_configs(
    config_files: &ConfigMap,
    change: UnwrittenPackages,
) -> IndexMap<String, PackageTomlConfig> {
    let mut target = change.declared.clone();
    for (key, version) in change.written {
        match target.get_mut(key) {
            Some(PackageTomlConfig::Options(options)) if !options.skip => {
                options.state = mise_config::packages::PackageDesiredStateTomlConfig::Present;
            }
            _ => {
                target.insert(key.clone(), PackageTomlConfig::Version(version.clone()));
            }
        }
    }
    let path = mise_util::file::desymlink_path(change.path);
    let mut merged = IndexMap::new();
    let mut loaded = false;
    // config_files is ordered local -> global; reverse for global -> local
    for (file, cf) in config_files.iter().rev() {
        if mise_util::file::desymlink_path(file) == path {
            loaded = true;
            merged.extend(target.clone());
        } else if let Some(sys) = cf.bootstrap_config() {
            merged.extend(sys.packages);
        }
    }
    if !loaded {
        merged.extend(target);
    }
    merged
}

/// Give the apt and dnf entries of `mgrs` the `[bootstrap.apt.sources]` and
/// `[bootstrap.dnf.repos]` they install from, for callers that build requests
/// without the config: a tool's system dependencies and `packages use`. They
/// install named packages, so they add sources but remove none; a source
/// declared absent is left to a run of the whole config.
pub fn attach_package_sources(config: &Config, mgrs: &mut [ManagerPackages]) {
    for (manager, mut sources) in package_sources_from_config_files(&config.config_files()) {
        drop_absent_sources(&mut sources);
        for mp in mgrs.iter_mut().filter(|mp| mp.manager.name() == manager) {
            mp.options = sources.clone();
        }
    }
}

/// Leave out the apt sources declared absent, for a run that installs named
/// packages or upgrades, and must not remove sources.
pub(crate) fn drop_absent_sources(options: &mut ManagerPackageOptions) {
    if let ManagerPackageOptions::Apt { sources } = options {
        sources.retain(|source| source.kind != packages::apt_sources::AptSourceKind::Absent);
    }
}

fn brew_taps_from_config_files(config_files: &ConfigMap) -> IndexMap<String, String> {
    let mut brew_taps: IndexMap<String, String> = IndexMap::new();
    for cf in config_files.values().rev() {
        if let Some(sys) = cf.bootstrap_config() {
            for (tap, url) in sys.brew.taps {
                brew_taps.insert(tap, url);
            }
        }
    }
    brew_taps
}

#[cfg(unix)]
fn brew_adopt_from_config_files(config_files: &ConfigMap) -> bool {
    let mut adopt = false;
    for cf in config_files.values().rev() {
        if let Some(value) = cf.bootstrap_config().and_then(|system| system.brew.adopt) {
            adopt = value;
        }
    }
    adopt
}

#[cfg(unix)]
fn brew_homebrew_metadata_from_config_files(config_files: &ConfigMap) -> bool {
    let mut enabled = false;
    for cf in config_files.values().rev() {
        if let Some(value) = cf
            .bootstrap_config()
            .and_then(|system| system.brew.homebrew_metadata)
        {
            enabled = value;
        }
    }
    enabled
}

#[derive(Clone, Copy)]
struct ResolveOpts {
    /// Unknown or settings-excluded managers are hard errors rather than
    /// warnings that skip the entry.
    strict: bool,
}

/// The name of every package manager, built in or from a plugin.
fn all_manager_names() -> Vec<String> {
    packages::all_managers()
        .into_iter()
        .map(|manager| manager.name().to_string())
        .collect()
}

/// The identity of a plugin name: `foo_bar`, `foo-bar` and `FooBar` are the same plugin, which
/// mise installs under the kebab-case name.
pub fn plugin_identity(name: &str) -> String {
    mise_config::bootstrap::plugin_identity(name)
}

/// `mgr` as the installed manager spells it: a plugin installed as `foo-bar` answers to `foo_bar`
/// too, since mise installs plugins under the kebab-case name.
fn canonical_manager_name(mgr: String, known: &[String]) -> String {
    if known.contains(&mgr) {
        return mgr;
    }
    let id = mgr.replace('_', "-");
    known
        .iter()
        .find(|name| name.replace('_', "-") == id)
        .cloned()
        .unwrap_or(mgr)
}

/// Whether two names are spellings of one manager, as `brew_cask` and `brew-cask` are.
pub fn is_same_manager(a: &str, b: &str) -> bool {
    a.replace('_', "-") == b.replace('_', "-")
}

/// Whether `manager` takes two names for the same package. WinGet IDs are
/// case-insensitive.
fn is_same_package_name(manager: &str, a: &str, b: &str) -> bool {
    a == b || (manager == "winget" && a.eq_ignore_ascii_case(b))
}

/// Hashable form of the comparison in `is_same_package`.
fn package_identity(key: &str) -> String {
    match key.split_once(':') {
        Some(("winget", name)) => format!("winget:{}", name.to_ascii_lowercase()),
        Some((manager, name)) => format!("{}:{name}", manager.replace('_', "-")),
        None => key.to_owned(),
    }
}

/// Whether two `<manager>:<package>` keys name the same package, as `brew_cask:firefox` and
/// `brew-cask:firefox` do. WinGet IDs are case-insensitive.
pub fn is_same_package(a: &str, b: &str) -> bool {
    a == b || package_identity(a) == package_identity(b)
}

fn resolve_managers(
    by_mgr: IndexMap<String, Vec<PackageRequest>>,
    mut manager_options: IndexMap<String, ManagerPackageOptions>,
    _brew_taps: &IndexMap<String, String>,
    opts: ResolveOpts,
) -> jdx_err::Result<Vec<ManagerPackages>> {
    #[cfg(unix)]
    if by_mgr.contains_key("brew") && !_brew_taps.is_empty() {
        let entry =
            manager_options
                .entry("brew".into())
                .or_insert_with(|| ManagerPackageOptions::Brew {
                    taps: BTreeMap::new(),
                    formula_options: BTreeMap::new(),
                });
        if let ManagerPackageOptions::Brew { taps, .. } = entry {
            taps.extend(
                _brew_taps
                    .iter()
                    .map(|(tap, url)| (tap.clone(), url.clone())),
            );
        }
    }
    let ResolveOpts { strict } = opts;
    // a run for named packages adds the sources they may come from, but does
    // not remove sources: that is left to a run of the whole config
    if strict && let Some(options) = manager_options.get_mut("apt") {
        drop_absent_sources(options);
    }
    let enabled = mise_settings::Settings::get()
        .system_packages
        .managers
        .clone();
    let managers = packages::all_managers()
        .into_iter()
        .map(|manager| (manager.name().to_string(), manager))
        .collect::<IndexMap<_, _>>();
    let mut out = vec![];
    for (name, requests) in by_mgr {
        let disabled = enabled.as_ref().is_some_and(|e| !e.contains(&name));
        if disabled && strict {
            bail!(
                "manager '{name}' is excluded by the system_packages.managers setting \
                 (currently: {})",
                enabled.as_deref().unwrap_or_default().join(", ")
            );
        }
        match managers.get(&name) {
            Some(manager) => {
                // Two spellings of one package that disagree resolve by
                // machine state rather than by config, so reject the pair
                // wherever requests are aggregated — `status` included.
                packages::check_name_conflicts(manager.as_ref(), &requests)?;
                let options = manager_options.shift_remove(&name).unwrap_or_default();
                if manager.name() == "winget" {
                    packages::winget::check_option_conflicts(&requests, &options)?;
                }
                out.push(ManagerPackages {
                    manager: manager.clone(),
                    requests,
                    options,
                    disabled,
                });
            }
            None => {
                if strict {
                    bail!(
                        "unknown bootstrap package manager '{name}' — install a package plugin: mise plugin install package:{name} <url>"
                    );
                }
                // brew is compiled out on Windows — not unknown, just
                // unsupported there
                if cfg!(windows) && name == "brew" {
                    debug!("system package manager 'brew' is not supported on windows");
                } else if crate::host::loaded_config()
                    .is_some_and(|config| plugins_from_config(&*config).contains_key(&name))
                {
                    warn!(
                        "unknown bootstrap package manager '{name}' in [bootstrap.packages] — declared in [bootstrap.plugins] but not installed; run `mise bootstrap`"
                    );
                } else {
                    warn!(
                        "unknown bootstrap package manager '{name}' in [bootstrap.packages], ignoring — install a package plugin: mise plugin install package:{name} <url>"
                    );
                }
            }
        }
    }
    // A source declared absent is often what is left once its packages are
    // gone from the config, so a whole-config run removes it even when no apt
    // package is declared. Present sources still wait for a package that needs
    // them, and a run for named packages leaves sources alone.
    if !strict
        && let Some(ManagerPackageOptions::Apt { sources }) = manager_options.shift_remove("apt")
        && let Some(manager) = managers.get("apt")
    {
        let absent = sources
            .into_iter()
            .filter(|source| source.kind == packages::apt_sources::AptSourceKind::Absent)
            .collect::<Vec<_>>();
        if !absent.is_empty() {
            out.push(ManagerPackages {
                manager: manager.clone(),
                requests: vec![],
                options: ManagerPackageOptions::Apt { sources: absent },
                disabled: enabled
                    .as_ref()
                    .is_some_and(|e| !e.iter().any(|m| m == "apt")),
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::ConfigFileView;
    use std::sync::Arc;

    fn tv(s: &str) -> toml::Value {
        s.parse().unwrap()
    }

    #[test]
    fn merge_below_combines_login_items() {
        let items = |apps: &[&str], exclusive| {
            Some(login_items::LoginItemsTomlConfig {
                apps: apps.iter().map(|a| a.to_string()).collect(),
                exclusive,
            })
        };
        let mut own = BootstrapTomlConfig::default();
        own.macos.login_items = items(&["/Applications/B.app"], None);
        let mut lower = BootstrapTomlConfig::default();
        lower.macos.login_items = items(&["/Applications/A.app"], Some(true));
        own.merge_below(lower);
        let merged = own.macos.login_items.unwrap();
        assert_eq!(merged.apps, ["/Applications/A.app", "/Applications/B.app"]);
        assert_eq!(merged.exclusive, Some(true));
    }

    #[test]
    fn merge_below_keeps_included_account_tools_below_its_own() {
        let parse = |s: &str| -> BootstrapTomlConfig { toml::from_str(s).unwrap() };
        let mut own = parse(r#"tools.ci = { tools = { node = "24" } }"#);
        own.merge_below(parse(
            r#"tools.ci = { tools = { node = "22" } }
tools.deploy = { tools = { jq = "1.7.1" } }"#,
        ));
        assert_eq!(own.tools["ci"].tools["node"].versions(), ["24"]);
        assert_eq!(own.tools["deploy"].tools["jq"].versions(), ["1.7.1"]);
    }

    #[test]
    fn merge_below_ignores_case_in_windows_variables() {
        let parse = |s: &str| -> BootstrapTomlConfig { toml::from_str(s).unwrap() };
        let mut own = parse("[windows.environment.variables]\nJava_Home = 'own'\n");
        own.merge_below(parse(
            "[windows.environment.variables]\nJAVA_HOME = 'included'\nTwice = 'a'\nTWICE = 'b'\n",
        ));
        // A file that names a variable twice itself is still refused later.
        let names: Vec<_> = own.windows.environment.variables.keys().collect();
        assert_eq!(names, ["Java_Home", "Twice", "TWICE"]);
    }

    #[test]
    fn merge_below_fills_remote_vars_key_by_key() {
        let mut own = BootstrapTomlConfig::default();
        own.remote.vars.insert("user".into(), "own".into());
        let mut lower = BootstrapTomlConfig::default();
        lower.remote.vars.insert("user".into(), "shared".into());
        lower.remote.vars.insert("group".into(), "ci".into());
        own.merge_below(lower);
        assert_eq!(own.remote.vars["user"].as_str(), Some("own"));
        assert_eq!(own.remote.vars["group"].as_str(), Some("ci"));
    }

    #[test]
    fn merge_below_merges_an_included_rollout_key_by_key() {
        use mise_config::remote::{RemoteHealthCheckTomlConfig, RemoteRolloutTomlConfig};
        let mut own = BootstrapTomlConfig::default();
        own.remote.rollout = Some(RemoteRolloutTomlConfig {
            batch_size: Some(2),
            health_check: None,
        });
        let mut lower = BootstrapTomlConfig::default();
        lower.remote.rollout = Some(RemoteRolloutTomlConfig {
            batch_size: Some(1),
            health_check: Some(RemoteHealthCheckTomlConfig {
                local: Some("true".into()),
                ..Default::default()
            }),
        });
        own.merge_below(lower);
        let rollout = own.remote.rollout.unwrap();
        assert_eq!(rollout.batch_size, Some(2));
        assert_eq!(rollout.health_check.unwrap().local.as_deref(), Some("true"));

        // a rollout only in the included file still turns rolling on
        let mut own = BootstrapTomlConfig::default();
        let mut lower = BootstrapTomlConfig::default();
        lower.remote.rollout = Some(RemoteRolloutTomlConfig::default());
        own.merge_below(lower);
        assert!(own.remote.rollout.is_some());
    }

    #[test]
    fn merge_below_merges_every_spelling_of_a_settings_plugin() {
        let table = |s: &str| -> toml::Table { s.parse().unwrap() };
        let mut own = BootstrapTomlConfig::default();
        own.settings.insert("desk_plugin".into(), table("size = 4"));
        let mut lower = BootstrapTomlConfig::default();
        lower
            .settings
            .insert("Desk-Plugin".into(), table("size = 2\nblur = true"));
        own.merge_below(lower);
        assert_eq!(own.settings.len(), 1);
        let merged = &own.settings["desk-plugin"];
        // this file's value wins over the include's, whichever spelling each uses
        assert_eq!(merged["size"], toml::Value::Integer(4));
        assert_eq!(merged["blur"], toml::Value::Boolean(true));
    }

    #[test]
    fn merge_below_keeps_dots_in_a_git_subsection() {
        let table = |s: &str| -> toml::Table { s.parse().unwrap() };
        let mut own = BootstrapTomlConfig::default();
        own.settings
            .insert("git".into(), table("user.email = \"own@example.com\""));
        let mut lower = BootstrapTomlConfig::default();
        lower.settings.insert(
            "git".into(),
            table(
                "user.email = \"shared@example.com\"\n\
                 [url.\"git@github.com:\"]\ninsteadOf = \"https://github.com/\"",
            ),
        );
        own.merge_below(lower);
        let git = &own.settings["git"];
        assert_eq!(git["user"]["email"].as_str(), Some("own@example.com"));
        assert_eq!(
            git["url"]["git@github.com:"]["insteadOf"].as_str(),
            Some("https://github.com/")
        );
    }

    fn config_map_from_toml(files: &[(&str, &str)]) -> Result<(tempfile::TempDir, ConfigMap)> {
        let tmp = tempfile::tempdir()?;
        let mut config_files = ConfigMap::default();
        for (name, contents) in files {
            let path = tmp.path().join(name);
            if let Some(parent) = path.parent() {
                mise_util::file::create_dir_all(parent)?;
            }
            mise_util::file::write(&path, contents)?;
            let cf: Arc<dyn ConfigFileView> = crate::host::parse_config_file(&path)?;
            config_files.insert(path, cf);
        }
        Ok((tmp, config_files))
    }

    /// A config map lists the higher-precedence file first.
    #[cfg(unix)]
    #[test]
    fn skip_removes_inherited_entries_but_prune_keeps_them() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[
            (
                "local.toml",
                r#"
                    [bootstrap.packages]
                    "brew:jq" = { skip = true }
                    "brew:ffmpeg" = { skip = true }
                    "brew:wget" = { skip = true, os = "windows" }
                "#,
            ),
            (
                "base.toml",
                r#"
                    [bootstrap.packages]
                    "brew:jq" = "latest"
                    "brew:ffmpeg" = { state = "absent" }
                    "brew:wget" = "latest"
                "#,
            ),
        ])?;

        let (mut by_mgr, _) =
            package_requests_from_config_files(&config_files, &IndexMap::new(), true);
        let names = |requests: Vec<PackageRequest>| {
            requests
                .into_iter()
                .map(|request| request.name)
                .collect::<Vec<_>>()
        };
        // the `os = "windows"` skip does not apply here, so wget stays
        assert_eq!(
            names(by_mgr.shift_remove("brew").unwrap_or_default()),
            vec!["wget"]
        );

        // prune keeps a skipped package, even one a lower config declares absent
        let tracked = ConfigMap::default();
        let mut declared =
            prune_declarations_from_config_files(&config_files, &tracked, &["brew"])?;
        let mut kept = names(declared.take("brew"));
        kept.sort();
        assert_eq!(kept, vec!["ffmpeg", "jq", "wget"]);
        // a config that only skips declares nothing to prune against
        let (_dir, only_skips) = config_map_from_toml(&[(
            "only-skips.toml",
            r#"
                [bootstrap.packages]
                "brew:jq" = { skip = true }
            "#,
        )])?;
        let declared = prune_declarations_from_config_files(&only_skips, &tracked, &["brew"])?;
        assert!(!declared.declares("brew"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn prune_counts_declarations_by_the_entry_not_the_resolved_name() -> Result<()> {
        let tracked = ConfigMap::default();
        let declared_in = |toml: &str| -> Result<(PruneDeclarations, Vec<String>)> {
            let (_dir, files) = config_map_from_toml(&[("prune.toml", toml)])?;
            let (by_mgr, _) = package_requests_collecting(
                &files,
                &IndexMap::new(),
                false,
                Skipped::Keep(&IndexMap::new()),
                &mut vec![],
            );
            let managers = by_mgr.keys().map(String::as_str).collect::<Vec<_>>();
            let declared = prune_declarations_from_config_files(&files, &tracked, &managers)?;
            let declaring = managers
                .iter()
                .filter(|manager| declared.declares(manager))
                .map(|manager| manager.to_string())
                .collect();
            Ok((declared, declaring))
        };
        // a skip renamed per manager declares nothing
        let _managers = OnlyApt::new();
        let names = available_manager_names()
            .iter()
            .map(|manager| format!("\"{manager}\" = \"renamed-pkg\""))
            .collect::<Vec<_>>()
            .join(", ");
        let (_, declaring) = declared_in(&format!(
            "[bootstrap.packages]\nmise-renamed = {{ skip = true, names = {{ {names} }} }}\n"
        ))?;
        assert!(declaring.is_empty(), "{declaring:?}");
        // an unprefixed skip does not hide a prefixed declaration
        let (_, declaring) =
            declared_in("[bootstrap.packages]\n\"brew:jq\" = \"latest\"\njq = { skip = true }\n")?;
        assert_eq!(declaring, vec!["brew"]);
        // a skip limited to another environment is still kept
        let (mut declared, declaring) = declared_in(
            "[bootstrap.packages]\n\"brew:jq\" = { skip = true, env = \"mise-no-such-env\" }\n",
        )?;
        assert!(declaring.is_empty(), "{declaring:?}");
        assert_eq!(declared.take("brew").len(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_minimal_skip_keeps_the_names_of_the_entry_it_replaces() -> Result<()> {
        let (_dir, files) = config_map_from_toml(&[
            (
                "local.toml",
                "[bootstrap.packages]\nssl = { skip = true }\n",
            ),
            (
                "base.toml",
                "[bootstrap.packages]\nssl = { names = { apt = \"libssl-dev\", brew = \"openssl\" } }\n",
            ),
        ])?;
        let packages = package_configs_from_config_files(&files);
        assert!(packages["ssl"].is_skip());
        assert_eq!(packages["ssl"].name_for("apt"), Some("libssl-dev"));
        Ok(())
    }

    /// Makes apt the only manager this test's thread sees, whatever the host has.
    #[cfg(unix)]
    struct OnlyApt;

    #[cfg(unix)]
    impl OnlyApt {
        fn new() -> Self {
            TEST_AVAILABLE_MANAGERS.set(Some(vec!["apt".to_string()]));
            Self
        }
    }

    #[cfg(unix)]
    impl Drop for OnlyApt {
        fn drop(&mut self) {
            TEST_AVAILABLE_MANAGERS.set(None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn prune_keeps_the_names_a_minimal_skip_inherits() -> Result<()> {
        let _managers = OnlyApt::new();
        let (_dir, files) = config_map_from_toml(&[
            (
                "local.toml",
                "[bootstrap.packages]\nssl = { skip = true }\n",
            ),
            (
                "base.toml",
                "[bootstrap.packages]\nssl = { state = \"absent\", names = { apt = \"libssl-dev\" } }\n",
            ),
        ])?;
        let tracked = ConfigMap::default();
        let mut declared = prune_declarations_from_config_files(&files, &tracked, &["apt"])?;
        let kept: Vec<String> = declared.take("apt").into_iter().map(|r| r.name).collect();
        assert_eq!(kept, vec!["libssl-dev"]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_tracked_skip_takes_no_names_from_the_current_project() -> Result<()> {
        let _managers = OnlyApt::new();
        let (_dir, current) = config_map_from_toml(&[(
            "project.toml",
            "[bootstrap.packages]\njq = { state = \"absent\", names = { apt = \"gojq\" } }\n",
        )])?;
        let (_other, tracked) = config_map_from_toml(&[(
            "other.toml",
            "[bootstrap.packages]\njq = { skip = true }\n",
        )])?;
        let mut declared = prune_declarations_from_config_files(&current, &tracked, &["apt"])?;
        let kept: Vec<String> = declared.take("apt").into_iter().map(|r| r.name).collect();
        assert_eq!(kept, vec!["jq"]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_named_package_keeps_the_declaration_a_skip_replaces() -> Result<()> {
        let (_dir, files) = config_map_from_toml(&[
            (
                "local.toml",
                "[bootstrap.packages]\n\"macos-app:figma\" = { skip = true }\n",
            ),
            (
                "base.toml",
                "[bootstrap.packages]\n\"macos-app:figma\" = { cask = \"figma\" }\n",
            ),
        ])?;
        let specs = ["macos-app:figma".to_string()];
        assert!(packages_from_specs_with_config_files(&specs, &files).is_ok());

        // the skip's own keys do not replace any of the inherited declaration
        for (key, local, base) in [
            (
                "\"macos-app:figma\"",
                "{ skip = true, adopt = true }",
                "{ cask = \"figma\" }",
            ),
            (
                "\"macos-app:figma\"",
                "{ skip = true, os = \"windows\", cask = \"Not A Cask\" }",
                "{ cask = \"figma\" }",
            ),
            (
                "app",
                "{ skip = true, cask = \"figma\" }",
                "{ cask = \"figma\", names = { macos-app = \"figma\" } }",
            ),
        ] {
            let local = format!("[bootstrap.packages]\n{key} = {local}\n");
            let base = format!("[bootstrap.packages]\n{key} = {base}\n");
            let (_dir, files) =
                config_map_from_toml(&[("local.toml", &local), ("base.toml", &base)])?;
            let result = packages_from_specs_with_config_files(&specs, &files);
            assert!(result.is_ok(), "{local}: {:?}", result.err());
        }

        // among skips alone, the higher one is the declaration
        let (_dir, files) = config_map_from_toml(&[
            (
                "local.toml",
                "[bootstrap.packages]\n\"macos-app:figma\" = { skip = true, cask = \"figma\" }\n",
            ),
            (
                "base.toml",
                "[bootstrap.packages]\n\"macos-app:figma\" = { skip = true, cask = \"Not A Cask\" }\n",
            ),
        ])?;
        let result = packages_from_specs_with_config_files(&specs, &files);
        assert!(result.is_ok(), "{:?}", result.err());

        // a higher skip for another OS leaves a lower one that applies here
        let (_dir, files) = config_map_from_toml(&[
            (
                "local.toml",
                "[bootstrap.packages]\n\"macos-app:figma\" = { skip = true, os = \"windows\", cask = \"Not A Cask\" }\n",
            ),
            (
                "base.toml",
                "[bootstrap.packages]\n\"macos-app:figma\" = { skip = true, cask = \"figma\" }\n",
            ),
        ])?;
        let result = packages_from_specs_with_config_files(&specs, &files);
        assert!(result.is_ok(), "{:?}", result.err());

        // the skipped entry may be the only declaration
        let (_dir, files) = config_map_from_toml(&[(
            "only.toml",
            "[bootstrap.packages]\n\"macos-app:figma\" = { skip = true, cask = \"figma\" }\n",
        )])?;
        assert!(packages_from_specs_with_config_files(&specs, &files).is_ok());
        Ok(())
    }

    #[test]
    fn winget_options_reach_the_manager_and_bad_ones_skip_the_entry() -> Result<()> {
        let (_dir, files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
[bootstrap.packages]
"winget:Example.Plain" = "latest"
"winget:Example.Tool" = { scope = "machine", installer_type = "exe", override = "--quiet --wait" }
"winget:Example.Typo" = { scope = "system" }
"scoop:example" = { scope = "user" }
bare = { scope = "user", names = { winget = "Example.Bare" } }
"#,
        )])?;
        let wanted = packages::winget::WingetPackages::from([(
            "Example.Tool".to_string(),
            packages::winget::WingetOptions {
                scope: Some("machine".to_string()),
                installer_type: Some("exe".to_string()),
                override_args: Some("--quiet --wait".to_string()),
            },
        )]);

        let (by_mgr, options) = package_requests_from_config_files(&files, &IndexMap::new(), true);
        let names = |mgr: &str| {
            by_mgr[mgr]
                .iter()
                .map(|request| request.name.as_str())
                .filter(|name| *name != "Example.Bare" && *name != "bare")
                .collect::<Vec<_>>()
        };
        assert_eq!(names("winget"), ["Example.Plain", "Example.Tool"]);
        assert_eq!(names("scoop"), ["example"]);
        assert!(matches!(
            options.get("winget"),
            Some(ManagerPackageOptions::Winget { packages })
                if packages["Example.Tool"] == wanted["Example.Tool"]
        ));
        assert!(!options.contains_key("scoop"));

        // a package named on the command line gets the options of its entry
        let specs = ["winget:Example.Tool".to_string()];
        let managers = packages_from_specs_with_config_files(&specs, &files)?;
        assert!(matches!(
            &managers[0].options,
            ManagerPackageOptions::Winget { packages } if *packages == wanted
        ));
        // however it spells the ID
        let specs = ["winget:example.tool".to_string()];
        let other_case = packages_from_specs_with_config_files(&specs, &files)?;
        assert!(matches!(
            &other_case[0].options,
            ManagerPackageOptions::Winget { packages }
                if packages["example.tool"] == wanted["Example.Tool"]
        ));
        // and if the entry has no manager prefix
        let available = ["winget".to_string()];
        let bare = named_winget_options(
            &package_configs_from_config_files(&files),
            "Example.Bare",
            &available,
            &Default::default(),
        )?;
        assert_eq!(bare.unwrap().scope.as_deref(), Some("user"));
        let specs = ["winget:Example.Typo".to_string()];
        assert!(packages_from_specs_with_config_files(&specs, &files).is_err());

        // and so does one that `use` installs
        let declared = package_configs_from_config_files(&files);
        let mut managers = managers;
        managers[0].options = ManagerPackageOptions::None;
        attach_entry_options(&declared, &mut managers)?;
        assert!(matches!(
            &managers[0].options,
            ManagerPackageOptions::Winget { packages } if *packages == wanted
        ));
        Ok(())
    }

    #[test]
    fn a_named_winget_package_uses_the_entry_a_full_apply_would() -> Result<()> {
        let other_os = if cfg!(windows) { "linux" } else { "windows" };
        let scope = |entries: &str, name: &str| -> Result<Option<String>> {
            let toml = format!(
                "[bootstrap.packages]\n{}",
                entries.replace("OTHER", other_os)
            );
            let (_dir, files) = config_map_from_toml(&[("mise.toml", &toml)])?;
            let declared = package_configs_from_config_files(&files);
            let available = ["winget".to_string()];
            Ok(
                named_winget_options(&declared, name, &available, &Default::default())?
                    .and_then(|options| options.scope),
            )
        };
        let names = "names = { winget = \"Git.Git\" }";

        // an entry without options is still the one that counts
        let plain_first = format!("a = {{ {names} }}\nb = {{ {names}, scope = \"user\" }}\n");
        assert_eq!(scope(&plain_first, "Git.Git")?, None);
        let inactive =
            format!("a = {{ {names} }}\nb = {{ {names}, scope = \"user\", os = \"OTHER\" }}\n");
        assert_eq!(scope(&inactive, "Git.Git")?, None);

        // entries that a full apply skips do not count
        for skipped in ["scope = \"system\"", "scope = \"machine\", os = \"OTHER\""] {
            let entries =
                format!("a = {{ {names}, {skipped} }}\nb = {{ {names}, scope = \"user\" }}\n");
            assert_eq!(scope(&entries, "git.git")?.as_deref(), Some("user"));
        }
        assert!(
            scope(
                &format!("a = {{ {names}, scope = \"system\" }}\n"),
                "Git.Git"
            )
            .is_err()
        );

        // a prefixed entry wins, and two spellings must agree
        let prefixed =
            format!("a = {{ {names}, scope = \"user\" }}\n\"winget:Git.Git\" = \"latest\"\n");
        assert_eq!(scope(&prefixed, "Git.Git")?, None);
        let disagree = "\"winget:Git.Git\" = { scope = \"user\" }\n\"winget:GIT.Git\" = { scope = \"machine\" }\n";
        let error = scope(disagree, "git.git").unwrap_err().to_string();
        assert!(error.contains("'winget:GIT.Git'"), "{error}");
        assert!(scope(disagree, "Git.Git").is_err());
        // of two unprefixed entries the first wins, and a prefixed one beats both
        let bare = "a = { names = { winget = \"git.git\" } }\nb = { names = { winget = \"Git.Git\" }, scope = \"user\" }\n";
        assert_eq!(scope(bare, "Git.Git")?, None);
        let with_prefixed = format!("{bare}\"winget:GIT.git\" = {{ scope = \"machine\" }}\n");
        assert_eq!(
            scope(&with_prefixed, "Git.Git")?.as_deref(),
            Some("machine")
        );
        for skipped in ["scope = \"system\"", "scope = \"machine\", os = \"OTHER\""] {
            let entries = format!(
                "\"winget:GIT.Git\" = {{ {skipped} }}\n\"winget:Git.Git\" = {{ scope = \"user\" }}\n"
            );
            for name in ["git.git", "Git.Git", "GIT.Git"] {
                assert_eq!(scope(&entries, name)?.as_deref(), Some("user"), "{entries}");
            }
        }

        // naming a package installs it even if its only entry is for another OS
        let elsewhere = "\"winget:Git.Git\" = { scope = \"user\", os = \"OTHER\" }\n";
        assert_eq!(scope(elsewhere, "Git.Git")?.as_deref(), Some("user"));

        // a skipped spelling neither conflicts nor lends its options
        let (_dir, files) = config_map_from_toml(&[(
            "mise.toml",
            "[bootstrap.packages]\n\"winget:GIT.Git\" = { skip = true, scope = \"machine\" }\n\"winget:Git.Git\" = { scope = \"user\" }\n",
        )])?;
        let declared = package_configs_from_config_files(&files);
        for name in ["git.git", "Git.Git", "GIT.Git"] {
            let specs = [format!("winget:{name}")];
            let managers = packages_from_specs_with_config_files(&specs, &files)?;
            assert!(matches!(
                &managers[0].options,
                ManagerPackageOptions::Winget { packages }
                    if packages[name].scope.as_deref() == Some("user")
            ));
        }
        let written = written_winget_options(&declared, "Git.Git")?;
        assert_eq!(written.unwrap().scope.as_deref(), Some("user"));
        // `use` would write a plain entry next to the one with a scope
        assert!(written_winget_options(&declared, "GIT.Git").is_err());
        let (_dir, files) = config_map_from_toml(&[(
            "mise.toml",
            "[bootstrap.packages]\n\"winget:Git.Git\" = { skip = true, scope = \"machine\" }\n",
        )])?;
        let skipped = package_configs_from_config_files(&files);
        assert_eq!(written_winget_options(&skipped, "Git.Git")?, None);

        // `use` attaches the options after the requests are resolved
        let (_dir, files) =
            config_map_from_toml(&[("mise.toml", &format!("[bootstrap.packages]\n{disagree}"))])?;
        let declared = package_configs_from_config_files(&files);
        let (_dir, none) = config_map_from_toml(&[("mise.toml", "[tools]\n")])?;
        let specs = ["winget:Git.Git".to_string(), "winget:GIT.Git".to_string()];
        let mut managers = packages_from_specs_with_config_files(&specs, &none)?;
        let error = attach_entry_options(&declared, &mut managers).unwrap_err();
        assert!(error.to_string().contains("declare it once"), "{error}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_minimal_skip_keeps_the_names_of_an_included_entry() -> Result<()> {
        let parse = |toml: &str| toml::from_str::<BootstrapTomlConfig>(toml);
        let mut own = parse("[packages]\nssl = { skip = true }\n")?;
        own.merge_below(parse(
            "[packages]\nssl = { names = { apt = \"libssl-dev\" } }\n",
        )?);
        assert!(own.packages["ssl"].is_skip());
        assert_eq!(own.packages["ssl"].name_for("apt"), Some("libssl-dev"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn included_skips_take_names_only_from_the_entry_they_replace() -> Result<()> {
        let parse = |toml: &str| toml::from_str::<BootstrapTomlConfig>(toml);
        let named = "[packages]\njq = { names = { brew = \"gojq\" } }\n";

        // a nearer include without names replaces the farther one that has them
        let mut own = parse("[packages]\njq = { skip = true }\n")?;
        own.merge_below(parse("[packages]\njq = \"latest\"\n")?);
        own.merge_below(parse(named)?);
        assert_eq!(own.packages["jq"].name_for("brew"), None);

        // an included skip for another OS gives no names
        let mut own = parse("[packages]\njq = { skip = true }\n")?;
        own.merge_below(parse(
            "[packages]\njq = { skip = true, os = \"windows\", names = { brew = \"other\" } }\n",
        )?);
        own.merge_below(parse(named)?);
        assert_eq!(own.packages["jq"].name_for("brew"), Some("gojq"));

        // nor does a skip for another OS hide the included declaration
        let mut own = parse("[packages]\njq = { skip = true, os = \"windows\" }\n")?;
        own.merge_below(parse(named)?);
        assert!(!own.packages["jq"].is_skip());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_unprefixed_skip_covers_only_the_manager_it_resolves_to() -> Result<()> {
        let own: BootstrapTomlConfig = toml::from_str("[packages]\njq = { skip = true }\n")?;
        let packages = own.packages.into_iter().collect();
        // which manager resolves `jq` depends on the host; none at all covers any
        let identities = skipped_package_identities(&packages);
        for manager in ["apt", "dnf", "brew"] {
            let resolved = identities.contains(&(manager.to_string(), "jq".to_string()));
            assert_eq!(
                skipped_package_id(&packages, &format!("{manager}:jq")),
                resolved || identities.is_empty()
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_import_target_entry_replaces_an_inherited_skip() -> Result<()> {
        let (_dir, files) = config_map_from_toml(&[(
            "global.toml",
            "[bootstrap.packages]\n\"brew:jq\" = { skip = true }\n",
        )])?;
        let own: BootstrapTomlConfig = toml::from_str("[packages]\n\"brew:jq\" = \"1.7\"\n")?;
        let own = own.packages.into_iter().collect();
        let target = Path::new("/nonexistent/config.toml");
        assert!(skipped_identities_for_target(&files, target, &own, |_| true).is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn import_ignores_skips_more_local_than_an_unloaded_target() -> Result<()> {
        let (_dir, files) = config_map_from_toml(&[(
            "project.toml",
            "[bootstrap.packages]\n\"brew:jq\" = { skip = true }\n",
        )])?;
        let target = Path::new("/nonexistent/config.toml");
        let skipped = skipped_identities_for_target(&files, target, &IndexMap::new(), |_| false);
        assert!(skipped.is_empty(), "{skipped:?}");
        // an inapplicable skip in the target takes no part
        let own: BootstrapTomlConfig =
            toml::from_str("[packages]\n\"brew:wget\" = { skip = true, os = \"windows\" }\n")?;
        let own = own.packages.into_iter().collect();
        assert!(skipped_identities_for_target(&files, target, &own, |_| false).is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_prefixed_skip_covers_the_unprefixed_entry() -> Result<()> {
        let base = (
            "base.toml",
            r#"
                [bootstrap.packages]
                mise-prefixed-skip = "latest"
            "#,
        );
        let (_base_dir, config_files) = config_map_from_toml(&[base])?;
        let (by_mgr, _) =
            package_requests_from_config_files(&config_files, &IndexMap::new(), false);
        // whichever manager the unprefixed key goes to on this host
        let Some(manager) = by_mgr.keys().next() else {
            return Ok(());
        };

        let local =
            format!("[bootstrap.packages]\n\"{manager}:mise-prefixed-skip\" = {{ skip = true }}\n");
        let (_dir, config_files) = config_map_from_toml(&[("local.toml", &local), base])?;
        let mut unresolved = vec![];
        let (by_mgr, _) = package_requests_collecting(
            &config_files,
            &IndexMap::new(),
            false,
            Skipped::Leave,
            &mut unresolved,
        );
        assert!(by_mgr.values().all(Vec::is_empty), "{by_mgr:?}");
        assert!(unresolved.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_incoming_files_leave_out_destinations_that_read_vars() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "config.toml",
            r#"
                [vars]
                name = "here"

                [dotfiles]
                "~/literal" = "literal"
                "~/templated" = "{{ vars.name }}"
                "~/variant" = { source = "s", variants = [{ default = true, target = "~/{{ vars.name }}" }] }

                [dotfile_groups.g]
                root = "g"
                target = "~/{{ vars.name }}"

                [dotfile_groups.g.entries]
                "entry" = "s"
            "#,
        )])?;
        let requests = files::files_from_incoming_config_files(&config_files)
            .into_iter()
            .map(|request| {
                let unrendered = files::has_unrendered_source(&request);
                (request.target_raw, unrendered)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            requests,
            [("~/literal".into(), false), ("~/templated".into(), true)]
        );

        // the entry left out still replaces a broader one of the same key
        let (_dir, config_files) = config_map_from_toml(&[
            (
                "config.local.toml",
                r#"
                    [dotfiles]
                    "~/variant" = { source = "s", variants = [{ default = true, target = "~/{{ vars.name }}" }] }
                "#,
            ),
            (
                "config.toml",
                r#"
                    [dotfiles]
                    "~/variant" = "broader"
                    "~/kept" = "kept"
                "#,
            ),
        ])?;
        let targets = files::files_from_incoming_config_files(&config_files)
            .into_iter()
            .map(|request| request.target_raw)
            .collect::<Vec<_>>();
        assert_eq!(targets, ["~/kept"]);

        // the shape of a templated copy is unknown, so it reserves no leaf
        // that a file declared beneath it would collide with
        let (_dir, config_files) = config_map_from_toml(&[(
            "config.toml",
            r#"
                [dotfiles]
                "~/app" = { source = "trees/{{ vars.name }}", mode = "copy" }
                "~/app/local.conf" = "local.conf"
                "~/glob" = { source = "{{ vars['name'] }}/*", mode = "copy" }
            "#,
        )])?;
        let requests = files::files_from_incoming_config_files(&config_files);
        assert_eq!(requests.len(), 3);
        files::validate_composed_file_footprints(&requests)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_config_files_declaring_package_finds_stale_tracked_entry() -> Result<()> {
        let (_current_dir, current) = config_map_from_toml(&[(
            "current.toml",
            r#"
                [bootstrap.packages]
                "brew-cask:1password-cli" = "latest"
            "#,
        )])?;
        let (_tracked_dir, tracked) = config_map_from_toml(&[
            (
                "tracked.toml",
                r#"
                [bootstrap.packages]
                "brew:1password-cli" = "latest"
            "#,
            ),
            (
                "qualified.toml",
                r#"
                [bootstrap.packages]
                "brew:homebrew/core/1password-cli" = "latest"
            "#,
            ),
            (
                "tapped.toml",
                r#"
                [bootstrap.packages]
                "brew:acme/tools/1password-cli" = "latest"
            "#,
            ),
            (
                "other-os.toml",
                r#"
                [bootstrap.packages]
                "brew:1password-cli" = { version = "latest", os = ["windows"] }
            "#,
            ),
        ])?;
        let tracked_paths = tracked.keys().take(2).cloned().collect::<Vec<_>>();

        let find = |manager| {
            config_files_declaring_package_in(
                current.iter().chain(&tracked).chain(&tracked),
                manager,
                "1password-cli",
            )
        };
        assert_eq!(find("brew"), tracked_paths);
        assert_eq!(
            find("brew-cask"),
            current.keys().cloned().collect::<Vec<_>>()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn prune_declarations_union_configs_without_merging_them() -> Result<()> {
        let (_current_dir, current) = config_map_from_toml(&[(
            "current.toml",
            r#"
                [bootstrap.brew.taps]
                "acme/tools" = "https://github.com/acme/homebrew-tools.git"

                [bootstrap.packages]
                "brew:jq" = "latest"
                "brew:ffmpeg" = { state = "absent" }
                "brew:acme/tools/widget" = { os = "windows" }
                "brew-cask:firefox" = { state = "absent" }
            "#,
        )])?;
        let (_tracked_dir, tracked) = config_map_from_toml(&[(
            "tracked.toml",
            r#"
                [bootstrap.packages]
                "brew:jq" = "latest"
                "brew:acme/tools/widget" = "latest"
                "brew:ffmpeg" = "latest"
            "#,
        )])?;

        let mut declared =
            prune_declarations_from_config_files(&current, &tracked, &["brew", "brew-cask"])?;
        let requests = declared.take("brew");
        let requests = requests
            .iter()
            .map(|req| (req.name.as_str(), req.tap_url.as_deref()))
            .collect::<Vec<_>>();

        assert_eq!(
            requests,
            vec![
                ("jq", None),
                (
                    "acme/tools/widget",
                    Some("https://github.com/acme/homebrew-tools.git")
                ),
                ("ffmpeg", None),
            ]
        );
        assert!(declared.take("brew-cask").is_empty());
        Ok(())
    }

    /// A kept formula is resolved with the options its config selects, since
    /// they decide a tap formula's dependencies; each config's selection is
    /// kept apart, so one project's `without-` cannot drop another's dependency.
    #[cfg(unix)]
    #[test]
    fn prune_declarations_collect_formula_options_of_every_config() -> Result<()> {
        let (_current_dir, current) = config_map_from_toml(&[(
            "current.toml",
            r#"
                [bootstrap.packages]
                "brew:acme/tools/widget" = { options = ["with-fancy"] }
                "brew:jq" = "latest"
            "#,
        )])?;
        let (_tracked_dir, tracked) = config_map_from_toml(&[(
            "tracked.toml",
            r#"
                [bootstrap.packages]
                "brew:acme/tools/widget" = { options = ["without-libssl", "with-fancy"] }
            "#,
        )])?;
        let declared = prune_declarations_from_config_files(&current, &tracked, &["brew"])?;
        let widget = |options: &[&str]| {
            BTreeMap::from([(
                "acme/tools/widget".to_string(),
                options.iter().map(|o| o.to_string()).collect::<Vec<_>>(),
            )])
        };
        let groups = declared
            .brew_groups
            .iter()
            .map(|(requests, options)| {
                (
                    requests.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
                    options.clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            groups,
            vec![
                (vec!["acme/tools/widget", "jq"], widget(&["with-fancy"])),
                (
                    vec!["acme/tools/widget"],
                    widget(&["with-fancy", "without-libssl"])
                ),
            ]
        );
        Ok(())
    }

    /// Projects that repeat a declaration and its options are resolved once.
    #[cfg(unix)]
    #[test]
    fn prune_declarations_resolve_identical_brew_groups_once() -> Result<()> {
        let toml = r#"
            [bootstrap.packages]
            "brew:acme/tools/widget" = { options = ["with-fancy"] }
        "#;
        let (_current_dir, current) = config_map_from_toml(&[("current.toml", toml)])?;
        let (_tracked_dir, tracked) =
            config_map_from_toml(&[("one.toml", toml), ("two.toml", toml)])?;
        let declared = prune_declarations_from_config_files(&current, &tracked, &["brew"])?;
        assert_eq!(declared.brew_groups.len(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn package_table_form_parses_absent_state() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "pacman:libreoffice-fresh" = { state = "absent" }
            "#,
        )])?;
        let pacman = packages_from_config_files(&config_files)?
            .into_iter()
            .find(|packages| packages.manager.name() == "pacman")
            .unwrap();

        assert_eq!(pacman.requests.len(), 1);
        assert_eq!(
            pacman.requests[0].desired,
            packages::PackageDesiredState::Absent
        );
        assert_eq!(pacman.requests[0].version, None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_package_configs_preserve_inherited_selectors() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[
            (
                "local.toml",
                r#"
                    [bootstrap.packages]
                    "brew:jq" = "latest"
                    "brew-cask:1password" = { version = "latest", os = ["linux"] }
                "#,
            ),
            (
                "global.toml",
                r#"
                    [bootstrap.packages]
                    "brew-cask:1password" = { version = "latest", os = ["macos"] }
                "#,
            ),
        ])?;

        let local_path = config_files.get_index(0).unwrap().0.clone();
        let global_path = config_files.get_index(1).unwrap().0.clone();

        let packages = package_configs_from_config_files_for_target(&config_files, &local_path);
        assert!(matches!(
            packages.get("brew-cask:1password"),
            Some(PackageTomlConfig::Options(options)) if options.os == ["linux"]
        ));

        let global_packages =
            package_configs_from_config_files_for_target(&config_files, &global_path);
        assert!(matches!(
            global_packages.get("brew-cask:1password"),
            Some(PackageTomlConfig::Options(options)) if options.os == ["macos"]
        ));
        assert!(!global_packages.contains_key("brew:jq"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_brew_cask_adopt_option_reaches_package_request() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.brew]
                adopt = true

                [bootstrap.packages]
                "brew-cask:textmate" = "latest"
                "brew-cask:replace-me" = { adopt = false }
            "#,
        )])?;

        let packages = packages_from_config_files(&config_files)?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        assert_eq!(casks.requests.len(), 2);
        assert!(casks.options.brew_cask_adopt("textmate"));
        assert!(!casks.options.brew_cask_adopt("replace-me"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_brew_cask_homebrew_metadata_option_reaches_package_request() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.brew]
                homebrew_metadata = true

                [bootstrap.packages]
                "brew-cask:1password-cli" = "latest"
            "#,
        )])?;

        let packages = packages_from_config_files(&config_files)?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        assert!(casks.options.brew_cask_homebrew_metadata());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn brew_cask_appdir_option_reaches_package_request() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "brew-cask:1password" = { appdir = "/Applications" }
                "brew-cask:firefox" = { appdir = "~/Applications" }
            "#,
        )])?;

        let packages = packages_from_config_files(&config_files)?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        assert_eq!(
            casks.options.brew_cask_appdir("1password"),
            Some(Path::new("/Applications"))
        );
        let expected = mise_util::env::HOME.join("Applications");
        assert_eq!(
            casks.options.brew_cask_appdir("firefox"),
            Some(expected.as_path())
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn brew_cask_appdir_keeps_direct_official_and_bare_declarations() -> Result<()> {
        for declarations in [
            r#"
                "brew-cask:firefox" = { appdir = "/Applications/bare" }
                "brew-cask:homebrew/cask/firefox" = { appdir = "/Applications/official" }
            "#,
            r#"
                "brew-cask:homebrew/cask/firefox" = { appdir = "/Applications/official" }
                "brew-cask:firefox" = { appdir = "/Applications/bare" }
            "#,
        ] {
            let (_dir, config_files) = config_map_from_toml(&[(
                "mise.toml",
                &format!("[bootstrap.packages]\n{declarations}"),
            )])?;
            let mut package_sets = vec![packages_from_config_files(&config_files)?];
            for name in ["firefox", "homebrew/cask/firefox"] {
                package_sets.push(packages_from_specs_with_config_files(
                    &[format!("brew-cask:{name}")],
                    &config_files,
                )?);
            }
            for packages in package_sets {
                let casks = packages
                    .into_iter()
                    .find(|packages| packages.manager.name() == "brew-cask")
                    .unwrap();
                assert_eq!(
                    casks.options.brew_cask_appdir("firefox"),
                    Some(Path::new("/Applications/bare"))
                );
                assert_eq!(
                    casks.options.brew_cask_appdir("homebrew/cask/firefox"),
                    Some(Path::new("/Applications/official"))
                );
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn brew_cask_appdir_does_not_alias_custom_taps() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "brew-cask:acme/tools/firefox" = { appdir = "/Applications/acme" }
            "#,
        )])?;
        let packages = packages_from_specs_with_config_files(
            &["brew-cask:acme/tools/firefox".to_string()],
            &config_files,
        )?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        assert_eq!(
            casks.options.brew_cask_appdir("acme/tools/firefox"),
            Some(Path::new("/Applications/acme"))
        );
        assert_eq!(casks.options.brew_cask_appdir("firefox"), None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn invalid_brew_cask_appdir_keeps_the_configured_cask() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "brew-cask:firefox" = { appdir = "relative/Applications" }
            "#,
        )])?;

        let packages = packages_from_config_files(&config_files)?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        assert_eq!(casks.requests.len(), 1);
        assert_eq!(casks.requests[0].name, "firefox");
        assert_eq!(casks.options.brew_cask_appdir("firefox"), None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn invalid_brew_cask_appdir_keeps_an_explicit_cask_request() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "brew-cask:firefox" = { appdir = "relative/Applications" }
            "#,
        )])?;

        let packages = packages_from_specs_with_config_files(
            &["brew-cask:firefox".to_string()],
            &config_files,
        )?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        assert_eq!(casks.requests.len(), 1);
        assert_eq!(casks.requests[0].name, "firefox");
        assert_eq!(casks.options.brew_cask_appdir("firefox"), None);
        Ok(())
    }

    #[test]
    fn dnf_prune_does_not_let_an_invalid_absent_rpm_hide_a_bare_name() -> Result<()> {
        let (_dir, files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "dnf:tool" = { state = "absent", url = "https://example.org/tool.rpm" }
                tool = "latest"
            "#,
        )])?;
        TEST_AVAILABLE_MANAGERS.set(Some(vec!["dnf".to_string()]));
        let result = prune_declarations_from_config_files(&files, &ConfigMap::default(), &["dnf"]);
        TEST_AVAILABLE_MANAGERS.set(None);
        let mut prune = result?;
        assert!(prune.declares("dnf"));
        assert_eq!(prune.take("dnf")[0].name, "tool");
        Ok(())
    }

    #[test]
    fn dnf_prune_keeps_names_even_with_incomplete_downloads() -> Result<()> {
        let (_dir, files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "dnf:demo" = { skip = true, url = "https://example.org/demo.rpm" }
                "dnf:tool" = { url = "https://example.org/tool.rpm" }
            "#,
        )])?;
        let mut prune =
            prune_declarations_from_config_files(&files, &ConfigMap::default(), &["dnf"])?;
        assert!(!prune.declares("dnf"));
        let kept = prune
            .take("dnf")
            .into_iter()
            .map(|r| r.name)
            .collect::<Vec<_>>();
        assert_eq!(kept, ["demo", "tool"]);

        let (_dir, files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "dnf:tool" = { url = "https://example.org/tool.rpm" }
            "#,
        )])?;
        let prune = prune_declarations_from_config_files(&files, &ConfigMap::default(), &["dnf"])?;
        assert!(!prune.declares("dnf"));
        Ok(())
    }

    #[test]
    fn dnf_rpm_downloads_coexist_with_repositories() -> Result<()> {
        let (_dir, files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.dnf.repos]
                ghostty = { copr = "scottames/ghostty" }
                [bootstrap.packages]
                "dnf:tool" = { url = "https://example.org/tool.rpm", sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" }
                "dnf:unsigned" = { url = "https://example.org/tool.rpm" }
                "dnf:ghostty" = "latest"
            "#,
        )])?;
        let (requests, options) =
            package_requests_from_config_files(&files, &IndexMap::new(), false);
        assert_eq!(requests["dnf"].len(), 2);
        assert!(!requests["dnf"].iter().any(|r| r.name == "unsigned"));
        let ManagerPackageOptions::Dnf { repos, rpms } = &options["dnf"] else {
            panic!("missing DNF options");
        };
        assert_eq!(repos.len(), 1);
        assert_eq!(rpms.len(), 1);
        assert!(rpms.contains_key("tool"));
        assert!(packages_from_specs_with_config_files(&["dnf:unsigned".into()], &files).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn macos_app_declaration_reaches_manager_options() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "macos-app:nuvio" = { version = "1.1.20", url = "https://example.com/Nuvio-{{version}}-arm64.dmg", sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", artifact = "Nuvio.app", adopt = true }
            "#,
        )])?;

        let packages = packages_from_config_files(&config_files)?;
        let apps = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "macos-app")
            .unwrap();
        assert_eq!(apps.requests.len(), 1);
        let spec = apps.options.macos_app_spec("nuvio").unwrap();
        // {{version}} is interpolated so a release bump is a one-field edit.
        assert_eq!(spec.url, "https://example.com/Nuvio-1.1.20-arm64.dmg");
        assert_eq!(
            spec.sha256,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(spec.artifact, "Nuvio.app");
        assert_eq!(spec.version, "1.1.20");
        assert!(apps.options.brew_cask_adopt("nuvio"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn macos_app_cask_reaches_manager_options() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "macos-app:figma" = { cask = "figma", adopt = true }
            "#,
        )])?;

        let packages = packages_from_config_files(&config_files)?;
        let apps = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "macos-app")
            .unwrap();
        // The cask's current version is installed, so the request pins none.
        assert_eq!(apps.requests.len(), 1);
        assert_eq!(apps.requests[0].version, None);
        assert_eq!(apps.options.macos_app_cask("figma"), Some("figma"));
        assert!(apps.options.macos_app_spec("figma").is_none());
        assert!(apps.options.brew_cask_adopt("figma"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn macos_app_cask_rejects_a_pin_a_tap_and_download_fields() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                # schema: invalid
                "macos-app:pinned" = { cask = "figma", version = "126.11.11" }
                "macos-app:tapped" = { cask = "someone/tap/figma" }
                # schema: invalid
                "macos-app:both" = { cask = "figma", url = "https://example.com/F.zip", sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", artifact = "Figma.app", version = "1.0.0" }
            "#,
        )])?;

        let packages = packages_from_config_files(&config_files)?;
        assert!(
            packages
                .iter()
                .all(|packages| packages.manager.name() != "macos-app"),
            "every macos-app entry should have been skipped"
        );
        Ok(())
    }

    #[test]
    fn macos_app_cask_is_validated_on_every_platform() {
        assert!(validate_app_cask("figma", "figma", "latest").is_ok());
        assert!(validate_app_cask("java", "temurin@21", "latest").is_ok());
        assert!(validate_app_cask("figma", "figma", "126.11.11").is_err());
        assert!(validate_app_cask("figma", "someone/tap/figma", "latest").is_err());
        assert!(validate_app_cask("figma", "../figma", "latest").is_err());
        assert!(validate_app_cask("figma", "Figma", "latest").is_err());
        assert!(validate_app_cask("figma", "", "latest").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn macos_app_explicit_cli_spec_carries_its_declaration() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "macos-app:nuvio" = { version = "1.1.20", url = "https://example.com/Nuvio-{{version}}.dmg", sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", artifact = "Nuvio.app", adopt = true }
            "#,
        )])?;

        // `mise bootstrap packages apply macos-app:nuvio` must resolve the same
        // declaration a full bootstrap would; there is no Homebrew fallback.
        let packages =
            packages_from_specs_with_config_files(&["macos-app:nuvio".to_string()], &config_files)?;
        let apps = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "macos-app")
            .unwrap();
        let spec = apps.options.macos_app_spec("nuvio").unwrap();
        assert_eq!(spec.url, "https://example.com/Nuvio-1.1.20.dmg");
        assert_eq!(spec.version, "1.1.20");
        assert!(apps.options.brew_cask_adopt("nuvio"));
        // The pinned version must reach the request, or status compares
        // against nothing.
        assert_eq!(apps.requests[0].version.as_deref(), Some("1.1.20"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn macos_app_explicit_cli_spec_finds_an_unprefixed_declaration() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                figma = { cask = "figma" }
                editor = { cask = "zed", names = { macos-app = "zed" } }
            "#,
        )])?;
        let packages = packages_from_specs_with_config_files(
            &["macos-app:figma".to_string(), "macos-app:zed".to_string()],
            &config_files,
        )?;
        assert_eq!(packages[0].requests.len(), 2);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn macos_app_explicit_cli_spec_skips_entries_that_cannot_declare_it() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                figma = "latest"
                blank = { url = "   ", names = { macos-app = "figma" } }
                pinned = { cask = "old", version = "1", names = { macos-app = "figma" } }
                unverified = { url = "https://example.com/F.zip", names = { macos-app = "figma" } }
                inactive = { cask = "old", names = { macos-app = "figma" }, env = "no-such-env" }
                active = { cask = "figma", names = { macos-app = "figma" }, adopt = true }
            "#,
        )])?;
        let packages =
            packages_from_specs_with_config_files(&["macos-app:figma".to_string()], &config_files)?;
        assert!(packages[0].options.brew_cask_adopt("figma"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn macos_app_explicit_cli_spec_without_a_declaration_is_an_error() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[("mise.toml", "[tools]\n")])?;
        let err = match packages_from_specs_with_config_files(
            &["macos-app:nuvio".to_string()],
            &config_files,
        ) {
            Ok(_) => panic!("expected an error for an undeclared macos-app spec"),
            Err(err) => err.to_string(),
        };
        assert!(
            err.contains("not declared in [bootstrap.packages]"),
            "{err}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn macos_app_declaration_requires_every_field() {
        let missing_sha = AppSpec::parse(
            "nuvio",
            "https://example.com/a.dmg",
            None,
            Some("Nuvio.app"),
            "1.0.0",
        )
        .unwrap_err()
        .to_string();
        assert!(missing_sha.contains("requires 'sha256'"), "{missing_sha}");

        let missing_artifact = AppSpec::parse(
            "nuvio",
            "https://example.com/a.dmg",
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            None,
            "1.0.0",
        )
        .unwrap_err()
        .to_string();
        assert!(
            missing_artifact.contains("requires 'artifact'"),
            "{missing_artifact}"
        );

        // mise cannot discover versions for a direct download, so "latest" has
        // no meaning here and must be rejected rather than silently pinned.
        let latest = AppSpec::parse(
            "nuvio",
            "https://example.com/a.dmg",
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            Some("Nuvio.app"),
            "latest",
        )
        .unwrap_err()
        .to_string();
        assert!(latest.contains("explicit 'version'"), "{latest}");
    }

    #[cfg(unix)]
    #[test]
    fn macos_app_rejects_blank_declaration_fields() -> Result<()> {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let url = "https://example.com/a.dmg";

        // Presence is not enough: a whitespace-only value is not a declaration.
        assert!(validate_app_declaration("n", url, Some(digest), Some("   "), "1.0.0").is_err());
        assert!(validate_app_declaration("n", url, Some(digest), Some("N.app"), "  ").is_err());

        // Padded values are rejected, not trimmed: the version is interpolated
        // into `url` and joined into install-record paths, so " latest " must
        // not slip past the latest check and land on disk in padded form.
        assert!(
            validate_app_declaration("n", url, Some(digest), Some("N.app"), " latest ").is_err()
        );
        assert!(
            validate_app_declaration("n", url, Some(digest), Some("N.app"), " 1.0.0 ").is_err()
        );
        assert!(validate_app_declaration("n", url, Some(digest), Some("N.app"), "1.0.0").is_ok());

        // A blank url reads as no declaration at all, so the entry gets the
        // "needs url, sha256, artifact and version" diagnosis rather than
        // being accepted and failing later at download time.
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "macos-app:nuvio" = { version = "1.1.20", url = "   ", sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", artifact = "Nuvio.app" }
            "#,
        )])?;
        let packages = packages_from_config_files(&config_files)?;
        let apps = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "macos-app");
        assert!(apps.is_none_or(|apps| apps.requests.is_empty()));
        Ok(())
    }

    #[test]
    fn macos_app_declaration_is_validated_on_every_platform() {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

        // Not gated on unix: a config shared across machines must report a
        // malformed declaration wherever it is read. Otherwise a bad checksum
        // surfaces on Windows as a generic unknown-manager warning.
        assert!(
            validate_app_declaration(
                "nuvio",
                "https://example.com/a.dmg",
                None,
                Some("N.app"),
                "1.0.0"
            )
            .is_err()
        );
        assert!(
            validate_app_declaration(
                "nuvio",
                "https://example.com/a.dmg",
                Some("no_check"),
                Some("N.app"),
                "1.0.0"
            )
            .is_err()
        );
        assert!(
            validate_app_declaration(
                "nuvio",
                "https://example.com/a.dmg",
                Some(&digest[..32]),
                Some("N.app"),
                "1.0.0"
            )
            .is_err()
        );
        assert!(
            validate_app_declaration(
                "nuvio",
                "https://example.com/a.dmg",
                Some(digest),
                None,
                "1.0.0"
            )
            .is_err()
        );
        assert!(
            validate_app_declaration(
                "nuvio",
                "https://example.com/a.dmg",
                Some(digest),
                Some("N.app"),
                "latest"
            )
            .is_err()
        );

        assert_eq!(
            validate_app_declaration(
                "nuvio",
                "https://example.com/a.dmg",
                Some(digest),
                Some("N.app"),
                "1.0.0"
            )
            .unwrap(),
            (digest, "N.app")
        );
    }

    /// A `.git` URL is cloned rather than downloaded, so it never reaches the
    /// checksum step. Accepting one would record a `sha256` that is never
    /// verified and install an unchecked bundle from a declaration that looks
    /// pinned.
    #[cfg(unix)]
    #[test]
    fn macos_app_rejects_a_git_url() {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let err = AppSpec::parse(
            "nuvio",
            "https://example.com/nuvio.git",
            Some(digest),
            Some("N.app"),
            "1.0.0",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("must be a direct download"), "{err}");

        // Checked against the interpolated URL, because that is the string the
        // fetcher dispatches on — a template alone would miss this.
        let interpolated = AppSpec::parse(
            "nuvio",
            "https://example.com/{{version}}",
            Some(digest),
            Some("N.app"),
            "nuvio.git",
        )
        .unwrap_err()
        .to_string();
        assert!(
            interpolated.contains("must be a direct download"),
            "{interpolated}"
        );

        // An ordinary download is unaffected, including one whose path merely
        // contains "git".
        assert!(
            AppSpec::parse(
                "nuvio",
                "https://example.com/gitkraken.dmg",
                Some(digest),
                Some("N.app"),
                "1.0.0",
            )
            .is_ok()
        );
    }

    #[cfg(unix)]
    #[test]
    fn macos_app_requires_a_real_digest() {
        let url = "https://example.com/a.dmg";
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

        // `no_check` makes the shared fetcher skip verification entirely, which
        // would defeat the integrity guarantee this manager promises.
        let no_check = AppSpec::parse("nuvio", url, Some("no_check"), Some("N.app"), "1.0.0")
            .unwrap_err()
            .to_string();
        assert!(no_check.contains("64-character hex digest"), "{no_check}");

        // A truncated or mistyped digest is caught before the download.
        let truncated = AppSpec::parse("nuvio", url, Some(&digest[..32]), Some("N.app"), "1.0.0")
            .unwrap_err()
            .to_string();
        assert!(truncated.contains("64-character hex digest"), "{truncated}");

        let not_hex = format!("{}zz", &digest[..62]);
        assert!(AppSpec::parse("nuvio", url, Some(&not_hex), Some("N.app"), "1.0.0").is_err());

        let spec = AppSpec::parse("nuvio", url, Some(digest), Some("N.app"), "1.0.0").unwrap();
        assert_eq!(spec.sha256, digest);
    }

    #[cfg(unix)]
    #[test]
    fn macos_app_rejects_inline_url_on_other_managers() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "brew-cask:nuvio" = { version = "1.1.20", url = "https://example.com/Nuvio.dmg", sha256 = "abc", artifact = "Nuvio.app" }
            "#,
        )])?;

        let packages = packages_from_config_files(&config_files)?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        // The entry still installs as an ordinary cask; the inline fields are
        // ignored with a warning rather than silently changing its source.
        assert_eq!(casks.requests.len(), 1);
        assert!(casks.options.macos_app_spec("nuvio").is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_brew_cask_adopt_option_reaches_explicit_cli_specs() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.brew]
                adopt = true

                [bootstrap.packages]
                "brew-cask:textmate" = "latest"
                "brew-cask:replace-me" = { adopt = false }
            "#,
        )])?;

        let specs = [
            "brew-cask:textmate".to_string(),
            "brew-cask:replace-me".to_string(),
            "brew-cask:unconfigured".to_string(),
        ];
        let packages = packages_from_specs_with_config_files(&specs, &config_files)?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        assert_eq!(casks.requests.len(), 3);
        assert!(casks.options.brew_cask_adopt("textmate"));
        assert!(!casks.options.brew_cask_adopt("replace-me"));
        // a spec absent from the config still follows the [bootstrap.brew] default
        assert!(casks.options.brew_cask_adopt("unconfigured"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn explicit_cask_keeps_a_configured_dependency_appdir() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "brew-cask:parent" = { appdir = "/Applications/parent" }
                "brew-cask:dependency" = { appdir = "/Applications/dependency" }
            "#,
        )])?;

        let packages = packages_from_specs_with_config_files(
            &["brew-cask:parent".to_string()],
            &config_files,
        )?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        assert_eq!(
            casks.options.brew_cask_appdir("dependency"),
            Some(Path::new("/Applications/dependency"))
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_explicit_cli_specs_do_not_adopt_without_config() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "brew-cask:textmate" = "latest"
            "#,
        )])?;

        let specs = ["brew-cask:textmate".to_string()];
        let packages = packages_from_specs_with_config_files(&specs, &config_files)?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        assert!(!casks.options.brew_cask_adopt("textmate"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_brew_cask_adopt_is_keyed_by_the_requested_name() -> Result<()> {
        // The installer looks adoption up by the name on the request, so a
        // tap-qualified entry has to be recorded under that same spelling.
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "brew-cask:homebrew/cask/textmate" = { adopt = true }
            "#,
        )])?;

        let packages = packages_from_config_files(&config_files)?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        let request = casks
            .requests
            .iter()
            .find(|request| request.name == "homebrew/cask/textmate")
            .unwrap();
        assert!(casks.options.brew_cask_adopt(&request.name));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_brew_cask_adopt_does_not_leak_between_taps_sharing_a_token() -> Result<()> {
        // Two taps can ship a cask with the same bare token. Adopting one must
        // not adopt the other, which explicitly asked to be replaced.
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "brew-cask:acme/tools/textmate" = { adopt = true }
                "brew-cask:other/tap/textmate" = { adopt = false }
            "#,
        )])?;

        let packages = packages_from_config_files(&config_files)?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        assert_eq!(casks.requests.len(), 2);
        assert!(casks.options.brew_cask_adopt("acme/tools/textmate"));
        assert!(!casks.options.brew_cask_adopt("other/tap/textmate"));
        // and neither is reachable through the shared bare token
        assert!(!casks.options.brew_cask_adopt("textmate"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_official_cask_alias_covers_only_the_official_tap() {
        assert_eq!(
            official_cask_alias("homebrew/cask/firefox").as_deref(),
            Some("firefox")
        );
        assert_eq!(
            official_cask_alias("firefox").as_deref(),
            Some("homebrew/cask/firefox")
        );
        // another tap's cask is a different cask; no spelling is equivalent
        assert_eq!(official_cask_alias("acme/tools/firefox"), None);
        assert_eq!(official_cask_alias("acme/firefox"), None);
        assert_eq!(official_cask_alias("a/b/c/d"), None);
        assert_eq!(official_cask_alias(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn test_explicit_spec_matches_the_official_tap_spelling() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "brew-cask:homebrew/cask/textmate" = { adopt = true }
                "brew-cask:homebrew/cask/replace-me" = { adopt = false }
                "brew-cask:acme/tools/elsewhere" = { adopt = true }
            "#,
        )])?;

        // a bare spec finds the officially-qualified entry, and vice versa
        let specs = [
            "brew-cask:textmate".to_string(),
            "brew-cask:replace-me".to_string(),
            "brew-cask:acme/tools/elsewhere".to_string(),
            "brew-cask:elsewhere".to_string(),
        ];
        let packages = packages_from_specs_with_config_files(&specs, &config_files)?;
        let casks = packages
            .into_iter()
            .find(|packages| packages.manager.name() == "brew-cask")
            .unwrap();
        assert!(casks.options.brew_cask_adopt("textmate"));
        // an explicit opt-out still reaches the bare spec
        assert!(!casks.options.brew_cask_adopt("replace-me"));
        // the tap cask matches itself
        assert!(casks.options.brew_cask_adopt("acme/tools/elsewhere"));
        // but a bare spec is a different cask from the official tap, so the
        // tap entry's adopt does not carry over to it
        assert!(!casks.options.brew_cask_adopt("elsewhere"));
        Ok(())
    }

    #[test]
    fn a_manager_answers_to_either_spelling() {
        let known = vec![
            "apt".to_string(),
            "foo-bar".to_string(),
            "baz_qux".to_string(),
        ];
        assert_eq!(canonical_manager_name("foo_bar".into(), &known), "foo-bar");
        assert_eq!(canonical_manager_name("baz-qux".into(), &known), "baz_qux");
        assert_eq!(canonical_manager_name("apt".into(), &known), "apt");
        assert_eq!(canonical_manager_name("other".into(), &known), "other");
    }

    #[cfg(unix)]
    #[test]
    fn folded_package_names_that_disagree_are_rejected() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "winget:Git.Git" = "latest"
                "winget:git.git" = { state = "absent" }
            "#,
        )])?;

        let Err(err) = packages_from_config_files(&config_files) else {
            panic!("expected the conflicting winget declarations to be rejected");
        };
        let msg = err.to_string();
        assert!(msg.contains("'winget:Git.Git'"), "{msg}");
        assert!(msg.contains("'winget:git.git'"), "{msg}");
        Ok(())
    }

    /// A source declared absent is removed even once no apt package is left in
    /// the config. Android skips apt sources.
    #[cfg(all(unix, not(target_os = "android")))]
    #[test]
    fn absent_apt_source_runs_apt_without_packages() -> Result<()> {
        let apt = |toml: &str| -> Result<Option<ManagerPackages>> {
            let (_dir, config_files) = config_map_from_toml(&[("mise.toml", toml)])?;
            Ok(packages_from_config_files(&config_files)?
                .into_iter()
                .find(|mp| mp.manager.name() == "apt"))
        };
        let apt_only_sources = apt(r#"
            [bootstrap.apt.sources]
            gone = { state = "absent" }
            git-core = { ppa = "git-core/ppa" }
        "#)?
        .expect("an absent source runs apt");
        assert!(apt_only_sources.requests.is_empty());
        let ManagerPackageOptions::Apt { sources } = &apt_only_sources.options else {
            panic!("expected apt sources");
        };
        // only the absent one: git-core is not added without a package from it
        assert_eq!(
            sources.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["gone"]
        );
        // a run for a named apt package adds sources but removes none
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.apt.sources]
                gone = { state = "absent" }
                git-core = { ppa = "git-core/ppa" }
            "#,
        )])?;
        let named = packages_from_specs_with_config_files(&["apt:git".to_string()], &config_files)?
            .into_iter()
            .find(|mp| mp.manager.name() == "apt")
            .expect("apt runs for apt:git");
        let ManagerPackageOptions::Apt { sources } = &named.options else {
            panic!("expected apt sources");
        };
        assert_eq!(
            sources.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["git-core"]
        );
        // so do system dependencies and `packages use`, which attach sources
        let (_, mut attached) = package_sources_from_config_files(&config_files)
            .into_iter()
            .find(|(manager, _)| *manager == "apt")
            .expect("apt sources");
        drop_absent_sources(&mut attached);
        let ManagerPackageOptions::Apt { sources } = &attached else {
            panic!("expected apt sources");
        };
        assert_eq!(
            sources.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["git-core"]
        );
        // sources alone add nothing until a package needs them, as before
        assert!(
            apt(r#"
                [bootstrap.apt.sources]
                git-core = { ppa = "git-core/ppa" }
            "#)?
            .is_none()
        );
        Ok(())
    }

    /// Case folding is a property of the manager, not of `[bootstrap.packages]`:
    /// apt really does package `Git` and `git` separately.
    #[cfg(unix)]
    #[test]
    fn verbatim_package_names_that_differ_only_by_case_are_kept() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "mise.toml",
            r#"
                [bootstrap.packages]
                "apt:Git" = "latest"
                "apt:git" = { state = "absent" }
            "#,
        )])?;

        let apt = packages_from_config_files(&config_files)?
            .into_iter()
            .find(|mp| mp.manager.name() == "apt")
            .unwrap();
        assert_eq!(apt.requests.len(), 2);
        Ok(())
    }

    /// The guard runs after host filtering, so using `os` to pick between two
    /// spellings is still a config with one declaration per host.
    #[cfg(unix)]
    #[test]
    fn folded_package_names_filtered_apart_by_os_are_not_a_conflict() -> Result<()> {
        let current_os = mise_util::platform::OS.as_str();
        let inactive_os = if current_os == "linux" {
            "macos"
        } else {
            "linux"
        };
        let config = format!(
            r#"
                [bootstrap.packages]
                "winget:Git.Git" = {{ os = "{current_os}" }}
                "winget:git.git" = {{ state = "absent", os = "{inactive_os}" }}
            "#
        );
        let (_dir, config_files) = config_map_from_toml(&[("mise.toml", &config)])?;

        let winget = packages_from_config_files(&config_files)?
            .into_iter()
            .find(|mp| mp.manager.name() == "winget")
            .unwrap();
        assert_eq!(winget.requests.len(), 1);
        assert_eq!(winget.requests[0].name, "Git.Git");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_packages_from_config_files_filters_os_and_arch() -> Result<()> {
        let current_os = mise_util::platform::OS.as_str();
        let current_arch = mise_util::platform::ARCH.as_str();
        let inactive_os = if current_os == "linux" {
            "macos"
        } else {
            "linux"
        };
        let inactive_arch = if current_arch == "x64" {
            "arm64"
        } else {
            "x64"
        };
        let config = format!(
            r#"
                [bootstrap.packages]
                "brew:active-os" = {{ os = "{current_os}" }}
                "brew:active-platform" = {{ version = "1", os = ["{current_os}/{current_arch}", "windows"] }}
                "brew:inactive-os" = {{ os = ["{inactive_os}"] }}
                "brew:inactive-arch" = {{ os = "{current_os}/{inactive_arch}" }}
            "#
        );
        let (_dir, config_files) = config_map_from_toml(&[("config.toml", &config)])?;

        let packages = packages_from_config_files(&config_files)?;
        let brew = packages
            .into_iter()
            .find(|mp| mp.manager.name() == "brew")
            .unwrap();
        let requests = brew
            .requests
            .iter()
            .map(|request| (request.name.as_str(), request.version.as_deref()))
            .collect::<Vec<_>>();

        assert_eq!(
            requests,
            vec![("active-os", None), ("active-platform", Some("1"))]
        );
        Ok(())
    }

    #[test]
    fn package_env_selector_matches_active_environments() {
        let package = PackageTomlConfig::Options(Box::new(PackageOptionsTomlConfig {
            skip: false,
            options: vec![],
            version: "latest".to_string(),
            os: vec![],
            env: vec!["desktop".to_string(), "work".to_string()],
            adopt: None,
            appdir: None,
            state: PackageDesiredStateTomlConfig::Present,
            url: None,
            sha256: None,
            artifact: None,
            cask: None,
            channel: None,
            classic: None,
            scope: None,
            installer_type: None,
            override_args: None,
            names: Default::default(),
        }));

        assert!(package.is_env_supported(&["work".to_string()]));
        assert!(package.is_env_supported(&["home".to_string(), "desktop".to_string()]));
        assert!(!package.is_env_supported(&["home".to_string()]));
        assert!(!package.is_env_supported(&[]));
        assert!(PackageTomlConfig::Version("latest".to_string()).is_env_supported(&[]));
    }

    #[test]
    fn package_env_selector_rejects_blank_values() {
        for config in [r#"env = " ""#, r#"env = ["work", "\t"]"#] {
            let err = toml::from_str::<PackageOptionsTomlConfig>(config).unwrap_err();
            assert!(
                err.to_string()
                    .contains("package env must contain at least one non-empty selector"),
                "{err}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn inactive_env_packages_remain_protected_from_prune() -> Result<()> {
        let (_dir, config_files) = config_map_from_toml(&[(
            "config.toml",
            r#"
                [bootstrap.packages]
                "brew:profile-only" = { env = "__mise_inactive_test_env__" }
            "#,
        )])?;

        assert!(packages_from_config_files(&config_files)?.is_empty());
        let mut declared =
            prune_declarations_from_config_files(&config_files, &ConfigMap::default(), &["brew"])?;
        assert_eq!(declared.take("brew")[0].name, "profile-only");
        Ok(())
    }

    #[test]
    fn same_package_under_two_spellings_of_the_manager() {
        assert!(is_same_package("brew_cask:firefox", "brew-cask:firefox"));
        assert!(!is_same_package("brew_cask:fire_fox", "brew-cask:fire-fox"));
        assert!(!is_same_package("brew:firefox", "brew-cask:firefox"));
        assert!(is_same_package("curl", "curl"));
        assert!(!is_same_package("curl", "apt:curl"));
        assert!(is_same_package("winget:Git.Git", "winget:git.git"));
        assert!(!is_same_package("apt:Git", "apt:git"));
    }

    #[test]
    fn test_parse_use_spec() {
        let (mgr, req) = parse_use_spec("apt:curl").unwrap();
        assert_eq!(
            (mgr.as_str(), req.name.as_str(), req.version),
            ("apt", "curl", None)
        );

        let (mgr, req) = parse_use_spec("apt:curl@8.5.0-2").unwrap();
        assert_eq!(mgr, "apt");
        assert_eq!(req.name, "curl");
        assert_eq!(req.version.as_deref(), Some("8.5.0-2"));

        // a leading @ is a dnf group, not a version separator
        let (mgr, req) = parse_use_spec("dnf:@development-tools").unwrap();
        assert_eq!(mgr, "dnf");
        assert_eq!(req.name, "@development-tools");
        assert_eq!(req.version, None);
        let (_, req) = parse_use_spec("dnf:@development-tools@latest").unwrap();
        assert_eq!(req.name, "@development-tools");
        assert_eq!(req.version, None);

        // @latest is the same as no pin
        let (_, req) = parse_use_spec("dnf:bash@latest").unwrap();
        assert_eq!(req.version, None);

        let (mgr, req) = parse_use_spec("apk:zlib-dev@1.3.1-r2").unwrap();
        assert_eq!(mgr, "apk");
        assert_eq!(req.name, "zlib-dev");
        assert_eq!(req.version.as_deref(), Some("1.3.1-r2"));

        // apt arch qualifiers stay in the name
        let (_, req) = parse_use_spec("apt:gcc:arm64@13.2").unwrap();
        assert_eq!(req.name, "gcc:arm64");
        assert_eq!(req.version.as_deref(), Some("13.2"));

        // brew formula names contain '@' — never treated as a version
        let (mgr, req) = parse_use_spec("brew:postgresql@17").unwrap();
        assert_eq!(mgr, "brew");
        assert_eq!(req.name, "postgresql@17");
        assert_eq!(req.version, None);

        let (mgr, req) = parse_use_spec("brew-cask:temurin@17").unwrap();
        assert_eq!(mgr, "brew-cask");
        assert_eq!(req.name, "temurin@17");
        assert_eq!(req.version, None);

        let (mgr, req) = parse_use_spec("mas:497799835").unwrap();
        assert_eq!(mgr, "mas");
        assert_eq!(req.name, "497799835");
        assert_eq!(req.version, None);

        let (mgr, req) = parse_use_spec("mas:497799835@latest").unwrap();
        assert_eq!(mgr, "mas");
        assert_eq!(req.name, "497799835");
        assert_eq!(req.version, None);

        assert!(parse_use_spec("mas:com.example.App").is_err());
        assert!(parse_use_spec("mas:497799835@1").is_err());

        for spec in [
            "windows-capability:OpenSSH.Server",
            "windows-capability:OpenSSH.Server@latest",
            "windows_capability:OpenSSH.Server@latest",
        ] {
            let (mgr, req) = parse_use_spec(spec).unwrap();
            assert!(spec.starts_with(&format!("{mgr}:")));
            assert_eq!(req.name, "OpenSSH.Server");
            assert_eq!(req.version, None);
        }
        for mgr in ["windows-capability", "windows_capability"] {
            assert!(parse_use_spec(&format!("{mgr}:OpenSSH.Server@0.0.1.0")).is_err());
        }
        let (mgr, req) = parse_use_spec("brew_cask:temurin@17").unwrap();
        assert_eq!(
            (mgr.as_str(), req.name.as_str()),
            ("brew_cask", "temurin@17")
        );

        assert!(parse_use_spec("apt:curl@").is_err());
        assert!(parse_use_spec("noprefix").is_err());
    }

    #[test]
    fn test_brew_tap_name() {
        assert_eq!(
            brew_tap_name("railwaycat/emacsmacport/emacs-mac"),
            Some("railwaycat/emacsmacport")
        );
        assert_eq!(brew_tap_name("homebrew/core/jq"), None);
        assert_eq!(brew_tap_name("homebrew/cask/firefox"), None);
        assert_eq!(brew_tap_name("jq"), None);
        assert_eq!(brew_tap_name("too/many/slashes/here"), None);
    }

    #[test]
    fn test_repo_request_validation() {
        let request = repos::RepoRequest::from_toml(
            "~/src/dotfiles".to_string(),
            repos::RepoTomlConfig {
                url: Some("https://github.com/jdx/dotfiles.git".to_string()),
                git_ref: Some("main".to_string()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert!(request.path.is_absolute());
        assert_eq!(request.path_raw, "~/src/dotfiles");
        assert_eq!(request.url, "https://github.com/jdx/dotfiles.git");
        assert_eq!(request.git_ref.as_deref(), Some("main"));
        assert!(
            repos::RepoRequest::from_toml(
                "relative".to_string(),
                repos::RepoTomlConfig {
                    url: Some("https://github.com/jdx/dotfiles.git".to_string()),
                    git_ref: None,
                    ..Default::default()
                },
                None,
            )
            .is_err()
        );
    }

    // A value of the type the declaration gives `property`, to set the key to.
    fn sample_value(property: &serde_json::Value) -> toml::Value {
        if let Some(choice) = property
            .get("enum")
            .and_then(serde_json::Value::as_array)
            .and_then(|choices| choices.iter().find_map(serde_json::Value::as_str))
        {
            return toml::Value::String(choice.into());
        }
        let types: Vec<&str> = match &property["type"] {
            serde_json::Value::String(t) => vec![t.as_str()],
            serde_json::Value::Array(types) => types.iter().filter_map(|t| t.as_str()).collect(),
            _ => vec![],
        };
        if types.contains(&"boolean") {
            tv("true")
        } else if types.contains(&"integer") {
            tv("2")
        } else if types.contains(&"number") {
            tv("0.5")
        } else if types.contains(&"array") {
            tv(r#"["/Applications/Example.app"]"#)
        } else {
            panic!("no sample for {property}")
        }
    }

    // The schema is generated from `mise_config::bootstrap::Macos*`; the code that compiles
    // these keys into defaults is the `match` in `merge_*_defaults`. A key the declaration
    // lists but the code ignores fails here.
    #[test]
    fn the_declared_macos_keys_are_keys_the_code_reads() {
        use mise_config::bootstrap::{MacosDock, MacosFinder, MacosKeyboard, MacosTrackpad};
        use schemars::JsonSchema;

        fn declared<T: JsonSchema>() -> Vec<(String, toml::Value)> {
            let schema = schemars::generate::SchemaSettings::draft2020_12()
                .with(|settings| settings.inline_subschemas = true)
                .into_generator()
                .into_root_schema_for::<T>()
                .to_value();
            schema["properties"]
                .as_object()
                .expect("a table of keys")
                .iter()
                .map(|(key, property)| (key.clone(), sample_value(property)))
                .collect()
        }

        let sections = [
            ("dock", declared::<MacosDock>()),
            ("finder", declared::<MacosFinder>()),
            ("keyboard", declared::<MacosKeyboard>()),
            ("trackpad", declared::<MacosTrackpad>()),
        ];
        for (section, keys) in sections {
            assert!(!keys.is_empty(), "no keys declared for {section}");
            for (key, value) in keys {
                let mut macos = BootstrapMacosTomlConfig::default();
                let table = match section {
                    "dock" => &mut macos.dock,
                    "finder" => &mut macos.finder,
                    "keyboard" => &mut macos.keyboard,
                    _ => &mut macos.trackpad,
                };
                table.insert(key.clone(), value);
                let mut out = IndexMap::new();
                merge_friendly_macos_defaults(&mut out, &macos);
                assert!(
                    !out.is_empty(),
                    "[bootstrap.macos.{section}].{key} is declared, but the code ignores it"
                );
            }
        }
    }

    #[test]
    fn test_friendly_macos_defaults() {
        let mut macos = BootstrapMacosTomlConfig::default();
        macos.dock.insert("autohide".into(), tv("true"));
        macos.dock.insert("orientation".into(), tv(r#""left""#));
        macos.dock.insert("tilesize".into(), tv("48"));
        macos.dock.insert("magnification".into(), tv("true"));
        macos.dock.insert("largesize".into(), tv("96"));
        macos.dock.insert("show_recents".into(), tv("false"));
        macos.dock.insert("mru_spaces".into(), tv("false"));
        macos.finder.insert("show_all_files".into(), tv("true"));
        macos.finder.insert("show_pathbar".into(), tv("true"));
        macos.finder.insert("show_status_bar".into(), tv("true"));
        macos
            .finder
            .insert("show_extensions_warning".into(), tv("false"));
        macos
            .finder
            .insert("preferred_view_style".into(), tv(r#""list""#));
        macos.keyboard.insert("key_repeat".into(), tv("2"));
        macos.keyboard.insert("initial_key_repeat".into(), tv("15"));
        macos.keyboard.insert("press_and_hold".into(), tv("false"));
        macos.keyboard.insert("fn_state".into(), tv("true"));
        macos.trackpad.insert("tap_to_click".into(), tv("true"));
        macos
            .trackpad
            .insert("three_finger_drag".into(), tv("true"));

        let mut out = IndexMap::new();
        merge_friendly_macos_defaults(&mut out, &macos);

        assert_eq!(
            out.get(&("com.apple.dock".into(), "autohide".into())),
            Some(&tv("true"))
        );
        assert_eq!(
            out.get(&("com.apple.dock".into(), "orientation".into())),
            Some(&tv(r#""left""#))
        );
        assert_eq!(
            out.get(&("com.apple.dock".into(), "tilesize".into())),
            Some(&tv("48"))
        );
        assert_eq!(
            out.get(&("com.apple.dock".into(), "magnification".into())),
            Some(&tv("true"))
        );
        assert_eq!(
            out.get(&("com.apple.dock".into(), "largesize".into())),
            Some(&tv("96"))
        );
        assert_eq!(
            out.get(&("com.apple.dock".into(), "show-recents".into())),
            Some(&tv("false"))
        );
        assert_eq!(
            out.get(&("com.apple.dock".into(), "mru-spaces".into())),
            Some(&tv("false"))
        );
        assert_eq!(
            out.get(&("com.apple.finder".into(), "AppleShowAllFiles".into())),
            Some(&tv("true"))
        );
        assert_eq!(
            out.get(&("com.apple.finder".into(), "ShowPathbar".into())),
            Some(&tv("true"))
        );
        assert_eq!(
            out.get(&("com.apple.finder".into(), "ShowStatusBar".into())),
            Some(&tv("true"))
        );
        assert_eq!(
            out.get(&(
                "com.apple.finder".into(),
                "FXEnableExtensionChangeWarning".into()
            )),
            Some(&tv("false"))
        );
        assert_eq!(
            out.get(&("com.apple.finder".into(), "FXPreferredViewStyle".into())),
            Some(&tv(r#""Nlsv""#))
        );
        assert_eq!(
            out.get(&("NSGlobalDomain".into(), "KeyRepeat".into())),
            Some(&tv("2"))
        );
        assert_eq!(
            out.get(&("NSGlobalDomain".into(), "InitialKeyRepeat".into())),
            Some(&tv("15"))
        );
        assert_eq!(
            out.get(&("NSGlobalDomain".into(), "ApplePressAndHoldEnabled".into())),
            Some(&tv("false"))
        );
        assert_eq!(
            out.get(&("NSGlobalDomain".into(), "com.apple.keyboard.fnState".into())),
            Some(&tv("true"))
        );
        assert_eq!(
            out.get(&(
                "com.apple.AppleMultitouchTrackpad".into(),
                "Clicking".into()
            )),
            Some(&tv("true"))
        );
        assert_eq!(
            out.get(&(
                "com.apple.driver.AppleBluetoothMultitouch.trackpad".into(),
                "Clicking".into()
            )),
            Some(&tv("true"))
        );
        assert_eq!(
            out.get(&(
                "com.apple.AppleMultitouchTrackpad".into(),
                "TrackpadThreeFingerDrag".into()
            )),
            Some(&tv("true"))
        );
        assert_eq!(
            out.get(&(
                "com.apple.driver.AppleBluetoothMultitouch.trackpad".into(),
                "TrackpadThreeFingerDrag".into()
            )),
            Some(&tv("true"))
        );
    }

    #[test]
    fn test_extended_friendly_macos_defaults() {
        let cases = [
            (
                "dock",
                "autohide_delay",
                "com.apple.dock",
                "autohide-delay",
                "0",
            ),
            (
                "dock",
                "autohide_delay",
                "com.apple.dock",
                "autohide-delay",
                "0.5",
            ),
            (
                "dock",
                "autohide_time_modifier",
                "com.apple.dock",
                "autohide-time-modifier",
                "0",
            ),
            (
                "dock",
                "autohide_time_modifier",
                "com.apple.dock",
                "autohide-time-modifier",
                "0.5",
            ),
            (
                "finder",
                "sort_folders_first",
                "com.apple.finder",
                "_FXSortFoldersFirst",
                "true",
            ),
            (
                "finder",
                "sort_folders_first",
                "com.apple.finder",
                "_FXSortFoldersFirst",
                "false",
            ),
            (
                "finder",
                "save_new_documents_to_cloud",
                "NSGlobalDomain",
                "NSDocumentSaveNewDocumentsToCloud",
                "true",
            ),
            (
                "finder",
                "save_new_documents_to_cloud",
                "NSGlobalDomain",
                "NSDocumentSaveNewDocumentsToCloud",
                "false",
            ),
            (
                "keyboard",
                "automatic_capitalization",
                "NSGlobalDomain",
                "NSAutomaticCapitalizationEnabled",
                "true",
            ),
            (
                "keyboard",
                "automatic_capitalization",
                "NSGlobalDomain",
                "NSAutomaticCapitalizationEnabled",
                "false",
            ),
            (
                "keyboard",
                "automatic_spelling_correction",
                "NSGlobalDomain",
                "NSAutomaticSpellingCorrectionEnabled",
                "true",
            ),
            (
                "keyboard",
                "automatic_spelling_correction",
                "NSGlobalDomain",
                "NSAutomaticSpellingCorrectionEnabled",
                "false",
            ),
        ];
        for (section, key, domain, raw, value) in cases {
            for valid in [true, false] {
                let mut macos = BootstrapMacosTomlConfig::default();
                let entries = match section {
                    "dock" => &mut macos.dock,
                    "finder" => &mut macos.finder,
                    "keyboard" => &mut macos.keyboard,
                    _ => unreachable!(),
                };
                entries.insert(
                    key.into(),
                    if valid { tv(value) } else { tv(r#""invalid""#) },
                );
                let mut out = IndexMap::new();
                merge_friendly_macos_defaults(&mut out, &macos);
                if valid {
                    assert_eq!(out.len(), 1);
                    assert_eq!(out.get(&(domain.into(), raw.into())), Some(&tv(value)));
                } else {
                    assert!(out.is_empty(), "{section}.{key} accepted a string");
                }
            }
        }
    }

    #[test]
    fn test_friendly_macos_defaults_validation() {
        let mut macos = BootstrapMacosTomlConfig::default();
        macos.dock.insert("orientation".into(), tv(r#""top""#));
        macos.dock.insert("tilesize".into(), tv("true"));
        macos.dock.insert("unknown".into(), tv("true"));
        macos
            .finder
            .insert("preferred_view_style".into(), tv(r#""coverflow""#));
        macos.keyboard.insert("key_repeat".into(), tv(r#""fast""#));
        macos.trackpad.insert("tap_to_click".into(), tv("[true]"));

        let mut out = IndexMap::new();
        merge_friendly_macos_defaults(&mut out, &macos);

        assert!(out.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_dock_apps_precedence_keeps_winning_semantics() -> Result<()> {
        let friendly = r#"[bootstrap.macos.dock]
apps = ["/Applications/Example.app"]"#;
        let raw = r#"[bootstrap.macos.defaults."com.apple.dock"]
persistent-apps = []"#;
        let explicit = r#"[[bootstrap.macos.defaults_entries]]
domain = "com.apple.dock"
key = "persistent-apps"
value = []"#;
        let config = crate::host::config().await?;
        for (local, global, expected_friendly) in [
            (friendly.to_string(), raw, true),
            (raw.to_string(), friendly, false),
            (format!("{friendly}\n{raw}"), "", false),
            (format!("{friendly}\n{explicit}"), "", false),
        ] {
            let (_tmp, files) =
                config_map_from_toml(&[("local.toml", &local), ("global.toml", global)])?;
            let requests = defaults_from_config_files(&config, &files);
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].dock_apps, expected_friendly);
            assert_eq!(requests[0].key, "persistent-apps");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_macos_defaults_render_templates() -> Result<()> {
        let local = r#"[bootstrap.macos.defaults."com.example"]
folders = [{ url = "file://{{ config_root }}/Downloads/" }]
frame = "{{0, 0}, {800, 600}}"
broken = "{{ unterminated"
[[bootstrap.macos.defaults_entries]]
domain = "com.example"
key = "location"
host = "current"
value = "{{ config_root }}/shots""#;
        let global = r#"[bootstrap.macos.defaults."com.example"]
broken = "shadowed""#;
        let config = crate::host::config().await?;
        let (tmp, files) = config_map_from_toml(&[("local.toml", local), ("global.toml", global)])?;
        let root = crate::host::config_root(&tmp.path().join("local.toml"));
        let root = root.to_string_lossy();
        let values: IndexMap<_, _> = defaults_from_config_files(&config, &files)
            .into_iter()
            .map(|r| (r.key, r.value.to_json()))
            .collect();
        assert_eq!(
            values["folders"][0]["url"],
            format!("file://{root}/Downloads/")
        );
        assert_eq!(values["frame"], "{{0, 0}, {800, 600}}");
        assert_eq!(values["location"], format!("{root}/shots"));
        // a value that fails to render is skipped, not replaced by a lower one
        assert!(!values.contains_key("broken"));
        Ok(())
    }

    #[test]
    fn test_raw_macos_defaults_override_friendly_defaults() {
        let mut friendly = IndexMap::new();
        friendly.insert(
            ("com.apple.dock".into(), "autohide".into()),
            toml::Value::Boolean(true),
        );
        friendly.insert(
            ("com.apple.dock".into(), "tilesize".into()),
            toml::Value::Integer(48),
        );
        let mut raw = IndexMap::new();
        raw.insert(
            ("com.apple.dock".into(), "autohide".into()),
            toml::Value::Boolean(false),
        );

        let merged = merge_raw_over_friendly_macos_defaults(friendly, raw);

        assert_eq!(
            merged.get(&("com.apple.dock".into(), "autohide".into())),
            Some(&toml::Value::Boolean(false))
        );
        assert_eq!(
            merged.get(&("com.apple.dock".into(), "tilesize".into())),
            Some(&toml::Value::Integer(48))
        );
    }

    #[test]
    fn test_shell_activation_setting_bool_string_and_table_forms() {
        assert_eq!(
            shell_activation_setting("zshrc", tv("true")),
            Some(ShellActivationSetting {
                enabled: true,
                mode: None
            })
        );
        assert_eq!(
            shell_activation_setting("bashrc", tv("false")),
            Some(ShellActivationSetting {
                enabled: false,
                mode: None
            })
        );
        assert_eq!(
            shell_activation_setting("zprofile", tv(r#""shims""#)),
            Some(ShellActivationSetting {
                enabled: true,
                mode: Some(ShellActivationMode::Shims)
            })
        );
        assert_eq!(
            shell_activation_setting("fish", tv(r#"{enabled = true, mode = "activate"}"#)),
            Some(ShellActivationSetting {
                enabled: true,
                mode: Some(ShellActivationMode::Activate)
            })
        );
        assert_eq!(
            shell_activation_setting("fish", tv(r#""auto""#)),
            Some(ShellActivationSetting {
                enabled: true,
                mode: Some(ShellActivationMode::Auto)
            })
        );
        assert_eq!(
            shell_activation_setting("fish", tv("{enabled = false}")),
            Some(ShellActivationSetting {
                enabled: false,
                mode: None
            })
        );
    }

    #[test]
    fn test_shell_activation_setting_skips_invalid_options() {
        assert_eq!(
            shell_activation_setting("zshrc", tv(r#"{enabled = true, prompt = true}"#)),
            None
        );
        assert_eq!(shell_activation_setting("zshrc", tv("{}")), None);
        assert_eq!(shell_activation_setting("zshrc", tv(r#""yes""#)), None);
        assert_eq!(
            shell_activation_setting("zshrc", tv(r#"{enabled = true, mode = "yes"}"#)),
            None
        );
    }

    #[test]
    fn test_local_friendly_macos_defaults_override_global_raw_defaults() {
        let mut merged = IndexMap::new();

        let global_friendly = IndexMap::new();
        let mut global_raw = IndexMap::new();
        global_raw.insert(
            ("com.apple.dock".into(), "autohide".into()),
            toml::Value::Boolean(false),
        );
        for (key, value) in merge_raw_over_friendly_macos_defaults(global_friendly, global_raw) {
            merged.insert(key, value);
        }

        let mut local_friendly = IndexMap::new();
        local_friendly.insert(
            ("com.apple.dock".into(), "autohide".into()),
            toml::Value::Boolean(true),
        );
        let local_raw = IndexMap::new();
        for (key, value) in merge_raw_over_friendly_macos_defaults(local_friendly, local_raw) {
            merged.insert(key, value);
        }

        assert_eq!(
            merged.get(&("com.apple.dock".into(), "autohide".into())),
            Some(&toml::Value::Boolean(true))
        );
    }

    #[test]
    fn test_macos_defaults_entry_count_includes_friendly_defaults() {
        let mut macos = BootstrapMacosTomlConfig::default();
        macos.dock.insert("autohide".into(), tv("true"));
        macos.trackpad.insert("tap_to_click".into(), tv("true"));
        macos.defaults.insert(
            "com.apple.dock".into(),
            tv(r#"{ autohide = false, tilesize = 48 }"#),
        );
        macos.defaults.insert("malformed".into(), tv("true"));

        assert_eq!(macos_defaults_entry_count(&macos), 5);
        macos.defaults_entries.push(BootstrapMacosDefaultsEntry {
            domain: "NSGlobalDomain".into(),
            key: "KeyRepeat".into(),
            host: HostScope::Current,
            scope: DefaultsScope::User,
            path: None,
            value: tv("3"),
        });
        assert_eq!(macos_defaults_entry_count(&macos), 6);
    }

    #[test]
    fn unprefixed_key_picks_the_first_available_manager_and_applies_names() {
        let plain = PackageTomlConfig::Version("latest".to_string());
        let available = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();

        // the distribution's manager beats Homebrew, which also runs on Linux
        let both = available(&["brew", "apt"]);
        assert_eq!(
            resolve_unprefixed("git", &plain, &both).unwrap(),
            ("apt".to_string(), "git".to_string())
        );
        let fedora = available(&["brew", "dnf"]);
        assert_eq!(resolve_unprefixed("git", &plain, &fedora).unwrap().0, "dnf");
        let mac = available(&["brew"]);
        assert_eq!(resolve_unprefixed("git", &plain, &mac).unwrap().0, "brew");

        // names renames the package for the selected manager only
        let mapped: PackageTomlConfig =
            toml::from_str(r#"v = { names = { apt = "libssl-dev", dnf = "openssl-devel" } }"#)
                .map(|t: std::collections::BTreeMap<String, PackageTomlConfig>| {
                    t.into_values().next().unwrap()
                })
                .unwrap();
        assert_eq!(
            resolve_unprefixed("openssl", &mapped, &both).unwrap().1,
            "libssl-dev"
        );
        assert_eq!(
            resolve_unprefixed("openssl", &mapped, &fedora).unwrap().1,
            "openssl-devel"
        );
        assert_eq!(
            resolve_unprefixed("openssl", &mapped, &mac).unwrap().1,
            "openssl"
        );

        // nothing available is an error, not a guess
        assert!(resolve_unprefixed("git", &plain, &[]).is_err());
    }
}
