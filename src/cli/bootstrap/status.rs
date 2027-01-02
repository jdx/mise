//! `mise bootstrap status`: the state of every configured part, and the
//! helpers that print a file's state.

use std::collections::HashSet;
use std::sync::Arc;

use jdx_err::Result;
use serde_json::{Value, json};

use super::macos::{
    launchd_daemon_json, macos_host_status, spotlight_status, unavailable_defaults_json,
};

use crate::config::Config;
use crate::path::PathExt;
use crate::system;
use crate::system::defaults::DefaultsState;
use crate::system::files::{FileMode, FileState};
use crate::system::launchd::LaunchdState;
use crate::system::login_shell::LoginShellState;
use crate::system::packages::{PackageDesiredState, PackageState};
use crate::system::repos::RepoState;
use crate::system::resources::ResourceAction;
use crate::toolset::ResolveOptions;
use crate::ui::table::MiseTable;

/// Show the state of every configured bootstrap part
///
/// Lists the hostname and timezone, secret inputs, packages, accounts, files
/// and directories, services, the firewall, Compose projects, repositories,
/// dotfiles, shell activation, macOS defaults, LaunchAgents and LaunchDaemons,
/// systemd user units, the login shell, `[tools]`, and the system dependencies
/// of those tools, without changing anything.
/// Checking dotfiles can render trusted templates, which may run `exec()`.
/// The rest of `[bootstrap.settings]` is not checked yet: use
/// `mise bootstrap settings status`.
///
/// `--missing` exits with status 1 if anything differs from the config, or if
/// an `on_change` command of a file or directory is due; it still lists every
/// entry.
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_alias = "ls",
    verbatim_doc_comment,
    example(
        "mise bootstrap status",
        help = "List every configured part and its state"
    ),
    example(
        "mise bootstrap status --missing",
        help = "Exit with status 1 if anything differs from the config"
    ),
    example("mise bootstrap status --json", help = "Print the state as JSON"),
    example(
        "mise bootstrap status --last-applied",
        help = "Show only when bootstrap last applied, by whom, and what it changed"
    )
)]
pub(super) struct BootstrapStatus {
    /// Read the local pull activity or last apply without checking for drift
    #[usage(long)]
    live: bool,

    /// Read live status over SSH for inventory hosts matching any given tag
    #[usage(long, value_name = "TAG")]
    tag: Vec<String>,

    /// Poll again two seconds after each live status check finishes. With --json, print one array per poll
    #[usage(long)]
    watch: bool,

    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Show only the record of the last successful `mise bootstrap` apply
    ///
    /// Every apply that finishes without an error records the mise version,
    /// time, user, config environments, a hash of the loaded config files, the
    /// source commit for a `mise bootstrap remote` run, and resource counts per
    /// kind. The record is kept in `/var/db/mise/bootstrap/last-applied.json`
    /// (macOS) or `/var/lib/mise/bootstrap/last-applied.json` (Linux) when mise
    /// can write there without a password prompt, and in
    /// `$MISE_STATE_DIR/bootstrap/last-applied.json` otherwise; the newer is
    /// shown. With `--json`, prints `null` when there is none. No bootstrap
    /// configuration is read or checked.
    #[usage(long, verbatim_doc_comment)]
    last_applied: bool,

    /// Exit with status 1 if anything differs from the config (all entries are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,
}

struct BootstrapStatusReport {
    rows: Vec<Vec<String>>,
    json: serde_json::Map<String, Value>,
    any_missing: bool,
}

impl BootstrapStatusReport {
    fn new() -> Self {
        Self {
            rows: vec![],
            json: serde_json::Map::new(),
            any_missing: false,
        }
    }

    fn row(
        &mut self,
        part: impl Into<String>,
        item: impl Into<String>,
        current: impl Into<String>,
        state: impl Into<String>,
        missing: bool,
    ) {
        self.any_missing |= missing;
        self.rows
            .push(vec![part.into(), item.into(), current.into(), state.into()]);
    }

    fn append(&mut self, mut other: Self) {
        self.any_missing |= other.any_missing;
        self.rows.append(&mut other.rows);
        self.json.append(&mut other.json);
    }
}

