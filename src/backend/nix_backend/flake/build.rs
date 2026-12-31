//! Explicit package realization against the current evaluation and trust keys.
use super::super::{roots::NixRoot, status};
use super::{Config, Selection, Settings, SettingsExt, Target, evaluate_with_trees};
use super::{asked, output, runtime};
use jdix_lib::nix::Client;
use jdix_nix_build::{LocalFlake, ResolvedInstallable};
use jdx_err::{Result, WrapErr, ensure, err};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(target_os = "linux")]
mod app;
#[cfg(target_os = "linux")]
pub(super) use app::sandbox_program;
pub(super) mod go;
mod local;
pub(in super::super) mod tool;

#[derive(Clone, Copy)]
pub(super) struct Local<'a> {
    pub(super) snapshot: &'a LocalFlake,
    pub(super) project: &'a Path,
    // Below `project`.
    pub(super) flake_dir: &'a [u8],
    pub(super) data: &'a Path,
    pub(super) go: Option<&'a go::Approvals>,
    pub(super) trees: Option<&'a jdix_nix_build::ShallowGitSources<'a>>,
    // Trees the evaluation fetched for this selection, planned with it.
    pub(super) fetched: &'a super::fetches::Fetches<'a>,
    // Where the locked inputs are, for a build that uses one.
    pub(super) cache: &'a super::cache::Cache,
}

/// Whether a missing output may be fetched or built locally, as Nix does by
/// default, unless --no-build or `nix.local_builds = false`. Builds run in
/// Bubblewrap on Linux and under Seatbelt on macOS.
pub fn local_builds_enabled(no_build: bool) -> bool {
    !no_build && Settings::get().nix.local_builds
}

