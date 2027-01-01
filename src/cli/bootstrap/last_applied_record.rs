//! The last-applied record a successful `mise bootstrap` apply writes; see
//! [`system::last_applied`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::parts::{BootstrapPart, bootstrap_resource_is_skipped};

use crate::config::Config;
use crate::system;
use crate::system::last_applied::{LastApplied, Source, StepCounts};

struct Captured {
    pending_restarts: Vec<String>,
    steps: indexmap::IndexMap<String, StepCounts>,
    config_hash: String,
}

static CAPTURED: std::sync::Mutex<Option<Captured>> = std::sync::Mutex::new(None);

/// Before the run changes anything: count resources by kind from the
/// resource plan, which never asks for a password here, and hash the
/// config files being applied.
pub(super) async fn capture_steps(
    config: &Arc<Config>,
    secrets: &system::secrets::SecretValues,
    skip: &HashSet<BootstrapPart>,
) {
    let config_hash = bootstrap_config_hash(config);
    // the plan renders templates ([bootstrap.files] templates, Compose
    // fields), which the run then renders again: a command a template runs
    // with exec() must not run twice, and a run that skips files must not
    // run it at all
    if skip.contains(&BootstrapPart::Files) || templates_may_run_commands(config) {
        *CAPTURED.lock().unwrap() = Some(Captured {
            pending_restarts: vec![],
            steps: Default::default(),
            config_hash,
        });
        return;
    }
    crate::ui::sudo::set_inspection_without_prompt(true);
    // accounts the run creates may not exist yet; the files step checks
    // owners when it runs, as for the run's own plan
    let mut plan = system::resources::plan(
        config,
        secrets,
        system::resources::PlanParts {
            firewall: !skip.contains(&BootstrapPart::Firewall),
            host: !skip.contains(&BootstrapPart::Settings),
            windows_environment: !skip.contains(&BootstrapPart::WindowsEnvironment),
            compose: !skip.contains(&BootstrapPart::Compose),
            on_change: false,
        },
        system::managed_files::PlannedPrincipals::CheckedByFilesStep,
    )
    .await;
    if !skip.contains(&BootstrapPart::Repos)
        && let Ok(plan) = &mut plan
        && let Err(error) = system::resources::add_repos_and_hooks(plan, config, false).await
    {
        debug!("bootstrap: no repository counts for the last-applied record: {error:#}");
    }
    crate::ui::sudo::set_inspection_without_prompt(false);
    let steps = plan.and_then(|plan| {
        let output = plan.output()?;
        Ok(system::last_applied::steps_from_plan(
            output
                .resources
                .iter()
                .filter(|resource| !bootstrap_resource_is_skipped(&resource.id, skip))
                .map(|resource| (resource.id.kind.as_str(), resource.action)),
        ))
    });
    let steps = steps.unwrap_or_else(|error| {
        debug!("bootstrap: no resource counts for the last-applied record: {error:#}");
        Default::default()
    });
    *CAPTURED.lock().unwrap() = Some(Captured {
        steps,
        config_hash,
        pending_restarts: vec![],
    });
}

pub(super) fn pending_restart(identity: &str) {
    if let Some(captured) = CAPTURED.lock().unwrap().as_mut() {
        captured
            .pending_restarts
            .push(blake3::hash(identity.as_bytes()).to_hex().to_string());
    }
}

/// Report skipped restarts to the caller. Pull needs the record to retry
/// them, so a failed write in that case must fail the apply.
pub(super) async fn write(only: Vec<String>, skip: Vec<String>) -> jdx_err::Result<bool> {
    let Some(captured) = CAPTURED.lock().unwrap().take() else {
        return Ok(false);
    };
    // the dotfiles step can write config files and reload them; hash the
    // config the later steps applied, as it is now
    let config_hash = match Config::get().await {
        Ok(config) => bootstrap_config_hash(&config),
        Err(_) => captured.config_hash,
    };
    let mut record = LastApplied::new(
        env!("CARGO_PKG_VERSION"),
        jiff::Timestamp::now(),
        crate::env::MISE_ENV.clone(),
        config_hash,
    );
    record.only = only;
    record.skip = skip;
    record.source = Source::from_env();
    record.run_id = system::last_applied::run_id_from_env();
    record.steps = captured.steps;
    record.pending_restarts = captured.pending_restarts;
    let pending = !record.pending_restarts.is_empty();
    match system::last_applied::write(&record) {
        Ok(path) => debug!("bootstrap: recorded this run in {}", path.display()),
        Err(error) if pending && record.run_id.is_some() => return Err(error),
        Err(error) => warn!("could not record this bootstrap run: {error:#}"),
    }
    Ok(pending)
}

/// Whether rendering the config's templates could run a command: a config
/// file that calls `exec()`, or a `[bootstrap.files]` template, whose source
/// file is not part of the config.
fn templates_may_run_commands(config: &Config) -> bool {
    bootstrap_config_paths(config)
        .into_iter()
        .any(|path| std::fs::read_to_string(path).map_or(true, |text| text.contains("exec(")))
        || system::managed_files::has_template_files(config).unwrap_or(true)
}

/// Every config file bootstrap reads: the loaded config and the files of each
/// selected `[bootstrap].config_roots` root.
fn bootstrap_config_paths(config: &Config) -> indexmap::IndexSet<&Path> {
    let mut paths = config
        .config_files
        .keys()
        .map(PathBuf::as_path)
        .collect::<indexmap::IndexSet<_>>();
    for (_, files) in config.selected_bootstrap_config_maps() {
        paths.extend(files.keys().map(PathBuf::as_path));
    }
    paths
}

fn bootstrap_config_hash(config: &Config) -> String {
    system::last_applied::config_hash(bootstrap_config_paths(config))
}
