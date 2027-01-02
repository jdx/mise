mod install_trees;
mod path;
mod project;

use crate::plugins::PluginEnum;
use mise_util::redactions::{redact_json, redact_output};
use std::collections::HashSet;
use std::{collections::BTreeMap, sync::Arc};

use crate::backend::backend_type::BackendType;
use crate::build_time::built_info;
use crate::cli::self_update::SelfUpdate;
use crate::cli::version;
use crate::config::{Config, IGNORED_CONFIG_FILES};
use crate::env::PATH_KEY;
use crate::file::{canonicalize_cached, canonicalize_or_self, display_path};
use crate::git::Git;
use crate::plugins::PluginType;
use crate::plugins::core::CORE_PLUGINS;
use crate::registry::REGISTRY;
use crate::shell::ShellType;
use crate::toolset::install_state;
use crate::toolset::{ConfigScope, ToolRequest, ToolVersion, Toolset, ToolsetBuilder};
use crate::ui::{info, style};
use crate::version::VERSION;
use crate::{backend, dirs, duration, env, file, plugins, shims};
use console::{Alignment, pad_str, style};
use heck::ToSnakeCase;
use indexmap::IndexMap;
use indoc::formatdoc;
use itertools::Itertools;
use std::env::split_paths;
use std::path::{Path, PathBuf};
use strum::IntoEnumIterator;

/// Check your mise setup for problems
///
/// Prints mise's version, whether shell activation and shims are set up, its
/// directories, the config files, tools, and environment in use, and its settings,
/// then lists any problems and warnings with a suggested fix. Exits with status 1
/// when it finds a problem. Include this output when you report a bug.
///
/// With the experimental `verify_installs` setting on, it also checks each
/// installed version in the current toolset against the `tree` digest mise.lock
/// records for it, without reinstalling anything. A tool whose files differ is
/// a problem; one whose files differ from a digest from mise-versions that no
/// install has confirmed is only a warning. See
/// https://mise.jdx.dev/dev-tools/verify-tools.html#verifying-installed-tools.
///
/// If the config uses `nix:` tools or a flake, it also shows the folder of mise's
/// Nix store, its free disk space and how many installed tools are in it, and
/// warns if mise cannot use it.
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_alias = "dr",
    verbatim_doc_comment,
    example("mise doctor", help = "Check the setup and list problems"),
    example("mise doctor --json", help = "Print the report as JSON")
)]
pub(crate) struct Doctor {
    #[usage(subcommand)]
    subcommand: Option<Commands>,
    #[usage(skip)]
    errors: Vec<String>,
    #[usage(skip)]
    warnings: Vec<String>,
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,
}

#[derive(Debug, usage_rs::Subcommands)]
pub(crate) enum Commands {
    Path(path::Path),
    Project(project::Project),
}

/// outcome of the `[bootstrap.macos.defaults]` doctor check
enum SystemDefaultsDiagnosis {
    Unavailable {
        requested: usize,
        reason: String,
    },
    Checked {
        requested: usize,
        out_of_sync: usize,
    },
    CheckFailed {
        requested: usize,
        error: String,
    },
}

/// outcome of the `[bootstrap.user].login_shell` doctor check
#[derive(serde::Serialize)]
struct DotfilesDiagnosis {
    /// `history.enabled`: when false, nothing is saved or synced and only
    /// `repo`, `origin`, and `tracked` are reported.
    history_enabled: bool,
    /// The local bare repository that holds the history.
    repo: PathBuf,
    /// The connected setup repository, if any.
    origin: Option<DotfilesOriginDiagnosis>,
    tracked: usize,
    /// Why the tracked entries could not be read, when history is disabled.
    tracking_error: Option<String>,
    watcher: String,
    stale: bool,
    health_age_secs: Option<u64>,
    unavailable: Option<String>,
    last_error: Option<String>,
    degraded: Vec<String>,
    throttled: Vec<crate::system::history::health::ThrottledPath>,
    /// Paths held by a sync conflict, with the reason.
    sync_conflicts: Vec<(String, String)>,
    /// The last sync error, and how long syncs have been failing when that
    /// is longer than a few fetch intervals (a transient error is not).
    sync_error: Option<String>,
    sync_failing_for_secs: Option<u64>,
    /// Failed syncs in a row, since the last success.
    sync_failures: u32,
    /// Why saved versions may not be published.
    publish_refused: Option<String>,
    /// Whether conflict notifications can reach the user.
    notifications: String,
}

#[derive(serde::Serialize)]
struct DotfilesOriginDiagnosis {
    url: String,
    branch: String,
    sync: String,
}

/// The connected setup repository, if any.
fn dotfiles_origin() -> Option<DotfilesOriginDiagnosis> {
    crate::system::history::sync::run::origin()
        .ok()
        .map(|origin| DotfilesOriginDiagnosis {
            url: origin.url,
            branch: origin.branch,
            sync: crate::system::history::sync::SyncMode::current()
                .map(|mode| mode.as_str().to_string())
                .unwrap_or_else(|_| "unknown".to_string()),
        })
}

/// Where the dotfiles history would live with `history.enabled = false`:
/// the store is closed, so nothing about capture or sync health applies.
/// Reads the declared tracking only, never opening or creating the store.
/// Returns `None` when nothing is tracked, no history exists, and no setup
/// repository is connected.
async fn check_disabled_dotfiles() -> Option<DotfilesDiagnosis> {
    let config = Config::get().await.ok()?;
    // a declaration that cannot be read is reported, not taken for none
    let (tracked, tracking_error) =
        match crate::system::history::tracked::TrackedSet::from_config(&config) {
            Ok(set) => (set.entries.len(), None),
            Err(err) => (0, Some(format!("{err:#}"))),
        };
    let repo =
        crate::system::history::store::repo_dir_in(&crate::system::history::store::state_dir());
    let origin = dotfiles_origin();
    if tracked == 0 && tracking_error.is_none() && !repo.is_dir() && origin.is_none() {
        return None;
    }
    Some(DotfilesDiagnosis {
        history_enabled: false,
        repo,
        origin,
        tracked,
        tracking_error,
        watcher: "disabled".to_string(),
        stale: false,
        health_age_secs: None,
        unavailable: None,
        last_error: None,
        degraded: vec![],
        throttled: vec![],
        sync_conflicts: vec![],
        sync_error: None,
        sync_failing_for_secs: None,
        sync_failures: 0,
        publish_refused: None,
        notifications: "disabled".to_string(),
    })
}

/// How long syncs have been failing: since the current run of failures
/// began, or, for a record from before that was kept, since the last
/// success. `None` when nothing is known.
fn sync_failure_duration(
    status: &crate::system::history::sync::run::SyncStatus,
    now: jiff::Timestamp,
) -> Option<u64> {
    let since = status
        .failing_since
        .as_deref()
        .and_then(|at| at.parse::<jiff::Timestamp>().ok())
        .or_else(|| {
            [&status.last_fetch, &status.last_publish]
                .into_iter()
                .flatten()
                .filter_map(|at| at.parse::<jiff::Timestamp>().ok())
                .max()
        })?;
    Some(now.duration_since(since).as_secs().max(0) as u64)
}

enum SystemLoginShellDiagnosis {
    Unavailable {
        reason: String,
        shell: String,
    },
    Checked {
        shell: String,
        current: String,
        out_of_sync: bool,
    },
    CheckFailed {
        shell: String,
        error: String,
    },
}

impl Doctor {
    pub(crate) async fn run(self) -> jdx_err::Result<()> {
        if let Some(cmd) = self.subcommand {
            match cmd {
                Commands::Path(cmd) => cmd.run().await,
                Commands::Project(cmd) => cmd.run(self.json).await,
            }
        } else if self.json {
            self.doctor_json().await
        } else {
            self.doctor().await
        }
    }

