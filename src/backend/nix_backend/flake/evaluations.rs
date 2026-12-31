//! Saved evaluations of unchanged local flakes. mise trusts the project and
//! takes a snapshot first, on every run. jdix compares that snapshot with
//! what an earlier evaluation read from it.
use super::super::roots;
use super::{LocalFlake, ResolvedInstallable, dirs, turns::Turn};
use jdix_nix_build::activation::{ActivationCache, Lookup};
use jdix_nix_build::{Installable, TracedResolution};
use jdix_store::source::SourceReads;
use jdx_err::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

/// What the saved result means. Change it when the grants below do.
const SALT: &str = "mise flake evaluation 2";

/// What [Reads] mean. Saved ones that differ are not used, nor are the shells prepared with
/// them. Change it when the evaluator starts to report something that it left out.
/// 2: that code asked whether the source has a Git revision.
pub(super) const READS: u32 = 2;

/// What an evaluation read from the source, as paths relative to its root,
/// where the root itself is empty. Saved with the evaluation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Reads {
    /// Paths whose type or contents it looked at.
    pub(super) entries: BTreeSet<String>,
    /// Directories it listed.
    pub(super) listings: BTreeSet<String>,
    /// Whether the result also depends on more: whole directories, the Git
    /// revision, also if there is none as in a changed tree, or the hash of
    /// the source.
    pub(super) more: bool,
}

impl Reads {
    pub(super) fn new(reads: &SourceReads) -> Self {
        let mut more = reads.identity || reads.metadata || !reads.subtrees.is_empty();
        let mut paths = |paths: &BTreeSet<Vec<u8>>| -> BTreeSet<String> {
            paths
                .iter()
                .filter_map(|path| {
                    let path = std::str::from_utf8(path).ok().map(str::to_string);
                    more |= path.is_none();
                    path
                })
                .collect()
        };
        let (entries, listings) = (paths(&reads.entries), paths(&reads.listings));
        Self {
            entries,
            listings,
            more,
        }
    }
}

/// Return the saved evaluation of `selection`, or call `evaluate` and save
/// its result, with what the evaluation read. `evaluate` is the only step that
/// reads the locked inputs. Generated imports and sources that the evaluated
/// code fetches are never saved. `local_builds` changes what evaluated code may
/// download. `turn` waits until this process may evaluate.
///
/// The cache only saves time: if it cannot be used, evaluate.
pub(super) fn resolve(
    project: &Path,
    snapshot: &LocalFlake,
    (system, selection): (&str, Installable<'_>),
    local_builds: bool,
    turn: impl FnOnce() -> Option<Turn>,
    evaluate: impl FnOnce() -> Result<TracedResolution>,
) -> Result<(ResolvedInstallable, Reads)> {
    let dir = dirs::CACHE.join("nix-evaluations");
    let cache = match open(project, &dir) {
        Ok(cache) => cache,
        Err(err) => {
            debug!("not saving flake evaluations in {}: {err:#}", dir.display());
            let _turn = turn();
            let traced = evaluate()?;
            let reads = Reads::new(traced.reads());
            return Ok((traced.into_resolved(), reads));
        }
    };
    let salt = format!("{SALT} reads={READS} downloads={local_builds}");
    let key = snapshot.activation_key(project, system, selection, salt.as_bytes());
    let saved = || match cache.lookup_snapshot(&key, snapshot) {
        Lookup::Hit(hit) => match (hit.resolved(), serde_json::from_slice(hit.payload())) {
            (Ok(resolved), Ok(reads)) => {
                debug!("flake evaluation of {}: saved", project.display());
                Ok((resolved, reads))
            }
            _ => Err("unreadable".to_string()),
        },
        Lookup::Miss(miss) => Err(format!("{miss:?}")),
    };
    let mut found = saved();
    let held = if found.is_err() { turn() } else { None };
    // Another command can have evaluated the same meanwhile.
    if held.as_ref().is_some_and(|turn| turn.waited) {
        found = saved();
    }
    let miss = match found {
        Ok(saved) => return Ok(saved),
        Err(miss) => miss,
    };
    let traced = evaluate()?;
    let reads = Reads::new(traced.reads());
    let stored = cache.store(&key, snapshot, &traced, &serde_json::to_vec(&reads)?);
    debug!(
        "flake evaluation of {}: fresh ({miss}), stored: {stored:?}",
        project.display()
    );
    Ok((traced.into_resolved(), reads))
}

fn open(project: &Path, dir: &Path) -> Result<ActivationCache> {
    ensure!(dir.is_absolute(), "expected an absolute directory");
    ensure!(
        roots::outside_project(project, dir)?,
        "it is inside the project"
    );
    Ok(ActivationCache::open(dir)?)
}
