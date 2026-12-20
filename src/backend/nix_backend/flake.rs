//! Explicit resolution of a local flake. The project is its own source of
//! truth. Only verified external inputs go into the shared cache.
mod build;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod builder_fixture;
mod cache;
mod develop;
mod fetches;
mod generation;
#[cfg(target_os = "linux")]
mod imports;
mod inputs;
mod output;
mod project;
mod revision;
mod run;
mod runtime;
mod shallow;

pub use build::{BuildOptions, build, local_builds_enabled};
pub use develop::{DevelopOptions, FlakeLayer, GoApprovals, develop, prepare_layer};
#[cfg(target_os = "linux")]
pub use run::cleanup::maybe_reap_workers;
pub use run::run;
pub use runtime::{close_system_store, reopen_system_store, system_store_closed};

pub(super) fn fetch_pinned(lock: &str) -> Result<mise_pkg_nix_build::FetchedSources> {
    let root = dirs::CACHE.join("nix-inputs");
    ensure!(root.is_absolute(), "expected an absolute Nix input cache");
    let cache = cache::Cache::new(root)?;
    inputs::fetch_pinned(lock, &cache, Settings::get().offline())
}

use crate::config::{Config, Settings, SettingsExt, config_file};
use crate::dirs;
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg_nix_build::{
    ClosureProfile, Installable, LocalFlake, ResolvedInstallable, ShallowGitResolution,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// Command-line selection and the only allowed generated inputs.
pub struct Request {
    pub reference: String,
    pub large_eval: bool,
    pub build_import: Vec<String>,
    /// Download sources the evaluated code locks itself. Off with
    /// --no-build or `nix.local_builds = false`: recorded fetches still
    /// replay, and anything else fails.
    pub downloads: bool,
    /// Ask on a terminal to trust an untrusted project, as for a flake the
    /// command line names with `--flake`.
    pub prompt_trust: bool,
}

/// Logical identities from evaluation. The selection itself is not built.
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

fn valid_import(input: &str) -> bool {
    let Some((drv, output)) = input.split_once('^') else {
        return false;
    };
    let valid = |name: &str| {
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c))
    };
    mise_pkg::narinfo_path(drv).is_some()
        && drv
            .split_once('-')
            .and_then(|(_, name)| name.strip_suffix(".drv"))
            .is_some_and(valid)
        && valid(output)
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

// Keep the verified archives alive until a local build has consumed them.
enum Selection {
    Plain(ResolvedInstallable),
    Git(ShallowGitResolution),
}

impl Selection {
    fn resolved(&self) -> &ResolvedInstallable {
        match self {
            Self::Plain(result) => result,
            Self::Git(result) => &result.resolved,
        }
    }

    fn into_resolved(self) -> ResolvedInstallable {
        match self {
            Self::Plain(result) => result,
            Self::Git(result) => result.resolved,
        }
    }
}

/// Evaluate a trusted local flake. Builders can only run for explicitly
/// approved generated imports. No project lockfiles are written.
pub async fn resolve(
    config: Arc<Config>,
    request: Request,
    target: Target,
    allow_shallow_git: Vec<String>,
) -> Result<Resolution> {
    evaluate_with_trees(
        config,
        request,
        target,
        allow_shallow_git,
        |_| Ok(()),
        |selection, system, _, _, _, ()| {
            let resolved = selection.into_resolved();
            let plan = resolved.closure;
            Ok(Resolution {
                program: resolved.program,
                outputs: plan.outputs().clone(),
                attribute: plan.attribute,
                system: system.to_string(),
                drv_path: plan.drv_path,
                derivations: plan.derivations.len(),
            })
        },
    )
    .await
}