    async fn doctor_json(mut self) -> crate::Result<()> {
        let mut data: BTreeMap<String, _> = BTreeMap::new();
        data.insert(
            "version".into(),
            serde_json::Value::String(VERSION.to_string()),
        );
        data.insert("activated".into(), env::is_activated().into());
        data.insert("shims_on_path".into(), shims_on_path().into());
        data.insert(
            "self_update_available".into(),
            SelfUpdate::is_available().into(),
        );
        data.insert(
            "build_info".into(),
            build_info()
                .into_iter()
                .map(|(k, v)| (k.to_snake_case(), v))
                .collect(),
        );

        let shell = shell();
        let mut shell_lines = shell.lines();
        let mut shell = serde_json::Map::new();
        if let Some(name) = shell_lines.next() {
            shell.insert("name".into(), name.into());
        }
        if let Some(version) = shell_lines.next() {
            shell.insert("version".into(), version.into());
        }
        data.insert("shell".into(), shell.into());
        data.insert(
            "dirs".into(),
            mise_dirs()
                .into_iter()
                .map(|(k, p)| (k, p.to_string_lossy().to_string()))
                .collect(),
        );
        let mut aqua = serde_json::Map::new();
        let aqua_registry_metadata =
            crate::aqua::standard_registry::AQUA_STANDARD_REGISTRY_METADATA;
        aqua.insert(
            "baked_in_registry_repository".into(),
            aqua_registry_metadata.repository.into(),
        );
        aqua.insert(
            "baked_in_registry_tag".into(),
            aqua_registry_metadata.tag.into(),
        );
        aqua.insert(
            "baked_in_registry_tools".into(),
            aqua_registry_count().into(),
        );
        data.insert("aqua".into(), aqua.into());
        data.insert("env_vars".into(), mise_env_vars().into_iter().collect());
        match cmd!(&*env::MISE_BIN, "settings", "-J").read() {
            Ok(settings) => {
                data.insert("settings".into(), serde_json::from_str(&settings)?);
            }
            Err(err) => self.errors.push(format!("failed to load settings: {err}")),
        }

        // A config or toolset that fails to load is a diagnosis to report, not a reason
        // to print nothing: skip only the checks that need it.
        let config = match Config::get().await {
            Ok(config) => Some(config),
            Err(err) => {
                self.errors.push(format!("failed to load config: {err:#}"));
                None
            }
        };
        let mut ts = None;
        if let Some(config) = &config {
            self.warnings
                .extend(crate::secrets::doctor_warnings(config).await);
            #[cfg(nix_store)]
            self.analyze_flake_sandbox(config);
            match config.get_toolset().await {
                Ok(toolset) => ts = Some(toolset),
                Err(err) => self.errors.push(format!("failed to load toolset: {err:#}")),
            }
        }
        let mut desired_shims = None;
        if let (Some(config), Some(ts)) = (&config, ts) {
            desired_shims = Some(self.analyze_shims(config, ts).await);
        }
        #[cfg(windows)]
        self.analyze_native_shim_template();
        self.analyze_plugins();
        if let Some(config) = &config {
            self.analyze_env_modules(config);
            self.analyze_package_json_files(config);
            self.analyze_completions(config);
            self.analyze_plugin_drift(config);
        }
        self.analyze_backend_mismatches().await;
        if let Some(ts) = ts {
            self.analyze_system_deps(ts).await;
            self.analyze_deprecated_tools(ts);
        }
        self.analyze_new_version().await;
        self.analyze_tool_updates().await;
        #[cfg(all(windows, feature = "self_update"))]
        self.analyze_self_update_leftovers();
        if let (Some(config), Some(ts), Some(desired_shims)) = (&config, ts, &desired_shims) {
            self.check_path_ordering(ts, config).await;
            self.check_shim_shadowing(desired_shims).await;
        }
        if let Some(ts) = ts {
            match self.paths(ts).await {
                Ok(paths) => {
                    data.insert(
                        "paths".into(),
                        paths
                            .into_iter()
                            .map(|p| p.to_string_lossy().to_string())
                            .collect(),
                    );
                }
                Err(err) => self.errors.push(format!("failed to load paths: {err:#}")),
            }
        }
        if let Some(config) = &config {
            data.insert(
                "config_files".into(),
                config
                    .config_files
                    .keys()
                    .map(|p| p.to_string_lossy().to_string())
                    .collect(),
            );
            match config.env_results().await {
                Ok(env_results) => {
                    data.insert(
                        "env_files".into(),
                        env_results
                            .env_files
                            .iter()
                            .map(|f| f.to_string_lossy().to_string())
                            .collect(),
                    );
                }
                Err(err) => self.errors.push(format!("failed to load env: {err:#}")),
            }
        }
        data.insert(
            "ignored_config_files".into(),
            IGNORED_CONFIG_FILES
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect(),
        );
        data.insert("plugins".into(), render_plugins_json());

        if let (Some(config), Some(ts)) = (&config, ts) {
            let tools = ts.list_versions_by_plugin().into_iter().map(|(f, tvl)| {
                let versions: serde_json::Value = tvl
                    .os_supported_versions()
                    .map(|tv: &ToolVersion| {
                        let mut tool = serde_json::Map::new();
                        match f.is_version_installed(config, tv, true) {
                            true if install_is_empty(tv) => {
                                tool.insert("version".into(), tv.version.to_string().into());
                                tool.insert("empty".into(), true.into());
                                self.errors.push(empty_install_error(tv));
                            }
                            true => {
                                tool.insert("version".into(), tv.version.to_string().into());
                            }
                            false => {
                                tool.insert("version".into(), tv.version.to_string().into());
                                tool.insert("missing".into(), true.into());
                                if tv.request.options().lazy == Some(true) {
                                    tool.insert("lazy".into(), true.into());
                                    self.errors.extend(lazy_config_error(tv));
                                } else {
                                    self.errors.push(format!(
                                        "tool {tv} is not installed, install with `mise install`"
                                    ));
                                }
                            }
                        }
                        serde_json::Value::from(tool)
                    })
                    .collect();
                (f.ba().to_string(), versions)
            });
            data.insert("toolset".into(), tools.collect());
            #[cfg(nix_store)]
            {
                let stores = self.nix_stores(config, ts);
                if !stores.is_empty() {
                    data.insert("nix_store".into(), serde_json::to_value(stores)?);
                }
            }
            match install_trees::check(config, ts) {
                Ok(Some(checked)) => {
                    self.note_install_trees(&checked);
                    data.insert(
                        "install_trees".into(),
                        checked.iter().map(|c| c.json()).collect(),
                    );
                }
                Ok(None) => {}
                Err(err) => self.errors.push(format!("{err:#}")),
            }
        }

        if let Some(config) = &config {
            if let Some(system_packages) = self.system_packages_json(config).await {
                data.insert("system_packages".into(), system_packages);
            }

            if let Some(system_defaults) = self.system_defaults_json(config).await {
                data.insert("system_defaults".into(), system_defaults);
            }
        }
        if let Some(dotfiles) = self.dotfiles_json().await {
            data.insert("dotfiles".into(), dotfiles);
        }

        if let Some(config) = &config
            && let Some(system_login_shell) = self.system_login_shell_json(config).await
        {
            data.insert("system_login_shell".into(), system_login_shell);
        }

        if !self.errors.is_empty() {
            data.insert("errors".into(), self.errors.clone().into_iter().collect());
        }
        if !self.warnings.is_empty() {
            data.insert(
                "warnings".into(),
                self.warnings.clone().into_iter().collect(),
            );
        }

        // Printed to stdout, outside the logger, and meant to be shared.
        let data: BTreeMap<String, serde_json::Value> = data
            .into_iter()
            // The top-level keys are mise's own names, and scripts look them up.
            .map(|(k, v)| (k, redact_json(v)))
            .collect();
        let out = serde_json::to_string_pretty(&data)?;
        let written = miseprint!("{out}\n");

        // Diagnosed problems decide the exit status even when the reader has gone away.
        if !self.errors.is_empty() {
            return Err(crate::request_exit(1));
        }
        Ok(written?)
    }

    async fn doctor(mut self) -> jdx_err::Result<()> {
        mise_util::output::ignore_closed();
        info::inline_section("version", &*VERSION)?;
        #[cfg(unix)]
        info::inline_section("activated", yn(env::is_activated()))?;
        info::inline_section("shims_on_path", yn(shims_on_path()))?;
        info::inline_section("self_update_available", yn(SelfUpdate::is_available()))?;
        if !SelfUpdate::is_available()
            && let Some(instructions) = crate::cli::self_update::upgrade_instructions_text()
        {
            info::section("self_update_instructions", instructions)?;
        }
        // Warn about shims+activate conflict, but not when not_found_auto_install is enabled
        // since that intentionally preserves shims for auto-install functionality
        let build_info = build_info()
            .into_iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .join("\n");
        info::section("build_info", build_info)?;
        info::section("shell", shell())?;
        info::section("aqua", aqua_registry_count_str())?;

        let mise_dirs = mise_dirs()
            .into_iter()
            .map(|(k, p)| format!("{k}: {}", display_path(p)))
            .join("\n");
        info::section("dirs", mise_dirs)?;

        match Config::get().await {
            Ok(config) => self.analyze_config(&config).await?,
            Err(err) => self.errors.push(format!("failed to load config: {err:#}")),
        }

        self.analyze_plugins();
        self.analyze_backend_mismatches().await;
        if let Ok(config) = Config::get().await {
            self.analyze_plugin_drift(&config);
            if let Ok(ts) = config.get_toolset().await {
                self.analyze_system_deps(ts).await;
                self.analyze_deprecated_tools(ts);
            }
        }

        let env_vars = mise_env_vars()
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .join("\n");
        if env_vars.is_empty() {
            info::section("env_vars", "(none)")?;
        } else {
            info::section("env_vars", env_vars)?;
        }
        self.analyze_settings()?;

        self.analyze_new_version().await;
        self.analyze_tool_updates().await;
        #[cfg(all(windows, feature = "self_update"))]
        self.analyze_self_update_leftovers();

        miseprintln!();

        if !self.warnings.is_empty() {
            let warnings_plural = if self.warnings.len() == 1 { "" } else { "s" };
            let warning_summary =
                format!("{} warning{warnings_plural} found:", self.warnings.len());
            miseprintln!("{}\n", style(warning_summary).yellow().bold());
            for (i, check) in self.warnings.iter().enumerate() {
                let num = style::nyellow(format!("{}.", i + 1));
                let check = redact_output(check);
                miseprintln!("{num} {}\n", info::indent_by(check, "   ").trim_start());
            }
        }

        if self.errors.is_empty() {
            miseprintln!("No problems found");
        } else {
            let errors_plural = if self.errors.len() == 1 { "" } else { "s" };
            let error_summary = format!("{} problem{errors_plural} found:", self.errors.len());
            miseprintln!("{}\n", style(error_summary).red().bold());
            for (i, check) in self.errors.iter().enumerate() {
                let num = style::nred(format!("{}.", i + 1));
                let check = redact_output(check);
                miseprintln!("{num} {}\n", info::indent_by(check, "   ").trim_start());
            }
            return Err(crate::request_exit(1));
        }

        Ok(())
    }

