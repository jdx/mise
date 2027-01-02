//! `mise bootstrap settings`: `[bootstrap.settings]`.

use jdx_err::{Result, bail};
use serde_json::json;

use crate::config::{Config, Settings};
use crate::system;
use crate::system::history::OperationScope;
use crate::ui::table::MiseTable;

/// [experimental] Apply `[bootstrap.settings]` through bootstrap settings plugins
///
/// A bootstrap settings plugin reads and writes the settings of one program or
/// desktop, such as a Linux distro's appearance settings. mise compares the
/// values in `[bootstrap.settings.<plugin>]` with the values the plugin reports
/// and asks it to write only the ones that differ. The built-in `git` and
/// `host` sections work the same way and are not experimental.
/// See https://mise.jdx.dev/bootstrap/settings-plugins.html
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapSettings {
    #[usage(subcommand)]
    pub(super) command: BootstrapSettingsCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
pub(super) enum BootstrapSettingsCommands {
    Apply(BootstrapSettingsApply),
    Status(BootstrapSettingsStatus),
}

/// Write the settings that differ from `[bootstrap.settings]`
///
/// It does not ask for confirmation.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap settings apply --dry-run",
        help = "Preview settings that would change"
    ),
    example(
        "mise bootstrap settings apply git",
        help = "Apply only the [bootstrap.settings.git] section"
    )
)]
pub(super) struct BootstrapSettingsApply {
    /// Plugins whose sections to apply; all of them by default
    #[usage(value_name = "PLUGIN")]
    plugins: Vec<String>,

    /// Select an exact key or a prefix such as 'appearance.*' (repeatable, requires one plugin)
    #[usage(long, value_name = "PATTERN")]
    key: Vec<String>,

    /// Show which settings would change without changing them
    #[usage(long, short = 'n')]
    pub(super) dry_run: bool,
}

/// Show each setting in `[bootstrap.settings]` and its current value
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap settings status",
        help = "Show all configured bootstrap settings and their current values"
    ),
    example(
        "mise bootstrap settings status git --missing",
        help = "Exit with status 1 if any git setting differs"
    )
)]
pub(super) struct BootstrapSettingsStatus {
    /// Plugins whose sections to show; all of them by default
    #[usage(value_name = "PLUGIN")]
    plugins: Vec<String>,

    /// Select an exact key or a prefix such as 'appearance.*' (repeatable, requires one plugin)
    #[usage(long, value_name = "PATTERN")]
    key: Vec<String>,

    /// Exit with status 1 if a setting differs from the config or its plugin cannot run
    #[usage(long)]
    missing: bool,

    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,
}

/// The `[bootstrap.settings]` sections of `plugins`, or of every plugin when it is empty.
fn selected_settings_sections(
    config: &Config,
    plugins: &[String],
    keys: &[String],
    include_host: bool,
) -> Result<Vec<system::bootstrap_settings::SettingsSection>> {
    if !keys.is_empty() && plugins.len() != 1 {
        bail!("--key requires exactly one plugin");
    }
    // sections are keyed by the plugin's kebab-case name, so any spelling selects one
    let ids: Vec<String> = plugins
        .iter()
        .map(|name| mise_system::plugin_identity(name))
        .collect();
    // the host section renders templates and checks its values, so only read it when selected
    let include_host =
        include_host && (ids.is_empty() || ids.iter().any(|id| id == system::host_settings::NAME));
    let sections = system::bootstrap_settings::sections_from_config(config, include_host)?;
    for (name, id) in plugins.iter().zip(&ids) {
        if !sections.iter().any(|section| &section.plugin == id) {
            bail!("no [bootstrap.settings.{name}] section is configured");
        }
    }
    sections
        .into_iter()
        .filter(|section| ids.is_empty() || ids.contains(&section.plugin))
        .map(|mut section| {
            section.select_keys(keys)?;
            Ok(section)
        })
        .collect()
}

/// Settings plugins are experimental; the built-in `[bootstrap.settings.git]` is not.
fn ensure_settings_experimental(
    sections: &[system::bootstrap_settings::SettingsSection],
) -> Result<()> {
    if sections.iter().any(|section| section.is_experimental()) {
        Settings::get().ensure_experimental(mise_config::experimental::BOOTSTRAP_SETTINGS.what)?;
    }
    Ok(())
}

