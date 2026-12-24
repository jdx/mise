//! Saved evaluations of unchanged local flakes. mise trusts the project and
//! takes a snapshot first, on every run. jdix compares that snapshot with
//! what an earlier evaluation read from it.
use super::super::roots;
use super::{LocalFlake, ResolvedInstallable, dirs};
use eyre::{Result, ensure};
use jdix_nix_build::activation::ActivationCache;
use jdix_nix_build::{Installable, TracedResolution};
use std::path::Path;

/// What the saved result means. Change it when the grants below do.
const SALT: &str = "mise flake evaluation 1";

/// Return the saved evaluation of `selection`, or call `evaluate` and save
/// its result. `evaluate` is the only step that reads the locked inputs.
/// Generated imports and sources that the evaluated code fetches are never
/// saved. `downloads` is the one grant evaluation gets besides trust.
///
/// The cache only saves time: if it cannot be used, evaluate.
pub(super) fn resolve(
    project: &Path,
    snapshot: &LocalFlake,
    (system, selection): (&str, Installable<'_>),
    downloads: bool,
    evaluate: impl FnOnce() -> Result<TracedResolution>,
) -> Result<ResolvedInstallable> {
    let dir = dirs::CACHE.join("nix-evaluations");
    let cache = match open(project, &dir) {
        Ok(cache) => cache,
        Err(err) => {
            debug!("not saving flake evaluations in {}: {err:#}", dir.display());
            return Ok(evaluate()?.into_resolved());
        }
    };
    let salt = format!("{SALT} downloads={downloads}");
    let key = snapshot.activation_key(project, system, selection, salt.as_bytes());
    let found = cache.resolve(&key, snapshot, evaluate)?;
    debug!(
        "flake evaluation of {}: {:?}",
        project.display(),
        found.reuse
    );
    Ok(found.resolved)
}

fn open(project: &Path, dir: &Path) -> Result<ActivationCache> {
    ensure!(dir.is_absolute(), "expected an absolute directory");
    ensure!(
        roots::outside_project(project, dir)?,
        "it is inside the project"
    );
    Ok(ActivationCache::open(dir)?)
}