    /// Warn about missing required system prerequisites declared by the
    /// plugins backing the current toolset (php needs bison, etc.). Optional
    /// deps and tools whose plugin isn't installed are silently skipped.
    async fn analyze_system_deps(&mut self, ts: &Toolset) {
        let mut seen = std::collections::HashSet::new();
        for (ba, tvl) in &ts.versions {
            // Skip tools not supported on this OS, matching bootstrap's
            // collect_plugin_deps — otherwise we'd warn about prerequisites for
            // a tool that will never install on this platform.
            if !tvl.requests.iter().any(|tr| tr.is_os_supported()) {
                continue;
            }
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
                if status.satisfied || status.dep.optional.is_some() {
                    continue;
                }
                let msg = match (&status.found, &status.reason) {
                    (Some(found), _) => format!(
                        "{} requires system dependency {} (found {found})",
                        ba.tool_name,
                        status.dep.label()
                    ),
                    (None, Some(reason)) => format!(
                        "{} requires system dependency {} ({reason})",
                        ba.tool_name,
                        status.dep.label()
                    ),
                    (None, None) => format!(
                        "{} requires system dependency {}",
                        ba.tool_name,
                        status.dep.label()
                    ),
                };
                self.warnings.push(msg);
            }
        }
    }

    /// Installing a tool the registry marks `deprecated` warns once, and a tool nobody maintains
    /// has no new release to install, so whoever already has it would never be told.
    fn analyze_deprecated_tools(&mut self, ts: &Toolset) {
        self.warnings.extend(
            ts.versions
                .keys()
                .filter_map(|ba| ba.registry_deprecation())
                .unique()
                .map(|(short, reason)| format!("{short} is deprecated: {reason}")),
        );
    }

    /// Both outputs render `self.warnings`, so a check only one path runs is a hole in the other.
    ///
    /// The stderr notice is presentation rather than diagnosis, and `-J` is asked for by something
    /// reading the JSON: it gets the warning below instead of a message aimed at a person.
    async fn analyze_new_version(&mut self) {
        if crate::config::Settings::try_get().is_ok_and(|settings| settings.disable_update_warning)
        {
            return;
        }
        if let Some(latest) = version::check_for_new_version(duration::HOURLY).await {
            if !self.json {
                version::show_latest().await;
            }
            self.warnings.push(format!(
                "new mise version {latest} available, currently on {}",
                *crate::version::V
            ));
        }
    }

    /// Windows `self-update` moves the running mise.exe aside and spawns a copy of it to do the
    /// deleting; when that copy fails to remove itself both stay in `TEMP`, a full mise.exe each.
    /// Only another `self-update` collects them, so without this nothing says they are there: they
    /// sit outside the cache, and their generated names mean nothing to anyone reading a directory
    /// listing. Reported rather than deleted — `doctor` is not a command that should remove files.
    #[cfg(all(windows, feature = "self_update"))]
    fn analyze_self_update_leftovers(&mut self) {
        let orphans = crate::cli::self_update::helper_orphans();
        if orphans.is_empty() {
            return;
        }
        let total: u64 = orphans.iter().map(|(_, size)| size).sum();
        let plural = if orphans.len() == 1 { "y" } else { "ies" };
        self.warnings.push(format!(
            "{} stale cop{plural} of mise ({}) left by self-update in {}\n`mise self-update` removes them",
            orphans.len(),
            bytesize::ByteSize::b(total).display().iec(),
            display_path(std::env::temp_dir()),
        ));
    }

    /// A failed `auto_update` only warns on the launch that tried it, so the
    /// last failure is kept for here.
    async fn analyze_tool_updates(&mut self) {
        let Ok(config) = Config::get().await else {
            return;
        };
        let Ok(global) = ToolsetBuilder::new()
            .with_scope(ConfigScope::GlobalOnly)
            .without_runtime_env()
            .build_unresolved(&config)
        else {
            return;
        };
        for failure in crate::tool_update::failures(&global) {
            self.warnings.push(format!(
                "the last auto_update of {} failed: {}",
                failure.tool, failure.error,
            ));
        }
    }

    fn analyze_settings(&mut self) -> jdx_err::Result<()> {
        match cmd!(&*env::MISE_BIN, "settings").read() {
            Ok(settings) => {
                info::section("settings", settings)?;
            }
            Err(err) => self.errors.push(format!("failed to load settings: {err}")),
        }
        Ok(())
    }
    async fn analyze_config(&mut self, config: &Arc<Config>) -> jdx_err::Result<()> {
        info::section("config_files", render_config_files(config))?;
        info::section("env_files", render_env_files(config).await?)?;
        if IGNORED_CONFIG_FILES.is_empty() {
            miseprintln!();
            info::inline_section("ignored_config_files", "(none)")?;
        } else {
            info::section(
                "ignored_config_files",
                IGNORED_CONFIG_FILES.iter().map(display_path).join("\n"),
            )?;
        }
        info::section("backends", render_backends())?;
        info::section("plugins", render_plugins())?;
        self.warnings
            .extend(crate::secrets::doctor_warnings(config).await);
        #[cfg(nix_store)]
        self.analyze_flake_sandbox(config);

        for backend in backend::list() {
            if let Some(plugin) = backend.plugin()
                && !plugin.is_installed()
            {
                self.errors
                    .push(format!("plugin {} is not installed", plugin.name()));
                continue;
            }
        }
        self.analyze_env_modules(config);
        self.analyze_package_json_files(config);
        self.analyze_completions(config);

        if !env::is_activated() && !shims_on_path() {
            let shims = style::ncyan(display_path(dirs::shims()));
            let url = style::nunderline("https://mise.jdx.dev/diagnose.html#activation");
            if cfg!(windows) {
                self.errors.push(formatdoc!(
                    r#"mise shims are not on PATH
                    Add this directory to PATH: {shims}
                    Check shell setup at {url}"#
                ));
            } else {
                let cmd = style::nyellow("mise help activate");
                self.errors.push(formatdoc!(
                    r#"mise is not activated, run {cmd} or
                        read documentation at {url} for activation instructions.
                        Alternatively, add the shims directory {shims} to PATH.
                        Using the shims directory is preferred for non-interactive setups."#
                ));
            }
        }

        match ToolsetBuilder::new().build(config).await {
            Ok(ts) => {
                let desired_shims = self.analyze_shims(config, &ts).await;
                #[cfg(windows)]
                self.analyze_native_shim_template();
                self.analyze_toolset(&ts).await?;
                #[cfg(nix_store)]
                {
                    let stores = self.nix_stores(config, &ts);
                    if !stores.is_empty() {
                        info::section("nix_store", stores.iter().map(|s| s.line()).join("\n"))?;
                    }
                }
                self.analyze_install_trees(config, &ts)?;
                self.analyze_paths(&ts).await?;
                self.check_path_ordering(&ts, config).await;
                self.check_shim_shadowing(&desired_shims).await;
            }
            Err(err) => self.errors.push(format!("failed to load toolset: {err:#}")),
        }

        self.analyze_system_packages(config).await?;
        self.analyze_system_defaults(config).await?;
        self.analyze_dotfiles().await?;
        self.analyze_system_login_shell(config).await?;

        Ok(())
    }

    /// Whether the flake shell that this environment includes can run here. That doesn't depend on
    /// the tools, which can fail to load.
    #[cfg(nix_store)]
    fn analyze_flake_sandbox(&mut self, config: &Config) {
        if crate::flake::selection(config).is_some() {
            self.warnings.extend(backend::nix_flake::sandbox_problem());
        }
    }

    /// The folders of mise's Nix store, if this config uses any. Only reads the disk.
    #[cfg(nix_store)]
    fn nix_stores(
        &mut self,
        config: &Arc<Config>,
        ts: &Toolset,
    ) -> Vec<backend::nix_store_report::StoreReport> {
        let uses = backend::nix_store_report::Uses {
            tools: ts
                .versions
                .iter()
                .filter(|(_, versions)| versions.os_supported_requests().next().is_some())
                .any(|(ba, _)| ba.backend_type() == BackendType::Nix),
            flakes: crate::flake::wanted(config)
                || config
                    .config_files
                    .values()
                    .any(|cf| cf.packages().keys().any(|key| key.starts_with("nix:"))),
        };
        if !uses.tools && !uses.flakes {
            return Vec::new();
        }
        let stores = backend::nix_store_report::report(uses);
        self.warnings
            .extend(stores.iter().filter_map(|store| store.warning()));
        stores
    }

    /// A malformed `package.json` that mise reads as a version file is skipped without a message
    /// at runtime, so say so here.
    /// Activation leaves out `[completions]` in a shell that did not ask for completions. It says
    /// nothing about it itself, since that would repeat for every shell.
    fn analyze_completions(&mut self, config: &Config) {
        let shell = match *env::MISE_SHELL {
            Some(ShellType::Bash) => "bash",
            Some(ShellType::Zsh) => "zsh",
            Some(ShellType::Fish) => "fish",
            // PowerShell registers them on the first Tab, so before that they only look missing.
            _ => return,
        };
        if !env::is_activated() || *env::AI_AGENT || crate::hook_env::PREV_SESSION.completions {
            return;
        }
        if let Some(source) = crate::tool_completions::declared_in(config, shell) {
            self.warnings.push(format!(
                "activation did not register the [completions] in {}. It does so only in an interactive shell, with `mise activate --completions` or `mise settings activate_completions=true`; restart the shell after turning them on. Completions installed with `mise completion --install` work without it",
                display_path(&source)
            ));
        }
    }

    fn analyze_package_json_files(&mut self, config: &Arc<Config>) {
        for path in config.config_files.keys() {
            if !crate::config::config_file::idiomatic_version::package_json::is_package_json(path) {
                continue;
            }
            if let Some(problem) =
                crate::config::config_file::idiomatic_version::package_json::problem(path)
            {
                self.warnings.push(format!(
                    "{} is not valid, so mise ignores the versions it declares: {problem}",
                    display_path(path)
                ));
            }
        }
    }

    /// same diagnostics as [`Self::analyze_system_packages`] for `doctor -J`
    async fn system_packages_json(&mut self, config: &Arc<Config>) -> Option<serde_json::Value> {
        let mgrs = match crate::system::packages_from_config(config) {
            Ok(mgrs) => mgrs,
            Err(err) => {
                self.errors.push(format!("{err:#}"));
                return None;
            }
        };
        if mgrs.is_empty() {
            return None;
        }
        let mut map = serde_json::Map::new();
        let mut total_missing = 0;
        for mp in mgrs {
            let name = mp.manager.name();
            let reason = if mp.disabled {
                Some("excluded by the system_packages.managers setting".to_string())
            } else {
                mp.manager.unavailable_reason_async().await
            };
            if let Some(reason) = reason {
                map.insert(
                    name.into(),
                    serde_json::json!({
                        "available": false,
                        "reason": reason,
                        "requested": mp.requests.len(),
                    }),
                );
                continue;
            }
            match mp
                .manager
                .installed_with_options(&mp.requests, &mp.options)
                .await
            {
                Ok(statuses) => {
                    let missing = statuses
                        .iter()
                        .filter(|s| {
                            s.request.desired
                                == crate::system::packages::PackageDesiredState::Present
                                && !s.state.is_installed()
                                && !s.state.is_unavailable()
                                && !s.state.is_unresolved()
                        })
                        .count();
                    for s in &statuses {
                        if let Some(reason) = s.state.unresolved_reason() {
                            self.warnings.push(format!(
                                "could not resolve {name} system package {}: {reason}",
                                s.request
                            ));
                        }
                    }
                    total_missing += missing;
                    map.insert(
                        name.into(),
                        serde_json::json!({
                            "available": true,
                            "requested": statuses.len(),
                            "missing": missing,
                        }),
                    );
                }
                Err(err) => self
                    .warnings
                    .push(format!("failed to check {name} system packages: {err}")),
            }
        }
        if total_missing > 0 {
            self.warnings.push(format!(
                "{total_missing} system package(s) are missing, install them with `mise bootstrap packages apply`"
            ));
        }
        Some(map.into())
    }

    /// Shared `[bootstrap.macos.defaults]` check for the text and JSON doctor paths.
    /// Pushes the relevant warnings; returns None when nothing is configured.
    async fn check_system_defaults(
        &mut self,
        config: &Arc<Config>,
    ) -> Option<SystemDefaultsDiagnosis> {
        self.check_macos_host(config);
        let defaults = crate::system::defaults_from_config(config);
        if defaults.is_empty() {
            return None;
        }
        let requested = defaults.len();
        if !crate::system::defaults::is_available() {
            return Some(SystemDefaultsDiagnosis::Unavailable {
                requested,
                reason: crate::system::defaults::unavailable_reason(),
            });
        }
        match crate::system::defaults::status(&defaults).await {
            Ok(statuses) => {
                let out_of_sync = statuses
                    .iter()
                    .filter(|s| s.state != crate::system::defaults::DefaultsState::Set)
                    .count();
                if out_of_sync > 0 {
                    self.warnings.push(format!(
                        "{out_of_sync} macOS default(s) are out of sync, apply them with `mise bootstrap macos defaults apply`"
                    ));
                }
                Some(SystemDefaultsDiagnosis::Checked {
                    requested,
                    out_of_sync,
                })
            }
            Err(err) => {
                self.warnings
                    .push(format!("failed to check macOS defaults: {err}"));
                Some(SystemDefaultsDiagnosis::CheckFailed {
                    requested,
                    error: err.to_string(),
                })
            }
        }
    }

    /// Warn about `[bootstrap.settings.macos.power]` drift and failed
    /// `[bootstrap.settings.macos.expect]` checks.
    fn check_macos_host(&mut self, config: &Arc<Config>) {
        use crate::system::{expect, power};
        if power::is_available() {
            match power::requests_from_config(config).and_then(|s| power::status(&s)) {
                Ok(statuses) => {
                    let differs = statuses
                        .iter()
                        .filter(|status| status.needs_apply())
                        .count();
                    if differs > 0 {
                        self.warnings.push(format!(
                            "{differs} macOS power setting(s) are out of sync, apply them with `mise bootstrap macos defaults apply`"
                        ));
                    }
                }
                Err(err) => self
                    .warnings
                    .push(format!("failed to check macOS power settings: {err}")),
            }
        }
        let checks = match expect::from_config(config) {
            Ok(checks) => checks,
            Err(err) => {
                self.warnings
                    .push(format!("failed to read macOS host checks: {err}"));
                return;
            }
        };
        if expect::is_available() && !checks.is_empty() {
            match expect::status(&checks) {
                Ok(statuses) => {
                    for status in statuses.iter().filter(|status| !status.ok) {
                        self.warnings.push(format!(
                            "macOS host check {} failed: expected {}, found {}; fix by hand: {}",
                            status.name, status.expected, status.current, status.fix
                        ));
                    }
                }
                Err(err) => self
                    .warnings
                    .push(format!("failed to run macOS host checks: {err}")),
            }
        }
    }

    /// same diagnostics as [`Self::analyze_system_defaults`] for `doctor -J`
    async fn system_defaults_json(&mut self, config: &Arc<Config>) -> Option<serde_json::Value> {
        let json = match self.check_system_defaults(config).await? {
            SystemDefaultsDiagnosis::Unavailable { requested, reason } => serde_json::json!({
                "available": false,
                "reason": reason,
                "requested": requested,
            }),
            SystemDefaultsDiagnosis::Checked {
                requested,
                out_of_sync,
            } => serde_json::json!({
                "available": true,
                "requested": requested,
                "out_of_sync": out_of_sync,
            }),
            SystemDefaultsDiagnosis::CheckFailed { requested, error } => serde_json::json!({
                "available": true,
                "requested": requested,
                "error": error,
            }),
        };
        Some(json)
    }

    async fn analyze_system_defaults(&mut self, config: &Arc<Config>) -> jdx_err::Result<()> {
        let Some(diagnosis) = self.check_system_defaults(config).await else {
            return Ok(());
        };
        let line = match diagnosis {
            SystemDefaultsDiagnosis::Unavailable { requested, reason } => {
                format!("unavailable ({reason}), {requested} entry(ies) skipped")
            }
            SystemDefaultsDiagnosis::Checked {
                requested,
                out_of_sync,
            } => format!("{requested} requested, {out_of_sync} out of sync"),
            SystemDefaultsDiagnosis::CheckFailed { requested, error } => {
                format!("{requested} requested, check failed: {error}")
            }
        };
        info::section("system_defaults", line)?;
        Ok(())
    }

    /// Dotfiles history health: the watcher, capture failures, and throttled
    /// files, from the health the watcher persists and the store itself.
    /// Inspects only: never syncs, applies, or prompts. Returns `None` when
    /// nothing is tracked and no watcher is declared.
    async fn check_dotfiles(&mut self) -> Option<DotfilesDiagnosis> {
        use crate::system::history::health;
        use crate::system::history::tracked::TrackedSet;
        if !crate::config::Settings::get().history.enabled {
            return check_disabled_dotfiles().await;
        }
        let tracked = TrackedSet::effective().await.ok()?;
        let watcher = crate::cli::dotfiles::capture_health::watcher().await.ok()?;
        let tracks = tracked.entries.len();
        if tracks == 0 && watcher == crate::cli::dotfiles::capture_health::Watcher::NotDeclared {
            return None;
        }
        let state_dir = crate::system::history::store::state_dir();
        let unavailable = crate::system::history::checkpoint::Store::open()
            .map(|store| store.unavailable().map(str::to_string))
            .unwrap_or_else(|err| Some(format!("{err:#}")));
        let health = health::read(&state_dir);
        let running = watcher == crate::cli::dotfiles::capture_health::Watcher::Running;
        let age = health.as_ref().and_then(health::age_secs);
        let reconcile = crate::duration::parse_duration(
            &crate::config::Settings::get().history.watch.reconcile,
        )
        .map(|d| d.as_secs())
        .unwrap_or(600);
        let stale = running && age.is_some_and(|age| reconcile > 0 && age > reconcile * 2);
        let mut diagnosis = DotfilesDiagnosis {
            history_enabled: true,
            repo: crate::system::history::store::repo_dir_in(&state_dir),
            origin: dotfiles_origin(),
            tracked: tracks,
            tracking_error: None,
            watcher: watcher.as_str().to_string(),
            stale,
            health_age_secs: age,
            unavailable: unavailable.clone(),
            last_error: None,
            degraded: vec![],
            throttled: vec![],
            sync_conflicts: vec![],
            sync_error: None,
            sync_failing_for_secs: None,
            sync_failures: 0,
            publish_refused: None,
            notifications: crate::system::history::notify::summary(),
        };
        if let Some(reason) = unavailable {
            self.errors.push(format!(
                "dotfiles: checkpoints cannot be saved ({reason}).\n     Edits are not being protected.\n     Inspect with: mise dot status"
            ));
        }
        match watcher {
            crate::cli::dotfiles::capture_health::Watcher::DeclaredNotRunning => {
                self.warnings.push(
                    "dotfiles: the history watcher is declared but not running.\n     Edits are not saved automatically until it runs; explicit saves still work.\n     Run: mise bootstrap services apply"
                        .to_string(),
                );
            }
            crate::cli::dotfiles::capture_health::Watcher::ServiceNotWatching => {
                self.warnings.push(
                    "dotfiles: the history service is running but is not watching this store.\n     Its process predates this mise version, or uses a different MISE_STATE_DIR; edits are not saved automatically until it is restarted.\n     Run: mise bootstrap services apply"
                        .to_string(),
                );
            }
            _ => {}
        }
        if let Some(health) = &health {
            let w = &health.watcher;
            // a running watcher starts from its predecessor's record, so an
            // error dated before this run is not its failure
            let error = if running {
                health.failing_capture()
            } else {
                w.last_error.as_deref()
            };
            if let Some(error) = error
                && w.consecutive_failures > 0
            {
                diagnosis.last_error = Some(error.to_string());
                if running {
                    let recovery = if health::is_stale_watcher_schema_error(error) {
                        format!("\n     {}.", health::STALE_WATCHER_SCHEMA_ADVICE)
                    } else {
                        String::new()
                    };
                    self.errors.push(format!(
                    "dotfiles: the watcher could not save a checkpoint ({error}; {} consecutive failure(s), last at {}).\n     Edits since then are not protected.{recovery}\n     Inspect with: mise dot status",
                    w.consecutive_failures,
                    w.last_error_at.as_deref().unwrap_or("unknown")
                ));
                } else {
                    self.warnings.push(format!(
                        "dotfiles: the stopped watcher's last capture failed ({error}).\n     This is historical health, not a current capture attempt.\n     Check or save with: mise dot save"
                    ));
                }
            }
            if running && w.executable_gone {
                self.warnings.push(format!(
                    "dotfiles: {}.\n     Captures still run, on the old version.",
                    crate::system::history::health::EXECUTABLE_GONE_ADVICE
                ));
            }
            for degraded in w.degraded.iter().filter(|_| running) {
                diagnosis.degraded.push(degraded.clone());
                self.warnings.push(format!(
                    "dotfiles: {degraded}.\n     Changes there are saved by reconciliation only.\n     Inspect with: mise dot status"
                ));
            }
            diagnosis.throttled = health.throttled.clone();
        }
        // the setup repository, read from what the last sync persisted:
        // nothing is fetched, applied, or asked here
        if crate::system::history::sync::run::origin().is_ok() {
            use crate::system::history::sync::{apply, run};
            let status = match run::read_status(&state_dir) {
                Ok(status) => status,
                Err(err) => {
                    let message = format!("dotfiles: {err:#}");
                    diagnosis.sync_error = Some(message.clone());
                    self.errors.push(message);
                    run::SyncStatus::default()
                }
            };
            if let Some(error) = &status.validation_error {
                diagnosis.sync_error = Some(error.clone());
                self.errors.push(format!("dotfiles: incoming setup is invalid: {error}. Correct the setup repository and sync again."));
            }
            if let Some(error) = &status.application_failure {
                diagnosis.sync_error = Some(error.clone());
                self.errors.push(format!("dotfiles: {error}"));
            }
            for (path, reason) in apply::describe_conflicts(&status.conflicts) {
                let advice = apply::resolution_advice(&path, &reason);
                self.warnings.push(format!(
                    "dotfiles: {path} has a sync conflict ({reason}).\n     Sharing is paused for the entire setup; local history and fetching continue.\n     Last successful application: {}.\n     Resolve with: {advice}",
                    status.last_apply.as_deref().unwrap_or("never")
                ));
                diagnosis.sync_conflicts.push((path, reason));
            }
            // unlike a failed sync, a refusal does not pass by itself
            if let Ok(mode) = crate::system::history::sync::SyncMode::current()
                && let Some(refusal) = status.refusal_in(mode)
            {
                diagnosis.publish_refused = Some(refusal.error.clone());
                self.errors.push(format!(
                    "dotfiles: this machine {}.\n     Local checkpoints continue; nothing is published until this is resolved.\n     Inspect with: mise dot status",
                    refusal.error
                ));
            }
            if let Some(error) = &status.last_error {
                diagnosis.sync_error = Some(error.clone());
                diagnosis.sync_failures = status.consecutive_failures;
                let fetch_interval = crate::duration::parse_duration(
                    &crate::config::Settings::get().history.fetch_interval,
                )
                .map(|d| d.as_secs())
                .unwrap_or(900);
                let failing_for = sync_failure_duration(&status, jiff::Timestamp::now());
                // a single failed attempt is transient; a repository that has
                // not answered for a few fetch intervals is a problem
                if failing_for.is_some_and(|secs| secs > fetch_interval.saturating_mul(3)) {
                    diagnosis.sync_failing_for_secs = failing_for;
                    self.warnings.push(format!(
                        "dotfiles: syncing with the setup repository keeps failing ({error}; {} attempt(s)).\n     Local checkpoints continue; nothing is published or pulled until it succeeds.\n     Inspect with: mise dot status",
                        status.consecutive_failures
                    ));
                }
            }
        }
        Some(diagnosis)
    }

    async fn dotfiles_json(&mut self) -> Option<serde_json::Value> {
        let diagnosis = self.check_dotfiles().await?;
        serde_json::to_value(diagnosis).ok()
    }

    async fn analyze_dotfiles(&mut self) -> jdx_err::Result<()> {
        let Some(diagnosis) = self.check_dotfiles().await else {
            return Ok(());
        };
        let entries = format!(
            "{} tracked entr{}",
            diagnosis.tracked,
            if diagnosis.tracked == 1 { "y" } else { "ies" }
        );
        let mut lines = vec![if diagnosis.history_enabled {
            format!("{entries}, watcher {}", diagnosis.watcher)
        } else if let Some(error) = &diagnosis.tracking_error {
            format!(
                "tracked entries could not be read ({error}); history disabled (history.enabled = false): nothing is saved or synced"
            )
        } else {
            format!(
                "{entries}, history disabled (history.enabled = false): nothing is saved or synced"
            )
        }];
        lines.push(format!("repo: {}", display_path(&diagnosis.repo)));
        if let Some(origin) = &diagnosis.origin {
            lines.push(format!(
                "origin: {} (branch {}, sync {})",
                origin.url, origin.branch, origin.sync
            ));
        }
        if !diagnosis.history_enabled {
            info::section("dotfiles", lines.join("\n"))?;
            return Ok(());
        }
        if diagnosis.stale {
            lines.push(format!(
                "health information is stale (last update {} ago); the watcher may be stuck",
                crate::system::history::watch::runtime::humantime(std::time::Duration::from_secs(
                    diagnosis.health_age_secs.unwrap_or(0)
                ))
            ));
        }
        // informational: throttling protects the history, it does not
        // compromise it
        for throttled in &diagnosis.throttled {
            lines.push(format!(
                "{} changes constantly: saved every {} ({} unsaved change(s); last saved {}). Not a failure; `mise dot exclude` if it is a log, cache, or database",
                throttled.path,
                crate::system::history::watch::runtime::humantime(std::time::Duration::from_secs(
                    throttled.interval_secs
                )),
                throttled.pending_changes,
                throttled.last_saved.as_deref().unwrap_or("never")
            ));
        }
        if !diagnosis.sync_conflicts.is_empty() {
            lines.push(format!(
                "{} path(s) held by a sync conflict: {}",
                diagnosis.sync_conflicts.len(),
                diagnosis
                    .sync_conflicts
                    .iter()
                    .map(|(path, _)| path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some(error) = &diagnosis.sync_error {
            match diagnosis.sync_failing_for_secs {
                Some(secs) => lines.push(format!(
                    "sync failing for {} ({} attempt(s)): {error}",
                    crate::system::history::watch::runtime::humantime(
                        std::time::Duration::from_secs(secs)
                    ),
                    diagnosis.sync_failures
                )),
                None if diagnosis.sync_conflicts.is_empty() => {
                    lines.push(format!("last sync error (transient): {error}"))
                }
                None => {}
            }
        }
        if diagnosis.publish_refused.is_some() {
            lines.push("publishing is refused; see the problem below".to_string());
        }
        lines.push(format!("notifications: {}", diagnosis.notifications));
        info::section("dotfiles", lines.join("\n"))?;
        Ok(())
    }

    /// Shared `[bootstrap.user].login_shell` check for the text and JSON doctor paths.
    /// Pushes the relevant warnings; returns None when nothing is configured.
    async fn check_system_login_shell(
        &mut self,
        config: &Arc<Config>,
    ) -> Option<SystemLoginShellDiagnosis> {
        let request = crate::system::login_shell_from_config(config)?;
        if !crate::system::login_shell::is_available() {
            return Some(SystemLoginShellDiagnosis::Unavailable {
                reason: crate::system::login_shell::unavailable_reason(),
                shell: request.shell,
            });
        }
        match crate::system::login_shell::status(&request) {
            Ok(status) => {
                let out_of_sync = status.state != crate::system::login_shell::LoginShellState::Set;
                if out_of_sync {
                    self.warnings.push(
                        "login shell is out of sync, apply it with `mise bootstrap user apply`"
                            .to_string(),
                    );
                }
                Some(SystemLoginShellDiagnosis::Checked {
                    shell: status.request.shell,
                    current: status.current,
                    out_of_sync,
                })
            }
            Err(err) => {
                self.warnings
                    .push(format!("failed to check login shell: {err}"));
                Some(SystemLoginShellDiagnosis::CheckFailed {
                    shell: request.shell,
                    error: err.to_string(),
                })
            }
        }
    }

    /// same diagnostics as [`Self::analyze_system_login_shell`] for `doctor -J`
    async fn system_login_shell_json(&mut self, config: &Arc<Config>) -> Option<serde_json::Value> {
        let json = match self.check_system_login_shell(config).await? {
            SystemLoginShellDiagnosis::Unavailable { reason, shell } => serde_json::json!({
                "available": false,
                "reason": reason,
                "shell": shell,
            }),
            SystemLoginShellDiagnosis::Checked {
                shell,
                current,
                out_of_sync,
            } => serde_json::json!({
                "available": true,
                "shell": shell,
                "current": current,
                "out_of_sync": out_of_sync,
            }),
            SystemLoginShellDiagnosis::CheckFailed { shell, error } => serde_json::json!({
                "available": true,
                "shell": shell,
                "error": error,
            }),
        };
        Some(json)
    }

    async fn analyze_system_login_shell(&mut self, config: &Arc<Config>) -> jdx_err::Result<()> {
        let Some(diagnosis) = self.check_system_login_shell(config).await else {
            return Ok(());
        };
        let line = match diagnosis {
            SystemLoginShellDiagnosis::Unavailable { reason, shell } => {
                format!("{shell}: unavailable ({reason}), skipped")
            }
            SystemLoginShellDiagnosis::Checked {
                shell,
                current,
                out_of_sync,
            } => format!("{shell} requested, current {current}, out_of_sync={out_of_sync}"),
            SystemLoginShellDiagnosis::CheckFailed { shell, error } => {
                format!("{shell} requested, check failed: {error}")
            }
        };
        info::section("system_login_shell", line)?;
        Ok(())
    }

    async fn analyze_system_packages(&mut self, config: &Arc<Config>) -> jdx_err::Result<()> {
        // a contradictory [bootstrap.packages] declaration is exactly the kind
        // of thing doctor exists to report, so it lands in the error list
        // rather than aborting the rest of the diagnostics
        let mgrs = match crate::system::packages_from_config(config) {
            Ok(mgrs) => mgrs,
            Err(err) => {
                self.errors.push(format!("{err:#}"));
                return Ok(());
            }
        };
        if mgrs.is_empty() {
            return Ok(());
        }
        let mut lines = vec![];
        let mut total_missing = 0;
        for mp in mgrs {
            let name = mp.manager.name();
            let reason = if mp.disabled {
                Some("excluded by the system_packages.managers setting".to_string())
            } else {
                mp.manager.unavailable_reason_async().await
            };
            if let Some(reason) = reason {
                lines.push(format!(
                    "{name}: unavailable ({reason}), {} package(s) skipped",
                    mp.requests.len()
                ));
                continue;
            }
            match mp
                .manager
                .installed_with_options(&mp.requests, &mp.options)
                .await
            {
                Ok(statuses) => {
                    let missing = statuses
                        .iter()
                        .filter(|s| {
                            s.request.desired
                                == crate::system::packages::PackageDesiredState::Present
                                && !s.state.is_installed()
                                && !s.state.is_unavailable()
                                && !s.state.is_unresolved()
                        })
                        .count();
                    for s in &statuses {
                        if let Some(reason) = s.state.unresolved_reason() {
                            self.warnings.push(format!(
                                "could not resolve {name} system package {}: {reason}",
                                s.request
                            ));
                        }
                    }
                    lines.push(format!(
                        "{name}: {} requested, {missing} missing",
                        statuses.len()
                    ));
                    total_missing += missing;
                }
                Err(err) => self
                    .warnings
                    .push(format!("failed to check {name} system packages: {err}")),
            }
        }
        if total_missing > 0 {
            self.warnings.push(format!(
                "{total_missing} system package(s) are missing, install them with `mise bootstrap packages apply`"
            ));
        }
        info::section("system_packages", lines.join("\n"))?;
        Ok(())
    }

    async fn analyze_toolset(&mut self, ts: &Toolset) -> jdx_err::Result<()> {
        let config = Config::get().await?;
        let tools = ts
            .list_current_versions()
            .into_iter()
            .map(|(f, tv)| match f.is_version_installed(&config, &tv, true) {
                true if install_is_empty(&tv) => {
                    self.errors.push(empty_install_error(&tv));
                    (tv.to_string(), style::ndim("(empty)"))
                }
                true => (tv.to_string(), style::nstyle("")),
                // lazy tools are installed on first use, so not being installed yet is expected
                false if tv.request.options().lazy == Some(true) => {
                    self.errors.extend(lazy_config_error(&tv));
                    (tv.to_string(), style::ndim("(lazy)"))
                }
                false => {
                    self.errors.push(format!(
                        "tool {tv} is not installed, install with `mise install`"
                    ));
                    (tv.to_string(), style::ndim("(missing)"))
                }
            })
            .collect_vec();
        let max_tool_len = tools
            .iter()
            .map(|(t, _)| t.len())
            .max()
            .unwrap_or(0)
            .min(20);
        let tools = tools
            .into_iter()
            .map(|(t, s)| format!("{}  {s}", pad_str(&t, max_tool_len, Alignment::Left, None)))
            .sorted()
            .collect::<Vec<_>>()
            .join("\n");

        info::section("toolset", tools)?;
        Ok(())
    }

    /// With install verification on, list how each installed tool compares
    /// with the tree digest mise.lock records, failing for one that differs.
    fn analyze_install_trees(&mut self, config: &Arc<Config>, ts: &Toolset) -> jdx_err::Result<()> {
        let checked = match install_trees::check(config, ts) {
            Ok(Some(checked)) => checked,
            Ok(None) => return Ok(()),
            Err(err) => {
                self.errors.push(format!("{err:#}"));
                return Ok(());
            }
        };
        self.note_install_trees(&checked);
        if checked.is_empty() {
            info::inline_section("install_trees", "(none)")?;
            return Ok(());
        }
        let width = checked
            .iter()
            .map(|c| c.label().len())
            .max()
            .unwrap_or(0)
            .min(40);
        let lines = checked
            .iter()
            .map(|c| {
                format!(
                    "{}  {}",
                    pad_str(&c.label(), width, Alignment::Left, None),
                    c.status()
                )
            })
            .sorted()
            .join("\n");
        info::section("install_trees", lines)?;
        Ok(())
    }

    fn note_install_trees(&mut self, checked: &[install_trees::Checked]) {
        self.errors.extend(checked.iter().filter_map(|c| c.error()));
        self.warnings
            .extend(checked.iter().filter_map(|c| c.warning()));
    }

    async fn analyze_shims(&mut self, config: &Arc<Config>, toolset: &Toolset) -> HashSet<String> {
        let mise_bin = shims::mise_bin_for_shims();

        let shims_dir = dirs::shims();
        let scope = if file::storage_paths_eq(&shims_dir, &dirs::system_shims()) {
            shims::ShimScope::Both
        } else {
            shims::ShimScope::User
        };
        if let Ok(diffs) =
            shims::get_shim_diffs(config, mise_bin, toolset, &shims_dir, scope, false).await
        {
            let cmd = style::nyellow("mise reshim");
            self.warnings.extend_from_slice(diffs.static_problems());

            if !diffs.missing.is_empty() {
                self.errors.push(formatdoc!(
                    "shims are missing, run {cmd} to create them
                     Missing shims: {missing}",
                    missing = diffs.missing.into_iter().join(", ")
                ));
            }

            if !diffs.extra.is_empty() {
                self.errors.push(formatdoc!(
                    "unused shims are present, run {cmd} to remove them
                     Unused shims: {extra}",
                    extra = diffs.extra.into_iter().join(", ")
                ));
            }
            time!("doctor::analyze_shims");
            return diffs.desired;
        }
        time!("doctor::analyze_shims");
        HashSet::new()
    }

    /// "exe" shims are copies of the `mise-shim.exe` beside mise, which a package manager can leave
    /// behind when it replaces `mise.exe`; `mise reshim` then rebuilds the old launcher forever.
    #[cfg(windows)]
    fn analyze_native_shim_template(&mut self) {
        if let Some(stale) = shims::stale_native_shim_template(&shims::mise_bin_for_shims()) {
            self.errors.push(stale.message());
        }
    }

    fn analyze_plugins(&mut self) {
        for plugin in backend::list() {
            let is_core = CORE_PLUGINS.contains_key(plugin.id());
            let plugin_type = plugin.get_plugin_type();

            if is_core && matches!(plugin_type, Some(PluginType::Asdf | PluginType::Vfox)) {
                self.warnings
                    .push(format!("plugin {} overrides a core plugin", plugin.id()));
            }
        }
    }

    fn analyze_env_modules(&mut self, config: &Config) {
        for (name, source) in crate::config::env_directive::skipped_env_modules(config) {
            let install = style::nyellow(format!("mise plugins install {name} <url>"));
            self.errors.push(formatdoc!(
                r#"env plugin {name} is not installed and has no source, so [env] _.{name} in {source} is skipped
                    Install it with {install}, or set its URL in [plugins]"#,
                source = display_path(&source),
            ));
        }
    }

    fn analyze_plugin_drift(&mut self, config: &Config) {
        self.warnings.extend(
            plugins::plugin_drift(config)
                .into_iter()
                .map(|drift| drift.to_string()),
        );
    }

    async fn analyze_backend_mismatches(&mut self) {
        self.warnings
            .extend(backend_mismatch_warnings(&install_state::list_tools()).await);
    }
}

async fn backend_mismatch_warnings(
    tools: &std::collections::BTreeMap<String, install_state::InstallStateTool>,
) -> Vec<String> {
    let mut warnings = vec![];
    {
        for (short, ist) in tools.iter() {
            // Skip plugin-based tools (they use the plugin as backend)
            if install_state::get_plugin_type(short).is_some() {
                continue;
            }

            // Get stored backend, skip if none
            let Some(stored_full) = &ist.full else {
                continue;
            };

            // A `packageManager` checksum forces the backend that publishes the
            // checksummed artifact for one request. Every install from that file
            // records it again, so switching would never stick.
            if crate::args::recorded_by_checksum_backend(short, Some(stored_full)) {
                continue;
            }

            // Get registry entry, skip if not in registry
            let Some(rt) = REGISTRY.get(short.as_str()) else {
                continue;
            };

            // Recommended backend for the installed versions: a registry backend can
            // start at a later version (`min_version`), so an older install is not
            // one the registry has moved. Strip options for comparison
            // (e.g., "github:repo[exe=bin]" -> "github:repo").
            let stored_stripped = stored_full.split('[').next().unwrap_or(stored_full);
            let per_version: Vec<Vec<&str>> = if ist.versions.is_empty() {
                vec![rt.backends()]
            } else {
                ist.versions
                    .iter()
                    .map(|v| rt.backends_for_version(Some(v)))
                    .collect()
            };
            let recommended: Vec<&str> = per_version
                .iter()
                .filter_map(|backends| backends.first().copied())
                .collect();
            if backend_matches_registry(&per_version, stored_stripped, ist.explicit_backend) {
                continue;
            }
            let Some(registry_full) = recommended.first() else {
                continue;
            };
            // Both remedies below replace the installs, so there is no advice
            // to give when the recommended backend cannot install one here.
            if recommends_unsupported_backend(short, &ist.versions, &per_version).await {
                continue;
            }
            let msg = if ist.explicit_backend {
                formatdoc!(
                    r#"tool '{short}' installed with explicit backend '{stored_full}'
                       differs from registry recommendation '{registry_full}'.
                       To switch: mise backends switch {short} (add --global for the global lockfile)
                       If it is not locked, run: mise uninstall --all {short} && mise install {short}"#
                )
            } else {
                formatdoc!(
                    r#"tool '{short}' installed with backend '{stored_full}'
                       but registry now recommends '{registry_full}'.
                       To migrate: mise backends switch {short} (add --global for the global lockfile)
                       If it is not locked, run: mise uninstall --all {short} && mise install {short}"#
                )
            };
            warnings.push(msg);
        }
    }
    warnings
}

/// Whether the backend the registry recommends for any of `versions` cannot
/// install it on this platform. `per_version` holds each version's registry
/// backends, in the same order.
async fn recommends_unsupported_backend(
    short: &str,
    versions: &[String],
    per_version: &[Vec<&str>],
) -> bool {
    for (version, backends) in versions.iter().zip(per_version) {
        let Some(full) = backends.first() else {
            continue;
        };
        if let Some(reason) =
            crate::backend::platform_unsupported_reason(short, full, version, None).await
        {
            debug!("not recommending {full} for {short}@{version}: {reason}");
            return true;
        }
    }
    false
}

impl Doctor {
    async fn paths(&mut self, ts: &Toolset) -> jdx_err::Result<Vec<PathBuf>> {
        let config = Config::get().await?;
        let env = ts.full_env(&config).await?;
        let path = env
            .get(&*PATH_KEY)
            .ok_or_else(|| jdx_err::err!("Path not found"))?;
        Ok(split_paths(path).collect())
    }

    async fn analyze_paths(&mut self, ts: &Toolset) -> jdx_err::Result<()> {
        let paths = self
            .paths(ts)
            .await?
            .into_iter()
            .map(display_path)
            .join("\n");

        info::section("path", paths)?;
        Ok(())
    }

    /// Check that mise tool paths appear before system paths in the current PATH.
    /// This detects cases where shell configuration (e.g. brew, system profile) has
    /// inserted entries before mise's paths, causing system tools to shadow mise-managed ones.
    async fn check_path_ordering(&mut self, ts: &Toolset, config: &Arc<Config>) {
        if !env::is_activated() {
            return;
        }

        // Get all mise-managed paths (tool installs, env._.path, UV venv, MISE_ADD_PATH, etc.)
        let mise_paths = match ts.final_env(config).await {
            Ok((_env, env_results)) => match ts.list_final_paths(config, env_results).await {
                Ok(paths) => paths,
                Err(_) => return,
            },
            Err(_) => return,
        };
        if mise_paths.is_empty() {
            return;
        }

        let current_path = &*env::PATH_NON_PRISTINE;
        if current_path.is_empty() {
            return;
        }

        let resolve = |p: &PathBuf| canonicalize_or_self(p);

        // Resolve all mise-managed paths for comparison
        let mise_paths_resolved: HashSet<PathBuf> = mise_paths.iter().map(resolve).collect();

        // Also exclude the mise binary's own directory
        let mise_bin_parent = env::MISE_BIN.parent().and_then(canonicalize_cached);

        // Find the index of the first mise-managed path in the current PATH
        // Note: mise_bin_parent is intentionally excluded here — it's a directory like
        // /opt/homebrew/bin that happens to contain the mise binary, not a mise tool path.
        // Including it would mask the exact PATH ordering issue we're trying to detect.
        let first_mise_idx = current_path
            .iter()
            .position(|p| mise_paths_resolved.contains(&resolve(p)));

        let Some(first_mise_idx) = first_mise_idx else {
            // No mise paths found in current PATH at all — this is already
            // covered by the activation check
            return;
        };

        if first_mise_idx == 0 {
            return;
        }

        // Everything before first_mise_idx is by definition not a mise-managed path.
        // Filter out the mise binary's own directory (e.g. /opt/homebrew/bin) since
        // that's not a problematic entry — it's just where mise itself is installed.
        let paths_display = current_path[..first_mise_idx]
            .iter()
            .filter(|p| mise_bin_parent.as_ref().is_none_or(|bp| bp != &resolve(p)))
            .map(display_path)
            .join("\n  ");

        if paths_display.is_empty() {
            return;
        }
        self.warnings.push(formatdoc!(
            r#"mise tool paths are not first in PATH. These paths take precedence:
              {paths_display}
            This may cause system-installed tools to be used instead of mise-managed versions.
            Ensure `mise activate` runs after other PATH modifications in your shell rc file."#
        ));
    }

    /// Check whether commands provided by mise shims resolve to another executable first.
    /// Paths before the shim directory are allowed to take precedence intentionally, so report
    /// only concrete command collisions instead of warning merely because shims are not first.
    async fn check_shim_shadowing(&mut self, desired_shims: &HashSet<String>) {
        if env::is_activated() || !shims_on_path() {
            return;
        }

        let path = match std::env::join_paths(&*env::PATH) {
            Ok(path) => path,
            Err(_) => return,
        };
        let cwd = dirs::CWD.clone().unwrap_or_default();
        let mut shadowed = BTreeMap::new();
        let mut checked_commands = HashSet::new();

        for shim in desired_shims {
            let shims_dir = dirs::shims();
            if !shims_dir.join(shim).exists() {
                continue;
            }
            let command = shim_command_name(shim);
            if !checked_commands.insert(command.clone()) {
                continue;
            }
            let Ok(resolved) = which::which_in(&command, Some(&path), &cwd) else {
                continue;
            };
            let is_mise_shim = resolved
                .parent()
                .is_some_and(|parent| file::paths_eq(&file::replace_path(parent), &shims_dir));
            if !is_mise_shim {
                shadowed.insert(command, resolved);
            }
        }

        if shadowed.is_empty() {
            return;
        }

        let shadowed = shadowed
            .into_iter()
            .map(|(command, path)| format!("{command}: {}", display_path(path)))
            .join("\n  ");
        self.warnings.push(formatdoc!(
            r#"mise shims are shadowed by executables earlier in PATH:
              {shadowed}
            Move {} earlier in PATH to use the mise-managed versions."#,
            display_path(dirs::shims()),
        ));
    }
}

fn shim_command_name(shim: &str) -> String {
    if cfg!(windows) {
        let lower = shim.to_ascii_lowercase();
        if lower.ends_with(".exe") || lower.ends_with(".cmd") {
            shim[..shim.len() - 4].to_string()
        } else {
            shim.to_string()
        }
    } else {
        shim.to_string()
    }
}

fn shims_on_path() -> bool {
    env::PATH
        .iter()
        .any(|path| crate::file::is_mise_shims_dir(path))
}

fn yn(b: bool) -> String {
    if b {
        style("yes").green().to_string()
    } else {
        style("no").red().to_string()
    }
}

fn mise_dirs() -> Vec<(String, PathBuf)> {
    vec![
        ("cache".into(), dirs::CACHE.to_path_buf()),
        ("config".into(), dirs::CONFIG.to_path_buf()),
        ("data".into(), dirs::DATA.to_path_buf()),
        ("shims".into(), dirs::shims()),
        ("system_shims".into(), dirs::system_shims()),
        ("state".into(), dirs::STATE.to_path_buf()),
    ]
}

fn mise_env_vars() -> Vec<(String, String)> {
    env::vars_safe()
        .filter(|(k, _)| k.starts_with("MISE_"))
        .map(|(k, v)| {
            // By the shape of the name, so a credential variable added later
            // (`MISE_SOPS_AGE_KEY`, `MISE_FORGEJO_TOKEN`, ...) is hidden too.
            let v = if mise_settings::is_secret_name(&k) {
                style::ndim("REDACTED").to_string()
            } else {
                mise_util::redactions::redact_output(&v)
            };
            (k, v)
        })
        .collect()
}

fn render_config_files(config: &Config) -> String {
    config
        .config_files
        .keys()
        .rev()
        .map(|path| {
            let display = display_path(path);
            if crate::config::is_override_config(path) {
                format!(
                    "{display} {}",
                    style::ndim("(override: outranks project config)")
                )
            } else {
                display.to_string()
            }
        })
        .join("\n")
}

async fn render_env_files(config: &Arc<Config>) -> jdx_err::Result<String> {
    let env_files = &config.env_results().await?.env_files;
    if env_files.is_empty() {
        Ok("(none)".to_string())
    } else {
        Ok(env_files.iter().map(display_path).join("\n"))
    }
}

fn render_backends() -> String {
    BackendType::iter()
        .filter(|b| b != &BackendType::Unknown)
        .map(|b| {
            if backend::is_disabled_backend_type(&b) {
                format!("{b} {}", style::ndim("(disabled)"))
            } else {
                b.to_string()
            }
        })
        .join("\n")
}

fn render_plugins() -> String {
    let plugins = installed_plugins();
    let max_plugin_name_len = plugins
        .iter()
        .map(|p| p.name().len())
        .max()
        .unwrap_or(0)
        .min(40);
    plugins
        .into_iter()
        .map(|p| {
            let padded_name = pad_str(p.name(), max_plugin_name_len, Alignment::Left, None);
            let extra = plugin_extra(&p);
            format!("{padded_name}  {}", style::ndim(extra))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_plugins_json() -> serde_json::Value {
    installed_plugins()
        .into_iter()
        .map(|plugin| {
            let mut value = serde_json::Map::new();
            value.insert(
                "type".into(),
                serde_json::Value::String(plugin_type_name(plugin.get_plugin_type()).to_string()),
            );
            if let Some(git) = plugin_git(&plugin)
                && let Some(url) = git.get_remote_url()
            {
                value.insert("url".into(), serde_json::Value::String(url));
                if let Ok(ref_) = git.current_abbrev_ref() {
                    value.insert("ref".into(), serde_json::Value::String(ref_));
                }
                if let Ok(sha) = git.current_sha_short() {
                    value.insert("sha".into(), serde_json::Value::String(sha));
                }
            }
            (plugin.name().to_string(), serde_json::Value::Object(value))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn installed_plugins() -> Vec<PluginEnum> {
    install_state::list_plugins()
        .iter()
        .map(|(name, plugin_type)| plugin_type.plugin(name.clone()))
        .filter(|plugin| plugin.is_installed())
        .collect()
}

fn plugin_extra(plugin: &PluginEnum) -> String {
    let Some(git) = plugin_git(plugin) else {
        return "".to_string();
    };
    match git.get_remote_url() {
        Some(url) => {
            let sha = git
                .current_sha_short()
                .unwrap_or_else(|_| "(unknown)".to_string());
            format!("{url}#{sha}")
        }
        None => "".to_string(),
    }
}

fn plugin_git(plugin: &PluginEnum) -> Option<Git> {
    let path = dirs::PLUGINS.join(plugin.name());
    if path.join(".git").exists() {
        Some(Git::new(path))
    } else {
        None
    }
}

fn plugin_type_name(plugin_type: PluginType) -> &'static str {
    match plugin_type {
        PluginType::Asdf => "asdf",
        PluginType::Vfox => "vfox",
        PluginType::VfoxBackend => "vfox_backend",
        PluginType::Package => "package",
        PluginType::BootstrapSettings => "bootstrap-settings",
        PluginType::Service => "service",
    }
}

fn build_info() -> IndexMap<String, &'static str> {
    let mut s = IndexMap::new();
    s.insert("Target".into(), built_info::TARGET);
    s.insert("Features".into(), built_info::FEATURES_STR);
    s.insert("Built".into(), built_info::BUILT_TIME_UTC);
    s.insert("Rust Version".into(), built_info::RUSTC_VERSION);
    s.insert("Profile".into(), built_info::PROFILE);
    s
}

fn shell() -> String {
    match env::MISE_SHELL.map(|s| s.to_string()) {
        Some(shell) => {
            let shell_cmd = if env::SHELL.ends_with(shell.as_str()) {
                &*env::SHELL
            } else {
                &shell
            };
            let version = cmd!(shell_cmd, "--version")
                .read()
                .unwrap_or_else(|e| format!("failed to get shell version: {e}"));
            format!("{shell_cmd}\n{version}")
        }
        None => "(unknown)".to_string(),
    }
}

fn aqua_registry_count() -> usize {
    crate::aqua::standard_registry::AQUA_STANDARD_REGISTRY_FILES.len()
}

fn aqua_registry_count_str() -> String {
    let metadata = crate::aqua::standard_registry::AQUA_STANDARD_REGISTRY_METADATA;
    format!(
        "baked in registry: {}@{}\nbaked in registry tools: {}",
        metadata.repository,
        metadata.tag,
        aqua_registry_count()
    )
}

/// An install directory that is there but holds nothing.
///
/// `Backend::is_version_installed` decides on path existence alone, so an
/// interrupted download leaves a directory that passes it while providing
/// nothing to run: `mise install` then reports "all tools are installed" and
/// `mise ls` lists the version. `mise which` already notices; doctor did not
/// (discussions #9324 and #9826).
///
/// Deliberately only the empty case. A directory holding files but no runnable
/// binary cannot be told apart from a tool that legitimately ships none, and
/// calling a healthy install broken is worse than missing one.
/// Whether an install is present but has nothing in it.
///
/// `@system` is excluded: it points at a tool mise did not install, so a stray
/// directory under `installs/` says nothing about its health, and
/// `mise install --force <tool>@system` would be nonsense advice.
fn install_is_empty(tv: &ToolVersion) -> bool {
    if matches!(tv.request, ToolRequest::System { .. }) {
        return false;
    }
    install_dir_is_empty(&tv.install_path())
}

/// One wording for an empty install, so the text and JSON paths cannot drift.
/// A lazy tool that is not installed yet is expected, but one that cannot name the
/// commands that trigger its install is a configuration error.
fn lazy_config_error(tv: &ToolVersion) -> Option<String> {
    tv.request.lazy_bins().err().map(|err| err.to_string())
}

fn empty_install_error(tv: &ToolVersion) -> String {
    format!(
        "tool {tv} is installed but its directory is empty, reinstall with \
         `mise install --force {}@{}`",
        tv.ba(),
        tv.version
    )
}

fn install_dir_is_empty(path: &Path) -> bool {
    match std::fs::read_dir(path) {
        // An identity-layout installation always holds its receipt; a directory with
        // nothing but that has lost its payload.
        Ok(mut entries) => entries.all(|entry| {
            entry.is_ok_and(|e| crate::install_layout::resolver::is_receipt_name(&e.file_name()))
        }),
        // Unreadable, and missing, are not the same as empty. Say nothing.
        Err(_) => false,
    }
}

/// Whether the stored backend agrees with the registry for the installed versions.
///
/// `per_version` holds, for each installed version, the registry backends in
/// priority order. The install state records one backend per tool, so versions
/// installed on either side of a cutover cannot all match it: only warn when none
/// do. Only a change of backend kind counts; a repo or org rename within one does
/// not. An explicit backend is a deliberate choice, so any backend the registry
/// lists for the tool is acceptable; otherwise it must be the recommended one.
fn backend_matches_registry(
    per_version: &[Vec<&str>],
    stored_stripped: &str,
    explicit: bool,
) -> bool {
    per_version.iter().any(|backends| {
        let candidates = if explicit { backends.len() } else { 1 };
        backends.iter().take(candidates).any(|full| {
            let stripped = full.split('[').next().unwrap_or(full);
            crate::args::same_backend_kind(stripped, stored_stripped)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::{backend_matches_registry, install_dir_is_empty, sync_failure_duration};

    #[test]
    fn explicit_backend_may_be_any_registry_backend() {
        let neovim = vec![vec!["vfox:jdx/vfox-neovim", "aqua:neovim/neovim"]];
        assert!(backend_matches_registry(
            &neovim,
            "aqua:neovim/neovim",
            true
        ));
        assert!(!backend_matches_registry(
            &neovim,
            "aqua:neovim/neovim",
            false
        ));
        assert!(!backend_matches_registry(&neovim, "cargo:neovim", true));
    }

    /// A `packageManager` checksum records the backend it forces, which the
    /// registry does not recommend; doctor must not suggest a switch that the
    /// next install from that file undoes. An unrelated mismatch still warns.
    #[tokio::test]
    async fn checksum_forced_backends_are_not_mismatches() {
        use crate::toolset::install_state::InstallStateTool;
        let record = |short: &str, full: &str| {
            (
                short.to_string(),
                InstallStateTool {
                    short: short.to_string(),
                    full: Some(full.to_string()),
                    versions: vec![],
                    explicit_backend: false,
                    opts: Default::default(),
                    installs_path: None,
                },
            )
        };
        let forced: std::collections::BTreeMap<_, _> = [
            record("yarn", "http:yarn"),
            record("npm", "npm:npm"),
            record("pnpm", "npm:pnpm"),
            record("bun", "npm:bun"),
        ]
        .into();
        assert_eq!(
            super::backend_mismatch_warnings(&forced).await,
            Vec::<String>::new()
        );

        let unrelated: std::collections::BTreeMap<_, _> = [record("yarn", "cargo:yarn")].into();
        let warnings = super::backend_mismatch_warnings(&unrelated).await;
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("tool 'yarn' installed with backend 'cargo:yarn'"));
    }

    use crate::system::history::sync::run::SyncStatus;

    fn ago(now: jiff::Timestamp, secs: i64) -> Option<String> {
        Some((now - jiff::SignedDuration::from_secs(secs)).to_string())
    }

    #[test]
    fn a_failure_run_is_measured_from_its_start() {
        // the fetch is stamped before a publication can fail, so a repository
        // whose publications keep failing still has a recent fetch
        let now = jiff::Timestamp::now();
        let status = SyncStatus {
            failing_since: ago(now, 100),
            last_fetch: ago(now, 10),
            ..Default::default()
        };
        assert_eq!(sync_failure_duration(&status, now), Some(100));
    }

    #[test]
    fn an_origin_that_never_worked_still_counts() {
        let now = jiff::Timestamp::now();
        let status = SyncStatus {
            failing_since: ago(now, 30),
            ..Default::default()
        };
        assert_eq!(sync_failure_duration(&status, now), Some(30));
    }

    #[test]
    fn an_older_record_falls_back_to_the_last_success() {
        let now = jiff::Timestamp::now();
        let status = SyncStatus {
            last_publish: ago(now, 50),
            last_fetch: ago(now, 80),
            ..Default::default()
        };
        assert_eq!(sync_failure_duration(&status, now), Some(50));
        assert_eq!(sync_failure_duration(&SyncStatus::default(), now), None);
    }

    #[test]
    fn empty_directory_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        assert!(install_dir_is_empty(dir.path()));
    }

    #[test]
    fn directory_with_anything_in_it_is_not() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("jq"), "").unwrap();
        assert!(!install_dir_is_empty(dir.path()));
    }

    #[test]
    fn missing_directory_is_not_reported() {
        // A path that is not there means "not installed", which
        // `is_version_installed` already covers. Claiming it is empty would
        // duplicate that as a second, wronger message.
        let dir = tempfile::tempdir().unwrap();
        assert!(!install_dir_is_empty(&dir.path().join("nope")));
    }
}