/// Ask to trust `root` as `mise trust` would. Only outside paranoid mode,
/// where trusting the directory is enough. The prompt says that the grant is
/// the same one, which also covers the directory's mise config and tasks.
fn trust_on_prompt(root: &Path) -> Result<bool> {
    use crate::ui::prompt::{self, Confirmation};
    use crate::ui::style;
    if Settings::get().paranoid.config() {
        return Ok(false);
    }
    let answer = prompt::confirm(format!(
        "{} runs the stdenv setup of the flake in {path}, in a sandbox, and puts its \
         development shell in this command's environment. Trust {path}, as `mise trust` \
         does? That also trusts its mise config files and tasks.",
        style::eyellow("mise"),
        path = style::epath(root)
    ))?;
    if answer != Confirmation::Yes {
        return Ok(false);
    }
    config_file::trust(root)?;
    Ok(true)
}

/// What a hook approval pins: the hook and stdenv's functions, which the hook
/// can call and the launch defines before it. Each is length-prefixed, so
/// moving text from one into the other changes the digest.
fn hook_digest(hook: &str, functions: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut sha = Sha256::new();
    sha.update(b"mise flake hook v1\0");
    for part in [hook, functions] {
        sha.update((part.len() as u64).to_le_bytes());
        sha.update(part.as_bytes());
    }
    hex::encode(sha.finalize())
}

/// Approve running `hook`, the shell hook of `attribute` in the flake
/// directory `dir`, on the host with stdenv's `functions`: the second trust
/// step, after evaluation. Trusting the directory covers its sandboxed setup
/// but not this. A recorded approval covers only this attribute of this
/// flake, with this exact hook and these functions: a change to either asks
/// again. It is asked on a terminal, showing the hook's size and digest, and
/// the `yes` setting never answers it.
pub fn approve_hook(dir: &Path, attribute: &str, hook: &str, functions: &str) -> Result<()> {
    use crate::ui::prompt::{self, Confirmation};
    use crate::ui::style;
    use sha2::{Digest, Sha256};
    let digest = hook_digest(hook, functions);
    let dir = dir.canonicalize()?;
    let mut identity = dir.as_os_str().as_encoded_bytes().to_vec();
    identity.push(0);
    identity.extend_from_slice(attribute.as_bytes());
    let records = crate::dirs::STATE.join("flake-hooks");
    let record = records.join(hex::encode(Sha256::digest(&identity)));
    let recorded = std::fs::read_to_string(&record).ok();
    if recorded.as_deref().map(str::trim) == Some(digest.as_str()) {
        return Ok(());
    }
    let changed = if recorded.is_some() {
        ", changed since you approved it"
    } else {
        ""
    };
    let answer = prompt::confirm(format!(
        "The shellHook of {path}#{attribute} runs on this host with your permissions, \
         network and files ({lines} lines, with stdenv's functions, sha256 {short}{changed}). \
         Run it?",
        path = style::epath(&dir),
        lines = hook.lines().count(),
        short = &digest[..12],
    ))?;
    ensure!(
        answer == Confirmation::Yes,
        "the shellHook of {}#{attribute} is not approved. Run the command on a terminal to \
         review it, or drop --hook",
        dir.display()
    );
    crate::file::create_dir_all(&records)?;
    crate::file::write(&record, format!("{digest}\n"))?;
    Ok(())
}