/// Why a cache miss cannot fall back to a local build.
pub(super) fn no_local_builds_reason() -> &'static str {
    "local builds are disabled by --no-build or nix.local_builds = false"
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
        let enabled = self.build_local;
        if !self.allow_shallow_git.is_empty() {
            ensure!(
                enabled,
                "--allow-shallow-git requires local builds, without --no-build"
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
            "--public-go-module requires local builds, without --no-build"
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
            // Vendoring runs the signed Go toolchain in the Linux sandbox.
            ensure!(
                cfg!(target_os = "linux"),
                "--go-vendor and --go-toolchain require Linux"
            );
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

/// Return the published local object, never its logical /nix/store identity,
/// the root to clean with [clean_builds] once the caller is done with it, and a
/// hold on that root to drop before then.
pub async fn build(
    config: Arc<Config>,
    request: super::Request,
    output: Option<String>,
    options: BuildOptions,
) -> Result<(PathBuf, Option<PathBuf>, std::fs::File)> {
    with_selection(
        config,
        request,
        Target::Package,
        options,
        move |resolved, root, local| {
            let name = select(resolved, output.as_deref())?;
            realize_held((resolved, name), root.path(), local)
        },
    )
    .await
}

/// Build or download `name` of `resolved`, for the result of [build].
fn realize_held(
    (resolved, name): (&ResolvedInstallable, &str),
    root: &Path,
    local: Option<Local<'_>>,
) -> Result<(PathBuf, Option<PathBuf>, std::fs::File)> {
    let preparing = status::phase("preparing the package");
    let path = realize(
        resolved,
        name,
        root,
        &Client::default(),
        Settings::get().offline(),
        local,
        runtime::transport(),
    )
    .wrap_err_with(|| format!("realizing {} output {name}", resolved.closure.attribute))?;
    preparing.finish();
    // Without a fresh record, cleanup could remove what was just built.
    let cleanup = match keep_build(&path, None) {
        Ok(()) => Some(root.to_owned()),
        Err(err) => {
            debug!("not recording use of {}: {err:#}", path.display());
            None
        }
    };
    // Taken while the build's own lease still keeps cleanup out.
    let held = output::builds::hold(root).wrap_err("locking the Nix root")?;
    Ok((path, cleanup, held))
}

/// Where `-o path` makes its link: see [`output::builds::link_location`].
pub fn link_location(path: &Path) -> std::io::Result<PathBuf> {
    output::builds::link_location(path)
}

/// Remove build outputs in `root` that have gone unused. Call only after
/// [build] returns, as cleanup needs the root to itself.
pub fn clean_builds(root: &Path) {
    output::builds::auto_collect(root);
}

/// Record that the build output at `path`, `<root>/<id>/r/<name>`, was used,
/// and that `link` will point at it, so automatic cleanup keeps it.
pub fn keep_build(path: &Path, link: Option<&Path>) -> Result<()> {
    match path.ancestors().nth(2) {
        Some(prefix) => output::builds::keep(prefix, link),
        None => Ok(()),
    }
}

/// [keep_build] for a tool with this link in `installs`, the folder of all installed tools.
pub(in super::super) fn keep_tool(path: &Path, link: &Path, installs: &Path) -> Result<()> {
    match path.ancestors().nth(2) {
        Some(prefix) => output::builds::keep_in(prefix, Some(link), Some(installs)),
        None => Ok(()),
    }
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
    let grant_count = grants.len();
    // A build has either Go modules or shallow Git trees.
    let public = (build_local && grants.is_empty()).then(|| Arc::clone(&config));
    evaluate_with_trees(
        config,
        request,
        target,
        false,
        grants,
        move |root| {
            let approvals = go::Approvals::for_snapshot(root, options)?;
            Ok(approvals.or_else(|| public.map(go::Approvals::for_flake)))
        },
        move |selection, _, project, flake, (fetched, cache), go| {
            let trees = selection.build_trees(grant_count)?;
            if matches!(target, Target::App) {
                runtime::note_uses(&NixRoot::peek()?, &selection.resolved().closure);
                output::builds::clean(Some(flake.nar_hash()));
            }
            let root = NixRoot::for_project(&project.root)?;
            finish(
                selection.resolved(),
                &root,
                build_local.then_some(Local {
                    snapshot: flake,
                    project: &project.root,
                    flake_dir: project.flake_bytes(),
                    data: &crate::dirs::DATA,
                    go: go.as_ref(),
                    trees: trees.as_ref(),
                    fetched,
                    cache,
                }),
            )
        },
    )
    .await
}

impl Selection {
    // Check before opening the output cache, including fully signed hits.
    fn build_trees(&self, count: usize) -> Result<Option<jdix_nix_build::ShallowGitSources<'_>>> {
        match self {
            Self::Plain(..) if count == 0 => Ok(None),
            Self::Git(answer) if count > 0 && answer.pins().count() == count => {
                Ok(Some(answer.sources()?))
            }
            _ => Err(err!(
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
            err!(
                "no default output for {}. Select --output from [{}]",
                resolved.closure.attribute,
                available()
            )
        })?;
    outputs
        .get_key_value(name)
        .map(|(name, _)| name.as_str())
        .ok_or_else(|| {
            err!(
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
    fetch: impl Fn(&str) -> io::Result<R> + Sync,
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
    fetch: impl Fn(&str) -> io::Result<R> + Sync,
) -> Result<(output::Prefix, PathBuf)> {
    let name = match purpose {
        output::Purpose::Build(name) => name,
        output::Purpose::Run(app) => app.output(),
    };
    let logical = &resolved.closure.outputs()[name];
    let prepared = local
        .as_ref()
        .map(|policy| policy.prepare(resolved, name))
        .transpose()?;
    let asked = asked::Asked::default();
    let look = |lookup| {
        output::stage(resolved, purpose, root, client, lookup, |key: &str| {
            asked.fetch(key, &fetch)
        })
        .map_err(|err| super::super::roots::hint_short_root(err, root))
    };
    let (found, unanswered) = asked.run(|| {
        look(if offline && local.is_some() {
            output::Lookup::LocalOffline
        } else {
            output::Lookup::signed(offline)
        })
    });
    let (found, no_answer) = match (found, local) {
        (Err(err), Some(policy)) if unanswered => {
            let err = policy.finished(root, (resolved, name), err)?;
            // As with --offline from here on: no request, and no new build.
            (look(output::Lookup::LocalOffline), Some(err))
        }
        (found, _) => (found, None),
    };
    let offline = offline || no_answer.is_some();
    let (dir, path) = found?;
    if let Some(path) = path {
        return Ok((dir, path));
    }
    let policy = local.ok_or_else(|| {
        err!(
            "{logical} is missing from the signed Nix cache, and {}",
            no_local_builds_reason()
        )
    })?;
    let prepared = prepared.expect("local policy checked above");
    let modules = go::transport(policy.go);
    let built = match purpose {
        output::Purpose::Run(app) => policy
            .realize(prepared, root, client, &dir, offline, (fetch, modules))
            .and_then(|report| Ok(app.path(&report, &dir.path.join("r"))?))
            .map(|path| (dir, path)),
        output::Purpose::Build(_) => {
            policy.realize_build(prepared, root, client, dir, offline, (fetch, modules))
        }
    };
    match no_answer {
        Some(err) => asked::instead(logical, &err, built),
        None => built,
    }
}

#[cfg(test)]
mod tests;