/// Applies `[bootstrap.settings]`, limited to `plugins` unless it is empty, and without
/// `[bootstrap.settings.host]` unless `include_host`: `mise bootstrap` applies that one first.
/// Returns the follow-up items: steps a plugin asks the user to take, and each section that could
/// not run.
pub(super) async fn apply_bootstrap_settings(
    config: &Config,
    plugins: &[String],
    keys: &[String],
    include_host: bool,
    dry_run: bool,
) -> Result<Vec<String>> {
    let sections = selected_settings_sections(config, plugins, keys, include_host)?;
    if sections.is_empty() {
        debug!("bootstrap: no [bootstrap.settings] configured, skipping");
        return Ok(vec![]);
    }
    ensure_settings_experimental(&sections)?;
    info!("bootstrap: settings");
    let mut follow_up = vec![];
    for section in sections {
        match system::bootstrap_settings::BootstrapSettingsPlugin::load(&section.plugin).await {
            Ok(plugin) => {
                let report = match plugin.apply(&section, dry_run).await {
                    Ok(report) => report,
                    // Earlier plugins already wrote their changes, which will match next time,
                    // so this is the only chance to report the steps they asked for.
                    Err(err) if !follow_up.is_empty() => {
                        return Err(err.wrap_err(format!(
                            "bootstrap settings failed; follow-up from the plugins before it:\n  {}",
                            follow_up.join("\n  ")
                        )));
                    }
                    Err(err) => return Err(err),
                };
                follow_up.extend(
                    report
                        .follow_up
                        .into_iter()
                        .map(|item| format!("{}: {item}", section.plugin)),
                );
            }
            Err(reason) => follow_up.push(format!(
                "[bootstrap.settings.{}]: skipped ({reason})",
                section.plugin
            )),
        }
    }
    Ok(follow_up)
}

impl BootstrapSettings {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapSettingsCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapSettingsCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapSettingsCommands::Apply(cmd) => cmd.run().await,
            BootstrapSettingsCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapSettingsApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap settings apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        for item in
            apply_bootstrap_settings(&config, &self.plugins, &self.key, true, self.dry_run).await?
        {
            info!("follow-up: {item}");
        }
        Ok(())
    }
}

impl BootstrapSettingsStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let sections = selected_settings_sections(&config, &self.plugins, &self.key, true)?;
        ensure_settings_experimental(&sections)?;
        let mut any_missing = false;
        let mut rows = vec![];
        let mut entries = vec![];
        for section in &sections {
            match system::bootstrap_settings::BootstrapSettingsPlugin::load(&section.plugin).await {
                Ok(plugin) => {
                    for status in plugin.status(section).await? {
                        any_missing |= status.differs();
                        let state = status.state();
                        rows.push(vec![
                            section.plugin.clone(),
                            status.key.clone(),
                            status.declared_display(),
                            status.current_display(),
                            state.to_string(),
                        ]);
                        entries.push(json!({
                            "plugin": section.plugin,
                            "key": status.key,
                            "value": status.declared,
                            "current": status.current,
                            "state": state,
                        }));
                    }
                }
                Err(reason) => {
                    // A section for another OS is not drift here, so a config can hold every
                    // platform's sections and still pass `--missing`.
                    any_missing |= !reason.other_platform;
                    for (key, value) in &section.values {
                        let state = format!("skipped ({reason})");
                        rows.push(vec![
                            section.plugin.clone(),
                            key.clone(),
                            value.to_string(),
                            String::new(),
                            state.clone(),
                        ]);
                        entries.push(json!({
                            "plugin": section.plugin,
                            "key": key,
                            "value": value,
                            "current": null,
                            "state": state,
                        }));
                    }
                }
            }
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&entries)?);
        } else {
            let mut table = MiseTable::new(false, &["Plugin", "Key", "Value", "Current", "State"]);
            for row in rows {
                table.add_row(row);
            }
            table.print()?;
        }
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}