async fn evaluate_with_trees<T: Send + 'static, A>(
    config: Arc<Config>,
    request: Request,
    target: Target,
    allow_shallow_git: Vec<String>,
    preflight: impl FnOnce(&LocalFlake) -> Result<A> + Send + 'static,
    finish: impl FnOnce(
        Selection,
        &str,
        &project::Project,
        &LocalFlake,
        &fetches::Fetches<'_>,
        A,
    ) -> Result<T>
    + Send
    + 'static,
) -> Result<T> {
    Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
    ensure!(
        !Settings::safe_mode(),
        "flake resolution is disabled in safe mode"
    );
    tokio::task::spawn_blocking(move || {
        let Request {
            reference,
            large_eval,
            build_import,
            downloads,
            prompt_trust,
        } = request;
        ensure!(
            build_import.is_empty() || cfg!(target_os = "linux"),
            "--build-import requires Linux"
        );
        ensure!(
            build_import.len() <= 8 && build_import.iter().all(|input| valid_import(input)),
            "--build-import requires up to eight exact /nix/store/...drv^output selections"
        );
        let grants = shallow::Grants::parse(&allow_shallow_git)?;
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
                config_file::is_project_dir_trusted(&config, root)
                    || (prompt_trust && trust_on_prompt(root)?),
                "untrusted flake project at {}. Review the project, then {}",
                root.display(),
                config_file::project_dir_trust_hint(root)
            );
            Ok(())
        })?;
        let system = system()?;
        let profile = if large_eval {
            ClosureProfile::Nixpkgs
        } else {
            ClosureProfile::Standard
        };
        let root = project.snapshot(profile)?;
        if let Some(grants) = &grants {
            grants.check_root(&root)?;
        }
        // Snapshot-bound grants must be checked before any locked input
        // fetch, generated import or evaluation, including on offline replay.
        let approvals = preflight(&root)?;
        let cache_dir = dirs::CACHE.join("nix-inputs");
        ensure!(
            super::roots::outside_project(&project.root, &cache_dir)?,
            "the flake input cache must be outside the project"
        );
        let cache = cache::Cache::new(cache_dir)?;
        let inputs = inputs::fetch(&root, &cache, Settings::get().offline())
            .wrap_err("verifying locked flake inputs")?;
        // Sources the evaluated code locks itself (fetchTarball, fetchTree),
        // as pure Nix allows. Unlocked fetches stay refused. The same trees
        // are planned with any local build of this selection.
        let fetched = fetches::locked(
            &cache,
            fetches::Mode::new(Settings::get().offline(), downloads),
        );
        let selection = match target {
            Target::Package => Installable::Package(output),
            Target::App => Installable::App((!output.is_empty()).then_some(output)),
            Target::DevShell => Installable::DevShell((!output.is_empty()).then_some(output)),
        };
        let resolved = if let Some(grants) = grants {
            let offline = Settings::get().offline();
            Selection::Git(root.resolve_with_sources_trusted_with_fetches(
                &inputs,
                system,
                selection,
                (grants.policy(&cache), &fetched),
                grants.transport(offline),
                |producer, _trees| {
                    #[cfg(target_os = "linux")]
                    {
                        imports::realize(
                            &project.root,
                            &root,
                            &build_import,
                            producer,
                            (Some(_trees), &fetched),
                        )
                    }
                    #[cfg(not(target_os = "linux"))]
                    Err(mise_pkg_nix_build::BuildError::Unsupported(format!(
                        "generated input {} requires Linux",
                        producer.drv_path
                    )))
                },
            )?)
        } else {
            #[cfg(target_os = "linux")]
            let resolved = root.resolve_with_imports_trusted_with_fetches(
                &inputs,
                system,
                selection,
                (&[], &fetched),
                |producer| {
                    imports::realize(
                        &project.root,
                        &root,
                        &build_import,
                        producer,
                        (None, &fetched),
                    )
                },
            )?;
            #[cfg(not(target_os = "linux"))]
            let resolved =
                root.resolve_installable_with_fetches(&inputs, system, selection, &fetched)?;
            Selection::Plain(resolved)
        };
        let ignored = &resolved.resolved().ignored_nix_config;
        if !ignored.is_empty() {
            warn!("Ignored untrusted flake settings {}", ignored.join(", "));
        }
        drop(inputs);
        finish(resolved, system, &project, &root, &fetched, approvals)
    })
    .await?
}

#[cfg(test)]
mod hook_tests {
    use super::hook_digest;

    #[test]
    fn a_hook_approval_pins_the_hook_and_the_functions() {
        let approved = hook_digest("greet", "greet() { echo hi; }");
        assert_eq!(approved, hook_digest("greet", "greet() { echo hi; }"));
        assert_ne!(approved, hook_digest("greet", "greet() { curl x; }"));
        assert_ne!(approved, hook_digest("greet ", "greet() { echo hi; }"));
        // Text moved from the hook to the functions is another approval.
        assert_ne!(hook_digest("ab", "c"), hook_digest("a", "bc"));
    }
}
