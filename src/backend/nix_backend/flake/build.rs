//! Explicit package realization against the current evaluation and trust keys.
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
mod go;
#[cfg(target_os = "linux")]
mod local;

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(super) struct Local<'a> {
    snapshot: &'a LocalFlake,
    project: &'a Path,
    data: &'a Path,
    go: Option<&'a go::Approvals>,
    dependencies: &'a std::collections::BTreeSet<String>,
}

#[cfg(not(target_os = "linux"))]
pub(super) type Local<'a> = &'a LocalFlake;

/// Return the published local object, never its logical /nix/store identity.
pub async fn build(
    config: Arc<Config>,
    request: super::Request,
    output: Option<String>,
    build_local: bool,
    public_go_module: Vec<String>,
    build_dependency: Vec<String>,
) -> Result<PathBuf> {
    ensure!(
        public_go_module.is_empty() || (build_local && cfg!(target_os = "linux")),
        "--public-go-module requires --build-local on Linux"
    );
    #[cfg(target_os = "linux")]
    let go = go::Approvals::new(&public_go_module)?;
    ensure!(
        build_dependency.is_empty() || (build_local && cfg!(target_os = "linux")),
        "--build-dependency requires --build-local on Linux"
    );
    #[cfg(target_os = "linux")]
    let dependencies = build_dependency
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    evaluate(
        config,
        request,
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
                    go: go.as_ref(),
                    dependencies: &dependencies,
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
    let name = requested
        .or(resolved.closure.output_name.as_deref())
        .ok_or_else(|| {
            eyre!(
                "no default output for {}. Select --output from [{}]",
                resolved.closure.attribute,
                available()
            )
        })?;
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
    let (dir, path) = output::stage(
        resolved,
        output::Purpose::Build(name),
        root,
        client,
        if offline && local.is_some() && cfg!(target_os = "linux") {
            output::Lookup::LocalOffline
        } else {
            output::Lookup::signed(offline)
        },
        &mut fetch,
    )?;
    if let Some(path) = path {
        return Ok(path);
    }
    let policy = local.ok_or_else(|| eyre!("{logical} is missing from the signed Nix cache. On Linux, review the builder before opting in with --build-local"))?;
    #[cfg(target_os = "linux")]
    {
        let report = policy.realize((resolved, name), root, client, &dir, offline, fetch)?;
        let path = output::selected(&report, logical)?;
        let mut dir = dir;
        dir.retain(logical)?;
        Ok(path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (policy, dir);
        eyre::bail!("--build-local requires Linux")
    }
}

#[cfg(test)]
mod tests;
