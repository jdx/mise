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

#[cfg(target_os = "linux")]
mod local;

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(super) struct Local<'a> {
    snapshot: &'a LocalFlake,
    project: &'a Path,
    data: &'a Path,
}

#[cfg(not(target_os = "linux"))]
pub(super) type Local<'a> = &'a LocalFlake;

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
                #[cfg(target_os = "linux")]
                build_local.then_some(Local {
                    snapshot: flake,
                    project: &project.root,
                    data: &crate::dirs::DATA,
                }),
                #[cfg(not(target_os = "linux"))]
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
    local: Option<Local<'_>>,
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
    let (dir, path) = output::stage(
        resolved,
        name,
        root,
        client,
        if offline && local.is_some() && cfg!(target_os = "linux") {
            output::Lookup::LocalOffline
        } else {
            output::Lookup::signed(offline)
        },
        &mut fetch,
        |report, _| validate(report),
    )?;
    let path = match path {
        Some(path) => path,
        None => {
            let policy = local.ok_or_else(|| eyre!("{logical} is missing from the signed Nix cache. On Linux, review the builder before opting in with --build-local"))?;
            #[cfg(target_os = "linux")]
            {
                ensure!(name == "out", "local replay requires the out output");
                let report = policy.realize(resolved, root, client, &dir, offline, fetch)?;
                validate(&report)?
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = policy;
                eyre::bail!("--build-local requires Linux");
            }
        }
    };
    dir.retain(logical)?;
    Ok(path)
}

#[cfg(test)]
mod tests;