impl BootstrapStatus {
    pub(super) async fn run(self) -> Result<()> {
        if self.live || self.watch || !self.tag.is_empty() {
            if self.missing || self.prompt_secrets || self.last_applied {
                jdx_err::bail!(
                    "live status cannot be combined with --missing, --prompt-secrets or --last-applied"
                );
            }
            return super::fleet::run(&self.tag, self.watch, self.json).await;
        }
        mise_util::output::ignore_closed_if(self.missing);
        if self.last_applied {
            // an unreadable record is an error, so `null` always means none;
            // `bootstrap remote status` relies on that
            let last_applied = system::last_applied::try_read_latest()?;
            if self.json {
                miseprintln!("{}", serde_json::to_string_pretty(&last_applied)?);
            } else if let Some(record) = &last_applied {
                miseprintln!("{}", record.describe(jiff::Timestamp::now()));
            } else {
                info!("bootstrap has not been applied on this machine");
            }
            return Ok(());
        }
        let last_applied = system::last_applied::read_latest();
        let config = Config::get().await?;
        system::repeat::check(&*config)?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let mut report = self.collect(&config, &secrets).await?;
        // a sudo grant an interrupted `bootstrap remote --initial-user` run
        // left; the next `mise bootstrap` removes it
        let first_run_grant = system::first_run_grant::find(false);
        if matches!(
            first_run_grant,
            Some(system::first_run_grant::Found::Leftover(_))
        ) {
            report.any_missing = true;
        }
        if self.json {
            report
                .json
                .insert("last_applied".to_string(), json!(last_applied));
            report.json.insert(
                "first_run_grant".to_string(),
                match &first_run_grant {
                    None => json!(null),
                    Some(found) => json!({
                        "path": system::first_run_grant::PATH,
                        "state": match found {
                            system::first_run_grant::Found::Leftover(_) => "leftover",
                            system::first_run_grant::Found::NotOurs => "not_ours",
                            system::first_run_grant::Found::Unreadable(_) => "unreadable",
                        },
                        "user": match found {
                            system::first_run_grant::Found::Leftover(user) => json!(user),
                            _ => json!(null),
                        },
                        "message": system::first_run_grant::describe(found),
                    }),
                },
            );
            miseprintln!("{}", serde_json::to_string_pretty(&report.json)?);
        } else {
            if report.rows.is_empty() {
                info!("nothing configured for bootstrap");
            } else {
                let mut table = MiseTable::new(false, &["Part", "Item", "Current", "State"]);
                for row in report.rows {
                    table.add_row(row);
                }
                table.print()?;
            }
            match &last_applied {
                Some(record) => {
                    miseprintln!("Last applied {}", record.describe(jiff::Timestamp::now()))
                }
                None => miseprintln!("Last applied: never"),
            }
            if let Some(found) = &first_run_grant {
                warn!("{}", system::first_run_grant::describe(found));
            }
        }
        if self.missing && report.any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }

    async fn collect(
        &self,
        config: &Arc<Config>,
        secrets: &system::secrets::SecretValues,
    ) -> Result<BootstrapStatusReport> {
        let mut report = BootstrapStatusReport::new();
        let (files, directories, unavailable_files) =
            system::managed_files::status_requests_from_config(config, secrets)?;
        let accounts = system::accounts::prepare_requests_from_config(config)?;
        system::managed_files::validate_principals(
            &files,
            &directories,
            system::accounts::SUPPORTED.then_some(&accounts),
            // Report a file owned by an account bootstrap declares but has
            // not created yet as pending, as a dry run does.
            true,
        )?;
        let service_requests = system::services::status_requests_from_config(config)?;
        let mut plugin_services = system::plugin_services::requests_from_config(config)?;
        let firewall_request = system::firewall::status_request_from_config(config)?;
        let user_services = system::services_common::user_service_names(config)?;
        system::services::validate_notifications(
            &files,
            &directories,
            &service_requests,
            &plugin_services,
            &user_services,
        )?;
        system::plugin_services::inspect_requests(&mut plugin_services).await;
        let notified_services = system::managed_files::pending_notifications(&files, &directories)?;
        let compose_requests = system::compose::requests_from_config(config, secrets)?;
        // Dotfile templates may consume bootstrap secrets. Inspect them before
        // reporting used secrets, but append their rows in the usual order.
        let mut dotfiles_report = BootstrapStatusReport::new();
        self.collect_dotfiles(config, secrets, &mut dotfiles_report)?;
        self.collect_host(config, &mut report)?;
        self.collect_secrets(&secrets.used_statuses()?, &mut report);
        self.collect_command_line_tools(config, &mut report);
        self.collect_packages(config, &mut report).await?;
        self.collect_accounts(&accounts, &mut report);
        let on_change = system::on_change::plans(
            config,
            &files,
            &directories,
            system::managed_files::ApplyBatches::PerPhase,
            super::bootstrap_hooks_enabled(),
        )?;
        self.collect_files(files, directories, unavailable_files, &mut report)?;
        self.collect_on_change(&on_change, &mut report);
        self.collect_ssh(config, &mut report)?;
        self.collect_windows_environment(config, &mut report)?;
        self.collect_services(
            &service_requests,
            &plugin_services,
            &notified_services,
            &mut report,
        );
        self.collect_user_services(config, &mut report).await?;
        self.collect_firewall(firewall_request.as_ref(), &mut report);
        self.collect_compose(&compose_requests, &mut report);
        self.collect_repos(config, &mut report).await?;
        report.append(dotfiles_report);
        self.collect_shell(config, &mut report)?;
        self.collect_defaults(config, &mut report).await?;
        self.collect_launchd(config, &mut report).await?;
        self.collect_launchd_daemons(config, &mut report).await?;
        self.collect_systemd(config, &mut report).await?;
        self.collect_user(config, &mut report)?;
        self.collect_tools(config, &mut report).await?;
        self.collect_account_tools(config, &mut report)?;
        self.collect_plugin_deps(config, &mut report).await?;
        Ok(report)
    }

