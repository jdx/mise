//! Explicit package realization. Cache metadata can only authorize a fresh
//! relocation after replay against the current evaluation and trust keys.
use super::super::roots::NixRoot;
use super::{Config, Settings, SettingsExt, Target, evaluate};
use super::{output, runtime};
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::Client;
use mise_pkg_nix_build::{LocalFlake, ResolvedInstallable};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Return the published local object, never its logical /nix/store identity.
pub async fn build(
    config: Arc<Config>,
    reference: String,
    output: Option<String>,
    build_local: bool,
) -> Result<PathBuf> {
    evaluate(
        config,
        reference,
        Target::Package,
        move |resolved, _, project, flake| {
            let name = select(&resolved, output.as_deref())?;
            let root = NixRoot::for_project(&project.root)?;
            realize(
                &resolved,
                name,
                root.path(),
                &Client::default(),
                Settings::get().offline(),
                build_local.then_some(flake),
                runtime::transport(),
            )
            .wrap_err_with(|| format!("realizing {} output {name}", resolved.closure.attribute))
        },
    )
    .await
}

fn select<'a>(resolved: &'a ResolvedInstallable, requested: Option<&str>) -> Result<&'a str> {
    let outputs = resolved.closure.outputs();
    let available = || outputs.keys().cloned().collect::<Vec<_>>().join(", ");
    if requested.is_none() && outputs.len() == 1 {
        return Ok(outputs.first_key_value().unwrap().0);
    }
    let name = requested.unwrap_or("out");
    outputs
        .get_key_value(name)
        .map(|(name, _)| name.as_str())
        .ok_or_else(|| {
            eyre!(
                "no output {name:?} for {}. Select --output from [{}]",
                resolved.closure.attribute,
                available()
            )
        })
}

pub(super) fn realize<R: Read>(
    resolved: &ResolvedInstallable,
    name: &str,
    root: &Path,
    client: &Client,
    offline: bool,
    local: Option<&LocalFlake>,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<PathBuf> {
    let logical = &resolved.closure.outputs()[name];
    let validate = |report: &mise_pkg::nix::Report| {
        let selected = report
            .objects
            .first()
            .ok_or_else(|| eyre!("empty package closure"))?;
        ensure!(
            selected.source.store_path == *logical,
            "unexpected Nix package output"
        );
        Ok(selected.path.clone())
    };
    let (dir, path) = match output::stage(
        resolved,
        name,
        root,
        client,
        offline,
        &mut fetch,
        |report, _| validate(report),
    )? {
        Some(hit) => hit,
        None => {
            let flake = local.ok_or_else(|| eyre!("{logical} is missing from the signed Nix cache. On Linux, review the builder before opting in with --build-local"))?;
            let dir = output::Prefix::new(root)?;
            let report = build_missing(flake, resolved, name, client, &dir, fetch)?;
            let path = validate(&report)?;
            (dir, path)
        }
    };
    dir.retain(logical)?;
    Ok(path)
}

#[cfg(not(target_os = "linux"))]
fn build_missing<R: Read>(
    _: &LocalFlake,
    _: &ResolvedInstallable,
    _: &str,
    _: &Client,
    _: &output::Prefix,
    _: impl FnMut(&str) -> io::Result<R>,
) -> Result<mise_pkg::nix::Report> {
    eyre::bail!("--build-local requires Linux")
}

// Called only after a confirmed root miss. Keep local objects out of
// the signed runtime store and release its writer lock before execution.
#[cfg(target_os = "linux")]
fn build_missing<R: Read>(
    flake: &LocalFlake,
    resolved: &ResolvedInstallable,
    name: &str,
    client: &Client,
    dir: &output::Prefix,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<mise_pkg::nix::Report> {
    use mise_pkg_nix_build::{BuildCache, SandboxCheck, check_sandbox};
    ensure!(
        check_sandbox()? == SandboxCheck::Verified,
        "could not verify the Linux build sandbox"
    );
    let prefix = dir.path.join("r");
    runtime::private_dir(&prefix)?;
    let work = output::Prefix::new(&dir.path)?;
    let store = work.path.join("store");
    let builds = work.path.join("builds");
    runtime::private_dir(&store)?;
    runtime::private_dir(&builds)?;
    let closure = &resolved.closure;
    let missing = mise_pkg::narinfo_path(&closure.outputs()[name])
        .ok_or_else(|| eyre!("invalid output path"))?;
    let plan = flake
        .plan(closure, name, client, &store, &builds, |key| {
            if key == missing {
                return Err(io::ErrorKind::NotFound.into());
            }
            // No other miss may authorize another builder or upstream fetch.
            fetch(key).map_err(io::Error::other)
        })
        .wrap_err("planning a local build with signed dependencies")?;
    ensure!(
        plan.builds() == [closure.drv_path.as_str()] && plan.fetches().is_empty(),
        "only the selected package may be built locally"
    );
    let report = plan.execute_trusted(
        &mut BuildCache::default(),
        |_| -> io::Result<io::Empty> { Err(io::Error::other("upstream downloads are disabled")) },
        &prefix,
        &prefix,
    )?;
    Ok(report.relocation)
}

#[cfg(test)]
mod tests;
