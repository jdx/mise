//! Explicit resolution of a local flake. The project is its own source of
//! truth. Only verified external inputs go into the shared cache.
mod build;
mod cache;
#[cfg(target_os = "linux")]
mod develop;
mod inputs;
mod output;
mod project;
mod revision;
mod run;
mod runtime;

pub use build::build;
#[cfg(target_os = "linux")]
pub use develop::develop;
pub use run::run;

pub(super) fn fetch_pinned(lock: &str) -> Result<mise_pkg_nix_build::FetchedSources> {
    use sha2::{Digest, Sha256};
    let root = dirs::CACHE.join("nix-inputs");
    ensure!(root.is_absolute(), "expected an absolute Nix input cache");
    let cache = cache::Cache::new(root)?;
    Ok(mise_pkg_nix_build::FetchedSources::fetch_cached(
        lock,
        Sha256::digest(lock).into(),
        &cache,
        inputs::transport(),
    )?)
}

use crate::config::{Config, Settings, SettingsExt, config_file};
use crate::dirs;
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg_nix_build::{Installable, LocalFlake, ResolvedInstallable};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// Upstream identities from evaluation. No output has been built or installed.
#[derive(Debug, serde::Serialize)]
pub struct Resolution {
    pub attribute: String,
    pub system: String,
    pub drv_path: String,
    pub outputs: BTreeMap<String, String>,
    pub derivations: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub enum Target {
    Package,
    DevShell,
    App,
}

fn system() -> Result<&'static str> {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => Ok("x86_64-linux"),
        ("aarch64", "linux") => Ok("aarch64-linux"),
        ("x86_64", "macos") => Ok("x86_64-darwin"),
        ("aarch64", "macos") => Ok("aarch64-darwin"),
        (arch, os) => Err(eyre!("unsupported flake host {arch}-{os}")),
    }
}

/// Evaluate a trusted local flake on the blocking pool. This never writes
/// either project lockfile, initializes a store, or invokes project code.
pub async fn resolve(config: Arc<Config>, reference: String, target: Target) -> Result<Resolution> {
    evaluate(config, reference, target, |resolved, system, _, _| {
        let plan = resolved.closure;
        Ok(Resolution {
            program: resolved.program,
            outputs: plan.outputs().clone(),
            attribute: plan.attribute,
            system: system.to_string(),
            drv_path: plan.drv_path,
            derivations: plan.derivations.len(),
        })
    })
    .await
}

async fn evaluate<T: Send + 'static>(
    config: Arc<Config>,
    reference: String,
    target: Target,
    finish: impl FnOnce(ResolvedInstallable, &str, &project::Project, &LocalFlake) -> Result<T>
    + Send
    + 'static,
) -> Result<T> {
    Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
    ensure!(
        !Settings::safe_mode(),
        "flake resolution is disabled in safe mode"
    );
    tokio::task::spawn_blocking(move || {
        let (path, output) = reference.split_once('#').unwrap_or((&reference, ""));
        let explicit = path.strip_prefix("path:");
        let path = explicit.unwrap_or(path);
        ensure!(
            !path.contains('?')
                && !output.contains('#')
                && !output.chars().any(char::is_control)
                && (explicit.is_none() || !path.is_empty()),
            "expected a local flake directory with an optional #name"
        );
        let dir = Path::new(if path.is_empty() { "." } else { path });
        let project = project::Project::discover(dir, explicit.is_some(), |root| {
            ensure!(
                config_file::is_project_dir_trusted(&config, root),
                "untrusted flake project at {}. Review the project, then {}",
                root.display(),
                config_file::project_dir_trust_hint(root)
            );
            Ok(())
        })?;
        let system = system()?;
        let flake_dir = project
            .flake_dir
            .to_str()
            .ok_or_else(|| eyre!("the flake directory must be valid UTF-8"))?;
        let root = LocalFlake::snapshot_at_with_gitlinks(
            &project.root,
            flake_dir,
            |path| project.includes(path),
            &project.gitlinks,
        )
        .wrap_err("snapshotting the local flake")?;
        let root = match project.repository.as_ref() {
            Some(repo) => revision::attach(repo, root, &project.gitlinks, project.replaced_gitlink)
                .wrap_err("checking the flake's Git revision")?,
            None => root,
        };
        let cache_dir = dirs::CACHE.join("nix-inputs");
        ensure!(
            super::roots::outside_project(&project.root, &cache_dir)?,
            "the flake input cache must be outside the project"
        );
        let cache = cache::Cache::new(cache_dir)?;
        let inputs = inputs::fetch(&root, &cache).wrap_err("verifying locked flake inputs")?;
        let selection = match target {
            Target::Package => {
                Installable::Package(if output.is_empty() { "default" } else { output })
            }
            Target::App => Installable::App((!output.is_empty()).then_some(output)),
            Target::DevShell => Installable::DevShell((!output.is_empty()).then_some(output)),
        };
        let resolved = root.resolve_installable(&inputs, system, selection)?;
        if !resolved.ignored_nix_config.is_empty() {
            warn!(
                "Ignored untrusted flake settings {}",
                resolved.ignored_nix_config.join(", ")
            );
        }
        drop(inputs);
        finish(resolved, system, &project, &root)
    })
    .await?
}