    /// `[bootstrap.settings.host]`, which `mise bootstrap` applies first.
    fn collect_host(&self, config: &Arc<Config>, report: &mut BootstrapStatusReport) -> Result<()> {
        let statuses = system::host_settings::status(&system::host_settings::from_config(config)?);
        for status in &statuses {
            let current = if status.is_set() || status.current.is_empty() {
                status.current.clone()
            } else {
                format!("{} (want {})", status.current, status.desired)
            };
            report.row(
                "host",
                status.key,
                current,
                status.state_str(),
                !status.is_set(),
            );
        }
        report.json.insert(
            "host".to_string(),
            json!(
                statuses
                    .iter()
                    .map(|status| json!({
                        "key": status.key,
                        "value": status.desired,
                        "current": status.current,
                        "state": status.state_str(),
                    }))
                    .collect::<Vec<_>>()
            ),
        );
        Ok(())
    }

    fn collect_secrets(
        &self,
        statuses: &[system::secrets::SecretStatus],
        report: &mut BootstrapStatusReport,
    ) {
        for status in statuses {
            report.row(
                "secret",
                &status.name,
                status.state.to_string(),
                &status.env,
                !status.state.is_usable(),
            );
        }
        report.json.insert("secrets".to_string(), json!(statuses));
    }

    /// Report the Xcode Command Line Tools only on macOS and only when the
    /// config asks for them, so an unset or false key adds no row.
    fn collect_command_line_tools(&self, config: &Arc<Config>, report: &mut BootstrapStatusReport) {
        if !cfg!(target_os = "macos") || !system::command_line_tools_from_config(config) {
            return;
        }
        let installed = system::command_line_tools::is_installed();
        let state = if installed { "installed" } else { "missing" };
        report.row(
            "command-line-tools",
            "Xcode Command Line Tools",
            system::command_line_tools::INSTALL_DIR,
            state,
            !installed,
        );
        report.json.insert(
            "command_line_tools".to_string(),
            json!({
                "installed": installed,
                "path": system::command_line_tools::INSTALL_DIR,
                "state": state,
            }),
        );
    }

