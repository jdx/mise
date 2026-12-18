//! Explicit package realization against the current evaluation and trust keys.
use super::super::roots::NixRoot;
#[cfg(target_os = "linux")]
use super::Selection;
use super::{Config, Settings, SettingsExt, Target, evaluate_with_trees};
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
    trees: Option<&'a mise_pkg_nix_build::ShallowGitSources<'a>>,
    dependencies: &'a std::collections::BTreeSet<String>,
}

#[cfg(not(target_os = "linux"))]
pub(super) type Local<'a> = &'a LocalFlake;

/// Explicit host approvals for a single package build.
#[derive(Default)]
pub struct BuildOptions {
    pub build_local: bool,
    pub allow_shallow_git: Vec<String>,
    pub public_go_module: Vec<String>,
    pub public_go_sum: Option<String>,
    pub build_dependency: Vec<String>,
    pub go_vendor: Option<String>,
    pub go_toolchain: Option<String>,
}

impl BuildOptions {
    fn validate(&self) -> Result<()> {
        let enabled = self.build_local && cfg!(target_os = "linux");
        if !self.allow_shallow_git.is_empty() {
            ensure!(
                enabled,
                "--allow-shallow-git requires --build-local on Linux"
            );
            ensure!(
                self.public_go_module.is_empty()
                    && self.public_go_sum.is_none()
                    && self.go_vendor.is_none()
                    && self.go_toolchain.is_none(),
                "--allow-shallow-git cannot be combined with Go module or vendor approvals"
            );
        }
        ensure!(
            self.public_go_module.is_empty() || enabled,
            "--public-go-module requires --build-local on Linux"
        );
        ensure!(
            self.build_dependency.is_empty() || enabled,
            "--build-dependency requires --build-local on Linux"
        );
        if let Some(digest) = &self.public_go_sum {
            ensure!(
                self.go_vendor.is_some() && self.public_go_module.is_empty(),
                "--public-go-sum requires --go-vendor and cannot be combined with --public-go-module"
            );
            ensure!(
                digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
                "--public-go-sum requires a reviewed SHA-256 digest (64 hex digits)"
            );
        }
        if self.go_vendor.is_some() || self.go_toolchain.is_some() {
            ensure!(
                enabled && self.go_vendor.is_some() && self.go_toolchain.is_some(),
                "--go-vendor and --go-toolchain require each other and --build-local on Linux"
            );
            ensure!(
                !self.public_go_module.is_empty() || self.public_go_sum.is_some(),
                "--go-vendor requires --public-go-module approvals or a reviewed --public-go-sum"
            );
        }
        Ok(())
    }
}

/// Return the published local object, never its logical /nix/store identity.
pub async fn build(
    config: Arc<Config>,
    request: super::Request,
    output: Option<String>,
    mut options: BuildOptions,
) -> Result<PathBuf> {
    options.validate()?;
    let build_local = options.build_local;
    let dependencies = std::mem::take(&mut options.build_dependency)
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    let grants = std::mem::take(&mut options.allow_shallow_git);
    #[cfg(target_os = "linux")]
    let grant_count = grants.len();
    evaluate_with_trees(
        config,
        request,
        Target::Package,
        grants,
        #[cfg(target_os = "linux")]
        move |root| go::Approvals::for_snapshot(root, options),
        #[cfg(not(target_os = "linux"))]
        |_| Ok(()),
        move |selection, _, project, flake, go| {
            #[cfg(not(target_os = "linux"))]
            let _ = (go, dependencies);
            #[cfg(target_os = "linux")]
            let trees = selection.build_trees(grant_count)?;
            let resolved = selection.resolved();
            let name = select(resolved, output.as_deref())?;
            let root = NixRoot::for_project(&project.root)?;
            realize(
                resolved,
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
                    trees: trees.as_ref(),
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

#[cfg(target_os = "linux")]
impl Selection {
    // Check before opening the output cache, including fully signed hits.
    fn build_trees(
        &self,
        count: usize,
    ) -> Result<Option<mise_pkg_nix_build::ShallowGitSources<'_>>> {
        match self {
            Self::Plain(_) if count == 0 => Ok(None),
            Self::Git(answer) if count > 0 && answer.pins().count() == count => {
                Ok(Some(answer.sources()?))
            }
            _ => Err(eyre!(
                "--allow-shallow-git must match exactly the trees demanded by this build"
            )),
        }
    }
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
    #[cfg(target_os = "linux")]
    let vendor = if let Some(policy) = local
        && let Some(go) = policy.go
    {
        go.vendor_request(policy.snapshot, (&resolved.closure, name))?
    } else {
        None
    };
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
        let report = policy.realize(
            (resolved, name, vendor),
            root,
            client,
            &dir,
            offline,
            (fetch, go::get),
        )?;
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
