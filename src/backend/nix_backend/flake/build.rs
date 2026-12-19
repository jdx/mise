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
mod app;
#[cfg(target_os = "linux")]
pub(super) use app::sandbox_program;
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
    // Trees the evaluation fetched for this selection, planned with it.
    fetched: &'a super::fetches::Fetches<'a>,
}

#[cfg(not(target_os = "linux"))]
pub(super) type Local<'a> = &'a LocalFlake;

/// Whether a missing output may be fetched or built locally, as Nix does by
/// default: Linux only, unless --no-build or `nix.local_builds = false`.
pub fn local_builds_enabled(no_build: bool) -> bool {
    cfg!(target_os = "linux") && !no_build && Settings::get().nix.local_builds
}

/// Why a cache miss cannot fall back to a local build.
pub(super) fn no_local_builds_reason() -> &'static str {
    if cfg!(target_os = "linux") {
        "local builds are disabled by --no-build or nix.local_builds = false"
    } else {
        "local builds require Linux"
    }
}

/// Host settings and explicit approvals for one package or app build.
#[derive(Default)]
pub struct BuildOptions {
    /// Build what the signed cache lacks in the sandbox and download uncached
    /// fixed outputs by hash. See [local_builds_enabled].
    pub build_local: bool,
    pub allow_shallow_git: Vec<String>,
    pub public_go_module: Vec<String>,
    pub public_go_sum: Option<String>,
    pub go_vendor: Option<String>,
    pub go_toolchain: Option<String>,
}

impl BuildOptions {
    fn validate(&self) -> Result<()> {
        let enabled = self.build_local && cfg!(target_os = "linux");
        if !self.allow_shallow_git.is_empty() {
            ensure!(
                enabled,
                "--allow-shallow-git requires local builds on Linux, without --no-build"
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
            "--public-go-module requires local builds on Linux, without --no-build"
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
                "--go-vendor and --go-toolchain require each other and local builds on Linux, without --no-build"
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
    options: BuildOptions,
) -> Result<PathBuf> {
    with_selection(
        config,
        request,
        Target::Package,
        options,
        move |resolved, root, local| {
            let name = select(resolved, output.as_deref())?;
            realize(
                resolved,
                name,
                root.path(),
                &Client::default(),
                Settings::get().offline(),
                local,
                runtime::transport(),
            )
            .wrap_err_with(|| format!("realizing {} output {name}", resolved.closure.attribute))
        },
    )
    .await
}

pub(super) async fn with_selection<T: Send + 'static>(
    config: Arc<Config>,
    request: super::Request,
    target: Target,
    mut options: BuildOptions,
    finish: impl FnOnce(&ResolvedInstallable, &NixRoot, Option<Local<'_>>) -> Result<T> + Send + 'static,
) -> Result<T> {
    options.validate()?;
    let build_local = options.build_local;
    let grants = std::mem::take(&mut options.allow_shallow_git);
    #[cfg(target_os = "linux")]
    let grant_count = grants.len();
    evaluate_with_trees(
        config,
        request,
        target,
        grants,
        #[cfg(target_os = "linux")]
        move |root| go::Approvals::for_snapshot(root, options),
        #[cfg(not(target_os = "linux"))]
        |_| Ok(()),
        move |selection, _, project, flake, fetched, go| {
            #[cfg(not(target_os = "linux"))]
            let _ = (fetched, go);
            #[cfg(target_os = "linux")]
            let trees = selection.build_trees(grant_count)?;
            let root = NixRoot::for_project(&project.root)?;
            finish(
                selection.resolved(),
                &root,
                #[cfg(target_os = "linux")]
                build_local.then_some(Local {
                    snapshot: flake,
                    project: &project.root,
                    data: &crate::dirs::DATA,
                    go: go.as_ref(),
                    trees: trees.as_ref(),
                    fetched,
                }),
                #[cfg(not(target_os = "linux"))]
                build_local.then_some(flake),
            )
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
    fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<PathBuf> {
    let (_, path) = stage(
        resolved,
        output::Purpose::Build(name),
        root,
        client,
        offline,
        local,
        fetch,
    )?;
    Ok(path)
}

// A build publishes a durable prefix. A run gets a private copy that
// stays leased until the selected program has exited.
pub(super) fn stage<R: Read>(
    resolved: &ResolvedInstallable,
    purpose: output::Purpose<'_>,
    root: &Path,
    client: &Client,
    offline: bool,
    local: Option<Local<'_>>,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<(output::Prefix, PathBuf)> {
    let name = match purpose {
        output::Purpose::Build(name) => name,
        output::Purpose::Run(app) => app.output(),
    };
    let logical = &resolved.closure.outputs()[name];
    #[cfg(target_os = "linux")]
    let prepared = local
        .as_ref()
        .map(|policy| policy.prepare(resolved, name))
        .transpose()?;
    let (dir, path) = output::stage(
        resolved,
        purpose,
        root,
        client,
        if offline && local.is_some() && cfg!(target_os = "linux") {
            output::Lookup::LocalOffline
        } else {
            output::Lookup::signed(offline)
        },
        &mut fetch,
    )
    .map_err(|err| super::super::roots::hint_short_root(err, root))?;
    if let Some(path) = path {
        return Ok((dir, path));
    }
    let policy = local.ok_or_else(|| {
        eyre!(
            "{logical} is missing from the signed Nix cache, and {}",
            no_local_builds_reason()
        )
    })?;
    #[cfg(target_os = "linux")]
    {
        let report = policy.realize(
            prepared.expect("local policy checked above"),
            root,
            client,
            &dir,
            offline,
            (fetch, go::get),
        )?;
        let mut dir = dir;
        let path = match purpose {
            output::Purpose::Run(app) => app.path(&report, &dir.path.join("r"))?,
            output::Purpose::Build(_) => {
                let selected = output::selected(&report, logical)?;
                dir.retain(logical)?;
                selected
            }
        };
        Ok((dir, path))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (policy, dir);
        eyre::bail!("local builds require Linux")
    }
}

#[cfg(test)]
mod tests;