    fn collect_accounts(
        &self,
        requests: &system::accounts::AccountRequests,
        report: &mut BootstrapStatusReport,
    ) {
        let resources = system::accounts::plans(requests);
        for resource in &resources {
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                resource.current.clone(),
                resource.action.to_string(),
                resource.action != system::resources::ResourceAction::Noop,
            );
        }
        report.json.insert("accounts".to_string(), json!(resources));
    }

    fn collect_ssh(&self, config: &Arc<Config>, report: &mut BootstrapStatusReport) -> Result<()> {
        let requests = system::ssh::requests_from_config(config)?;
        if requests.is_empty() {
            return Ok(());
        }
        system::ssh::warn_about_current(&requests);
        let resources = system::ssh::plans(&requests)?;
        for resource in &resources {
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                resource.current.clone(),
                resource.action.to_string(),
                resource.action != ResourceAction::Noop,
            );
        }
        report.json.insert("ssh".to_string(), json!(resources));
        Ok(())
    }

    fn collect_files(
        &self,
        files: Vec<system::managed_files::ManagedFileRequest>,
        directories: Vec<system::managed_files::ManagedDirectoryRequest>,
        mut unavailable: Vec<system::resources::ResourcePlan>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let (file_plans, mut resources) = system::managed_files::plans(
            &files,
            &directories,
            system::managed_files::ApplyBatches::PerPhase,
        )?;
        resources.extend(file_plans);
        resources.append(&mut unavailable);
        for resource in &resources {
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                resource.current.clone(),
                resource.action_label(),
                resource.action != system::resources::ResourceAction::Noop,
            );
        }
        report.json.insert("files".to_string(), json!(resources));
        Ok(())
    }

    /// The `on_change` commands of files and directories that are due.
    fn collect_on_change(
        &self,
        resources: &[system::resources::ResourcePlan],
        report: &mut BootstrapStatusReport,
    ) {
        for resource in resources {
            // a command says more than its place in the run
            let item = match resource.action {
                ResourceAction::Run => &resource.desired,
                _ => &resource.id.name,
            };
            report.row(
                resource.id.kind.clone(),
                item.clone(),
                resource.current.clone(),
                resource.action.to_string(),
                true,
            );
        }
        report
            .json
            .insert("on_change".to_string(), json!(resources));
    }

    fn collect_services(
        &self,
        requests: &[system::services::ServiceRequest],
        plugin_requests: &[system::plugin_services::PluginServiceRequest],
        notified_services: &system::services::ServiceNotifications,
        report: &mut BootstrapStatusReport,
    ) {
        let mut resources = system::services::plans_with_notifications(requests, notified_services);
        resources.extend(system::plugin_services::plans_with_notifications(
            plugin_requests,
            notified_services,
        ));
        for resource in &resources {
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                resource.current.clone(),
                resource.action.to_string(),
                resource.action != system::resources::ResourceAction::Noop,
            );
        }
        report.json.insert("services".to_string(), json!(resources));
    }

    async fn collect_user_services(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let requests = system::user_services::requests_from_config(config)?;
        let statuses = system::user_services::status(&requests).await?;
        for status in &statuses {
            let missing = status.action != system::resources::ResourceAction::Noop;
            report.row(
                "user-service",
                status.name.clone(),
                status.current.clone(),
                status.action.to_string(),
                missing,
            );
        }
        report
            .json
            .insert("user_services".to_string(), json!(statuses));
        Ok(())
    }

    fn collect_windows_environment(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let environment = system::windows_environment::from_config(config)?;
        let resources = system::windows_environment::plans(&environment);
        for resource in &resources {
            let missing = resource.action != system::resources::ResourceAction::Noop;
            let current = if missing {
                format!("{} (want {})", resource.current, resource.desired)
            } else {
                resource.current.clone()
            };
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                current,
                resource.action.to_string(),
                missing,
            );
        }
        report
            .json
            .insert("windows_environment".to_string(), json!(resources));
        Ok(())
    }

    fn collect_firewall(
        &self,
        request: Option<&system::firewall::FirewallRequest>,
        report: &mut BootstrapStatusReport,
    ) {
        // without a firewall section, a firewall still on record gets a row
        let resources = match request {
            Some(request) => request.plans(),
            None => system::firewall::recorded_without_config_plans(),
        };
        for resource in &resources {
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                resource.current.clone(),
                resource.action.to_string(),
                resource.action != system::resources::ResourceAction::Noop,
            );
        }
        report.json.insert("firewall".to_string(), json!(resources));
    }

    fn collect_compose(
        &self,
        requests: &[system::compose::ComposeRequest],
        report: &mut BootstrapStatusReport,
    ) {
        let resources = system::compose::plans(requests, false);
        for resource in &resources {
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                resource.current.clone(),
                resource.action.to_string(),
                resource.action != system::resources::ResourceAction::Noop,
            );
        }
        report.json.insert("compose".to_string(), json!(resources));
    }

    async fn collect_plugin_deps(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let trs = config.get_tool_request_set().await?;
        let mut seen = HashSet::new();
        let mut json_entries = vec![];
        for tr in trs.tools.values().flatten() {
            if !tr.is_os_supported() {
                continue;
            }
            let ba = tr.ba();
            if !seen.insert(ba.short.clone()) {
                continue;
            }
            let Some(backend) = crate::backend::get(ba) else {
                continue;
            };
            let deps = backend.system_dependencies();
            if deps.is_empty() {
                continue;
            }
            for status in crate::system::deps::detect(&deps).await {
                let optional = status.dep.optional.is_some();
                let (state, missing) = if status.satisfied {
                    ("satisfied".to_string(), false)
                } else if optional {
                    ("optional missing".to_string(), false)
                } else {
                    ("missing".to_string(), true)
                };
                report.row(
                    "plugin-deps",
                    format!("{}: {}", ba.tool_name, status.dep.label()),
                    status.found.clone().unwrap_or_default(),
                    state.clone(),
                    missing,
                );
                json_entries.push(json!({
                    "tool": ba.tool_name,
                    "dependency": status.dep.label(),
                    "found": status.found,
                    "optional": optional,
                    "state": state.replace(' ', "_"),
                }));
            }
        }
        report
            .json
            .insert("plugin_deps".to_string(), json!(json_entries));
        Ok(())
    }

    async fn collect_packages(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let mut json_out = serde_json::Map::new();
        for mp in system::packages_from_config(config)? {
            let name = mp.manager.name();
            let reason = if mp.disabled {
                Some("excluded by the system_packages.managers setting".to_string())
            } else {
                mp.manager.unavailable_reason_async().await
            };
            if let Some(reason) = reason {
                for req in &mp.requests {
                    report.row(
                        "packages",
                        format!("{name}:{req}"),
                        "",
                        format!("skipped ({reason})"),
                        false,
                    );
                }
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
                            })
                        }).collect::<Vec<_>>(),
                    }),
                );
                continue;
            }
            let statuses = mp
                .manager
                .installed_with_options(&mp.requests, &mp.options)
                .await?;
            let mut json_pkgs = vec![];
            for s in statuses {
                let auto_updates = s.state.auto_updates();
                let desired_absent = s.request.desired == PackageDesiredState::Absent;
                let held = if desired_absent {
                    None
                } else {
                    mp.manager.held_back(&s, &mp.options).await
                };
                let (installed_version, state, reason, missing) = match (&s.state, desired_absent) {
                    (PackageState::Missing, true) => {
                        ("".to_string(), "absent", None::<&str>, false)
                    }
                    (PackageState::Installed { version }, true)
                    | (PackageState::NeedsRepair { installed: version }, true)
                    | (PackageState::VersionMismatch { installed: version }, true) => {
                        (version.clone(), "unexpectedly installed", None, true)
                    }
                    #[cfg(unix)]
                    (PackageState::InstalledAutoUpdates { version }, true)
                    | (PackageState::OptionsMismatch { installed: version }, true) => {
                        (version.clone(), "unexpectedly installed", None, true)
                    }
                    (PackageState::Installed { version }, false) => {
                        (version.clone(), "installed", None::<&str>, false)
                    }
                    #[cfg(unix)]
                    (PackageState::InstalledAutoUpdates { version }, false) => {
                        (version.clone(), "installed", None::<&str>, false)
                    }
                    (PackageState::Missing, false) => ("".to_string(), "missing", None, true),
                    #[cfg(unix)]
                    (PackageState::OptionsMismatch { installed }, false) => {
                        (installed.clone(), "options mismatch", None, true)
                    }
                    (PackageState::NeedsRepair { installed }, false) => {
                        (installed.clone(), "needs repair", None, true)
                    }
                    (PackageState::VersionMismatch { installed }, false) => {
                        (installed.clone(), "version mismatch", None, true)
                    }
                    #[cfg(unix)]
                    (PackageState::Unavailable { reason, .. }, _) => {
                        ("".to_string(), "skipped", Some(reason.as_str()), false)
                    }
                    (PackageState::Unresolved { reason }, _) => {
                        ("".to_string(), "error", Some(reason.as_str()), true)
                    }
                };
                // the manager's own name for an opaque identifier (a Mac App
                // Store ID), or the tap a moved formula was installed from
                let label = match &s.display_name {
                    Some(display_name) => format!("{name}:{} ({display_name})", s.request),
                    None => format!("{name}:{}", s.request),
                };
                report.row(
                    "packages",
                    label,
                    installed_version.clone(),
                    crate::cli::system::state_cell(state, reason, auto_updates, held.as_deref()),
                    missing,
                );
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
                if let Some(reason) = reason.or(held.as_deref()) {
                    package["reason"] = json!(reason);
                }
                if auto_updates {
                    package["auto_updates"] = json!(true);
                }
                if self.json
                    && let Some(management) = mp.manager.management(&s, &mp.options).await
                {
                    package["managed_by"] = json!(management.as_str());
                }
                json_pkgs.push(package);
            }
            json_out.insert(
                name.to_string(),
                json!({ "available": true, "packages": json_pkgs }),
            );
        }
        report.json.insert("packages".to_string(), json!(json_out));
        Ok(())
    }

    async fn collect_repos(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let repos = system::repos_from_config(config);
        let mut json_entries = vec![];
        for s in system::repos::status(&repos).await? {
            let state = s.state.as_str();
            let (row_state, reason, missing) = match &s.state {
                RepoState::Current => ("current".to_string(), "".to_string(), false),
                RepoState::Missing => ("missing".to_string(), "".to_string(), true),
                RepoState::Differs => ("differs".to_string(), "".to_string(), true),
                RepoState::Dirty => (
                    "dirty (local changes)".to_string(),
                    "local changes".to_string(),
                    true,
                ),
                RepoState::Conflict(reason) => {
                    (format!("conflict ({reason})"), reason.clone(), true)
                }
            };
            report.row(
                "repos",
                s.request.path_raw.clone(),
                s.current_ref.clone().unwrap_or_default(),
                row_state,
                missing,
            );
            json_entries.push(json!({
                "path": s.request.path,
                "path_raw": s.request.path_raw,
                "url": s.request.url,
                "ref": s.request.git_ref,
                "origin": s.origin,
                "current_ref": s.current_ref,
                "current_sha": s.current_sha,
                "state": state,
                "reason": reason,
            }));
        }
        report.json.insert("repos".to_string(), json!(json_entries));
        Ok(())
    }

    fn collect_dotfiles(
        &self,
        config: &Arc<Config>,
        secrets: &system::secrets::SecretValues,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let mut json_files = vec![];
        let files = system::files::files_from_config(config)?;
        system::files::validate_composed_file_footprints(&files)?;
        for req in files {
            // an absent entry that cannot be checked (a directory at the
            // target, say) is an error, not a pending removal
            let (state, removable) = match system::files::check(config, &req, secrets) {
                Ok(state) => (state, true),
                Err(err) => (system::files::FileState::Differs(format!("{err}")), false),
            };
            let absent = req.mode == FileMode::Absent && removable;
            let (state_str, state_json, missing) = match &state {
                system::files::FileState::Applied if absent => {
                    ("absent".to_string(), "applied", false)
                }
                system::files::FileState::Applied => (
                    match system::files::permissions_target_absent(&req) {
                        Some(reason) => format!("applied ({reason})"),
                        None => "applied".to_string(),
                    },
                    "applied",
                    false,
                ),
                system::files::FileState::Missing => ("missing".to_string(), "missing", true),
                system::files::FileState::SourceMissing => {
                    ("source missing".to_string(), "source_missing", true)
                }
                system::files::FileState::Differs(reason) if absent => {
                    (format!("would remove ({reason})"), "differs", true)
                }
                system::files::FileState::Differs(reason) => {
                    (format!("differs ({reason})"), "differs", true)
                }
                system::files::FileState::Tracked => ("tracked".to_string(), "tracked", false),
            };
            report.row(
                "dotfiles",
                req.target_raw.clone(),
                match req.mode {
                    system::files::FileMode::Content => "content inline".to_string(),
                    system::files::FileMode::Permissions => {
                        format!("permissions {:04o}", req.permissions.unwrap_or_default())
                    }
                    system::files::FileMode::Absent => "absent".to_string(),
                    system::files::FileMode::Fnox => "fnox".to_string(),
                    _ => format!("{} {}", req.mode.name(), req.source.display_user()),
                },
                state_str,
                missing,
            );
            let mut entry = json!({
                "target": req.target_raw,
                "source": req.mode.has_source()
                    .then(|| req.source.display_user()),
                "mode": req.mode.name(),
                "state": state_json,
            });
            if let system::files::FileState::Differs(reason) = &state {
                entry["reason"] = json!(if absent {
                    format!("{reason}; will be removed")
                } else {
                    reason.clone()
                });
            }
            json_files.push(entry);
        }

        let mut json_edits = vec![];
        for req in system::edits::edits_from_config(config)? {
            let state = match system::edits::check(config, &req) {
                Ok(state) => state,
                Err(err) => system::files::FileState::Differs(format!("{err}")),
            };
            let (state_str, state_json, missing) = match &state {
                system::files::FileState::Applied => ("applied".to_string(), "applied", false),
                system::files::FileState::Missing => ("missing".to_string(), "missing", true),
                system::files::FileState::SourceMissing => {
                    ("source missing".to_string(), "source_missing", true)
                }
                system::files::FileState::Differs(reason) => {
                    (format!("differs ({reason})"), "differs", true)
                }
                system::files::FileState::Tracked => ("tracked".to_string(), "tracked", false),
            };
            report.row(
                "dotfiles",
                req.path_raw.clone(),
                req.describe_op(),
                state_str,
                missing,
            );
            json_edits.push(json!({
                "path": req.path_raw,
                "edit": req.describe_op(),
                "state": state_json,
            }));
        }
        report.json.insert(
            "dotfiles".to_string(),
            json!({ "files": json_files, "edits": json_edits }),
        );
        Ok(())
    }

    fn collect_shell(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let activations = system::shell_activation_from_config(config);
        let mut json_entries = vec![];
        for request in &activations {
            let state = match system::edits::check(config, &request.edit) {
                Ok(state) => state,
                Err(err) => FileState::Differs(format!("{err}")),
            };
            let missing = !matches!(state, FileState::Applied | FileState::Tracked);
            report.row(
                "shell",
                request.target.name(),
                format!(
                    "{} {} {}",
                    request.shell.name(),
                    request.edit.path_raw,
                    request.mode.name()
                ),
                file_state_display(&state),
                missing,
            );
            let mut entry = json!({
                "target": request.target.name(),
                "shell": request.shell.name(),
                "path": request.edit.path_raw,
                "mode": request.mode.name(),
                "state": file_state_json(&state),
            });
            if let FileState::Differs(reason) = &state {
                entry["reason"] = json!(reason);
            }
            json_entries.push(entry);
        }
        report
            .json
            .insert("mise_shell_activate".to_string(), json!(json_entries));
        Ok(())
    }

    async fn collect_defaults(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        self.collect_login_items(config, report).await?;
        let (host_rows, power_json, expect_json) = macos_host_status(config)?;
        for row in host_rows {
            let part = match row.section {
                "power" => "power",
                _ => "host check",
            };
            let current = if row.current.is_empty() || row.state == "set" || row.state == "ok" {
                row.current
            } else {
                format!("{} (want {})", row.current, row.desired)
            };
            report.row(part, row.key, current, row.state, row.missing);
        }
        report.json.insert("macos_power".to_string(), power_json);
        report.json.insert("macos_expect".to_string(), expect_json);
        let (spotlight_row, spotlight_json) = spotlight_status(config)?;
        if let Some(row) = spotlight_row {
            let current = if row.missing {
                format!("{} (want {})", row.current, row.desired)
            } else {
                row.current
            };
            report.row("spotlight", "indexing", current, row.state, row.missing);
        }
        report
            .json
            .insert("macos_spotlight".to_string(), spotlight_json);
        let defaults = system::defaults_from_config(config);
        if defaults.is_empty() {
            report
                .json
                .insert("macos_defaults".to_string(), json!({ "entries": [] }));
            return Ok(());
        }
        if !system::defaults::is_available() {
            let reason = system::defaults::unavailable_reason();
            for req in &defaults {
                report.row(
                    "defaults",
                    format!("{} {}", req.display_domain(), req.display_key()),
                    "",
                    format!("skipped ({reason})"),
                    false,
                );
            }
            report.json.insert(
                "macos_defaults".to_string(),
                unavailable_defaults_json(&defaults, &reason),
            );
            return Ok(());
        }

        let mut json_entries = vec![];
        for s in system::defaults::status(&defaults).await? {
            let (current, state, missing) = match &s.state {
                DefaultsState::Set => (s.request.value.to_string(), "set", false),
                DefaultsState::Differs { current } => (current.clone(), "differs", true),
                DefaultsState::Unset => ("".to_string(), "unset", true),
            };
            report.row(
                "defaults",
                format!("{} {}", s.request.display_domain(), s.request.display_key()),
                current.clone(),
                state,
                missing,
            );
            json_entries.push(json!({
                "domain": s.request.domain,
                "host": s.request.host,
                "scope": s.request.scope,
                "path": s.request.path,
                "key": s.request.key,
                "value": s.request.value.to_json(),
                "current": current,
                "state": state,
            }));
        }
        report.json.insert(
            "macos_defaults".to_string(),
            json!({ "available": true, "entries": json_entries }),
        );
        Ok(())
    }

    async fn collect_login_items(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        use crate::system::login_items;
        let request = system::login_items_from_config(config);
        if request.is_empty() {
            report
                .json
                .insert("macos_login_items".to_string(), json!({ "entries": [] }));
            return Ok(());
        }
        if !login_items::is_available() {
            let reason = login_items::unavailable_reason();
            for app in &request.apps {
                report.row(
                    "login items",
                    app.display().to_string(),
                    "",
                    format!("skipped ({reason})"),
                    false,
                );
            }
            report.json.insert(
                "macos_login_items".to_string(),
                json!({ "available": false, "reason": reason }),
            );
            return Ok(());
        }
        let mut json_entries = vec![];
        for s in login_items::status(&request).await? {
            let path = s.path.display().to_string();
            report.row(
                "login items",
                path.clone(),
                "",
                s.state.as_str(),
                s.state.needs_apply(),
            );
            json_entries.push(json!({ "path": path, "state": s.state.as_str() }));
        }
        report.json.insert(
            "macos_login_items".to_string(),
            json!({ "available": true, "exclusive": request.exclusive, "entries": json_entries }),
        );
        Ok(())
    }

    async fn collect_launchd(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let agents = system::launchd_from_config(config);
        if agents.is_empty() {
            report
                .json
                .insert("launchd".to_string(), json!({ "agents": [] }));
            return Ok(());
        }
        if !system::launchd::is_available() {
            let reason = system::launchd::unavailable_reason();
            for req in &agents {
                report.row(
                    "launchd",
                    req.name.clone(),
                    req.label.clone(),
                    format!("skipped ({reason})"),
                    false,
                );
            }
            report.json.insert(
                "launchd".to_string(),
                json!({
                    "available": false,
                    "reason": reason,
                    "agents": agents.iter().map(|req| {
                        json!({
                            "name": req.name,
                            "label": req.label,
                            "state": "skipped",
                        })
                    }).collect::<Vec<_>>(),
                }),
            );
            return Ok(());
        }

        let mut json_entries = vec![];
        for s in system::launchd::status(&agents).await? {
            let (state, missing) = match &s.state {
                LaunchdState::Loaded => ("loaded", false),
                LaunchdState::Unloaded => ("unloaded", true),
                LaunchdState::Differs => ("differs", true),
                LaunchdState::Missing => ("missing", true),
            };
            report.row(
                "launchd",
                s.request.name.clone(),
                s.path.display().to_string(),
                state,
                missing,
            );
            json_entries.push(json!({
                "name": s.request.name,
                "label": s.request.label,
                "path": s.path,
                "loaded": s.loaded,
                "state": state,
            }));
        }
        report.json.insert(
            "launchd".to_string(),
            json!({ "available": true, "agents": json_entries }),
        );
        Ok(())
    }

    async fn collect_launchd_daemons(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let daemons = system::launchd_daemons_from_config(config);
        if daemons.is_empty() {
            report
                .json
                .insert("launchd_daemons".to_string(), json!({ "daemons": [] }));
            return Ok(());
        }
        if !system::launchd::is_available() {
            let reason = system::launchd::unavailable_reason();
            for req in &daemons {
                report.row(
                    "launchd-daemon",
                    req.name().to_string(),
                    req.label().to_string(),
                    format!("skipped ({reason})"),
                    false,
                );
            }
            report.json.insert(
                "launchd_daemons".to_string(),
                json!({
                    "available": false,
                    "reason": reason,
                    "daemons": daemons.iter().map(|req| {
                        json!({
                            "name": req.name(),
                            "label": req.label(),
                            "state": "skipped",
                        })
                    }).collect::<Vec<_>>(),
                }),
            );
            return Ok(());
        }
        let mut json_entries = vec![];
        for s in system::launchd_daemons::status(&daemons).await? {
            report.row(
                "launchd-daemon",
                s.request.name().to_string(),
                s.path.display().to_string(),
                s.state.to_string(),
                s.state.is_pending(),
            );
            json_entries.push(launchd_daemon_json(&s));
        }
        report.json.insert(
            "launchd_daemons".to_string(),
            json!({ "available": true, "daemons": json_entries }),
        );
        Ok(())
    }

    async fn collect_systemd(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let units = system::systemd_from_config(config)?;
        if units.is_empty() {
            report
                .json
                .insert("systemd".to_string(), json!({ "units": [] }));
            return Ok(());
        }
        if !system::systemd::is_available() {
            let reason = system::systemd::unavailable_reason();
            let units = system::systemd::resolve_absent(&units);
            for req in &units {
                report.row(
                    "systemd",
                    req.name.clone(),
                    req.unit.clone(),
                    format!("skipped ({reason})"),
                    false,
                );
            }
            report.json.insert(
                "systemd".to_string(),
                json!({
                    "available": false,
                    "reason": reason,
                    "units": units.iter().map(|req| {
                        json!({
                            "name": req.name,
                            "unit": req.unit,
                            "state": "skipped",
                        })
                    }).collect::<Vec<_>>(),
                }),
            );
            return Ok(());
        }

        let mut json_entries = vec![];
        for s in system::systemd::status(&units).await? {
            let desired = s.is_desired();
            let state = s.label();
            let missing = !desired;
            report.row(
                "systemd",
                s.request.name.clone(),
                s.path.display().to_string(),
                state,
                missing,
            );
            json_entries.push(json!({
                "name": s.request.name,
                "unit": s.request.unit,
                "path": s.path,
                "active": s.active,
                "enabled": s.enabled,
                "desired": desired,
                "state": state,
            }));
        }
        report.json.insert(
            "systemd".to_string(),
            json!({ "available": true, "units": json_entries }),
        );
        Ok(())
    }

    fn collect_user(&self, config: &Arc<Config>, report: &mut BootstrapStatusReport) -> Result<()> {
        let Some(req) = system::login_shell_from_config(config) else {
            report.json.insert("login_shell".to_string(), json!(null));
            return Ok(());
        };
        if !system::login_shell::is_available() {
            let reason = system::login_shell::unavailable_reason();
            report.row(
                "user",
                "login_shell",
                "",
                format!("skipped ({reason})"),
                false,
            );
            report.json.insert(
                "login_shell".to_string(),
                json!({
                    "available": false,
                    "reason": reason,
                    "shell": req.shell,
                    "state": "skipped",
                }),
            );
            return Ok(());
        }

        let status = system::login_shell::status(&req)?;
        let (row_state, json_state, missing) = match &status.state {
            LoginShellState::Set => ("set", "set", false),
            LoginShellState::Unresolved => ("not installed", "unresolved", true),
            LoginShellState::Differs { .. } => ("differs", "differs", true),
            LoginShellState::MissingFromShells { .. } => {
                ("missing from /etc/shells", "missing_from_shells", true)
            }
        };
        report.row(
            "user",
            "login_shell",
            status.current.clone(),
            row_state,
            missing,
        );
        report.json.insert(
            "login_shell".to_string(),
            json!({
                "available": true,
                "shell": status.request.shell,
                "resolved": status.resolved,
                "user": status.user,
                "current": status.current,
                "shell_listed": status.shell_listed,
                "state": json_state,
            }),
        );
        Ok(())
    }

    fn collect_account_tools(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let requests = system::account_tools::requests_from_config(config)?;
        if requests.is_empty() {
            return Ok(());
        }
        let statuses = system::account_tools::inspect(&requests);
        for status in &statuses {
            let state = match &status.reason {
                Some(reason) => format!("{} ({reason})", status.state),
                None => status.state.to_string(),
            };
            report.row(
                "account-tool",
                format!("{}: {}", status.account, status.tool),
                status.path.clone().unwrap_or_default(),
                state,
                status.state != system::account_tools::AccountToolState::Installed,
            );
        }
        report
            .json
            .insert("account_tools".to_string(), json!(statuses));
        Ok(())
    }

    async fn collect_tools(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let trs = config.get_tool_request_set().await?;
        let mut json_tools = vec![];
        for ba in &trs.unknown_tools {
            report.row("tools", ba.to_string(), "", "unknown", true);
            json_tools.push(json!({
                "tool": ba.to_string(),
                "requested_version": null,
                "resolved_version": null,
                "state": "unknown",
                "installed": false,
            }));
        }
        for tr in trs.tools.values().flatten() {
            if !tr.is_os_supported() {
                continue;
            }
            let item = tr.to_string();
            let resolved = match tr.resolve(config, &ResolveOptions::default()).await {
                Ok(tv) => tv,
                Err(err) => {
                    let err = format!("{err:#}");
                    report.row(
                        "tools",
                        item.clone(),
                        "",
                        format!("resolve error ({err})"),
                        true,
                    );
                    json_tools.push(json!({
                        "tool": tr.ba().to_string(),
                        "requested_version": tr.version(),
                        "resolved_version": null,
                        "state": "resolve_error",
                        "installed": false,
                        "error": err,
                    }));
                    continue;
                }
            };
            let installed = {
                crate::backend::get(tr.ba())
                    .is_some_and(|backend| backend.is_version_installed(config, &resolved, true))
            };
            let resolved_version = resolved.version;
            let state = if installed { "installed" } else { "missing" };
            report.row(
                "tools",
                item.clone(),
                resolved_version.clone(),
                state,
                !installed,
            );
            json_tools.push(json!({
                "tool": tr.ba().to_string(),
                "requested_version": tr.version(),
                "resolved_version": resolved_version,
                "state": state,
                "installed": installed,
            }));
        }
        report.json.insert("tools".to_string(), json!(json_tools));
        Ok(())
    }
}

pub(super) fn file_state_display(state: &FileState) -> String {
    match state {
        FileState::Applied => "applied".to_string(),
        FileState::Missing => "missing".to_string(),
        FileState::SourceMissing => "source missing".to_string(),
        FileState::Differs(reason) => format!("differs ({reason})"),
        FileState::Tracked => "tracked".to_string(),
    }
}

pub(super) fn file_state_json(state: &FileState) -> &'static str {
    match state {
        FileState::Applied => "applied",
        FileState::Missing => "missing",
        FileState::SourceMissing => "source_missing",
        FileState::Differs(_) => "differs",
        FileState::Tracked => "tracked",
    }
}
