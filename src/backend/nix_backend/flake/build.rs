//! Explicit package realization. Cache metadata can only authorize a fresh
//! relocation after replay against the current evaluation and trust keys.
use super::super::roots::NixRoot;
use super::{Config, Settings, SettingsExt, Target, evaluate};
use super::{output, runtime};
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::Client;
use mise_pkg_nix_build::ResolvedInstallable;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Return the published local object, never its logical /nix/store identity.
pub async fn build(
    config: Arc<Config>,
    reference: String,
    output: Option<String>,
) -> Result<PathBuf> {
    evaluate(
        config,
        reference,
        Target::Package,
        move |resolved, _, project, _| {
            let name = select(&resolved, output.as_deref())?;
            let root = NixRoot::for_project(&project.root)?;
            realize(
                &resolved,
                name,
                root.path(),
                &Client::default(),
                Settings::get().offline(),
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
    fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<PathBuf> {
    let logical = &resolved.closure.outputs()[name];
    let (dir, path) = output::stage(resolved, name, root, client, offline, fetch, |report, _| {
        let selected = report
            .objects
            .first()
            .ok_or_else(|| eyre!("empty package closure"))?;
        ensure!(
            selected.source.store_path == *logical,
            "unexpected Nix package output"
        );
        Ok(selected.path.clone())
    })?;
    dir.retain(logical)?;
    Ok(path)
}

#[cfg(test)]
mod tests;
