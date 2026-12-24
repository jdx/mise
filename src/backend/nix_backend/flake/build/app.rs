//! Select an app in the original store, without creating a host prefix.
use super::{Local, go, output, runtime};
use eyre::{Result, ensure, eyre};
use jdix_lib::nix::Client;
use jdix_nix_build::{
    AppProgram, CachedProgramReceipt, ResolvedInstallable, SandboxedProgram, SubstitutionReceipt,
};
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

pub(in super::super) fn sandbox_program<R: Read>(
    resolved: &ResolvedInstallable,
    root: &Path,
    client: &Client,
    offline: bool,
    local: Option<Local<'_>>,
    fetch: impl Fn(&str) -> io::Result<R> + Sync,
) -> Result<(SandboxedProgram, Arc<runtime::Lease>)> {
    let app = AppProgram::new(resolved)?;
    let prepared = local
        .as_ref()
        .map(|policy| policy.prepare(resolved, app.output()))
        .transpose()?;
    let path = app.store_path();
    let cache = output::signed_output(root, path)?;
    let selection = format!("output:{path}");
    if let Some(saved) = cache
        .read::<output::SignedOutput>()
        .map_err(|err| runtime::replay_error(err, &selection))?
    {
        let program = app
            .replay(
                &CachedProgramReceipt::from(saved.receipt),
                &cache.store,
                &[client],
            )
            .map_err(|err| runtime::replay_error(err, &selection))?;
        return Ok((program.into_program(), cache.lease));
    }
    if offline {
        ensure!(
            local.is_some(),
            "missing signed sandboxed app receipt for {path} in offline mode"
        );
    } else if let Some((program, receipt)) =
        app.stage_recorded_concurrent(&cache.store, &[client], |_, key| {
            fetch(key).map_err(|err| output::cache_error(key, err))
        })?
    {
        cache.publish(&output::SignedOutput::from(SubstitutionReceipt::try_from(
            receipt,
        )?))?;
        return Ok((program.into_program(), cache.lease));
    }

    // Only a definite signed miss reaches a new build. Offline, the local
    // path can only reopen a previously pinned generation.
    let (policy, selection) = local.zip(prepared).ok_or_else(|| {
        eyre!(
            "{path} is missing from the signed Nix cache, and {}",
            super::no_local_builds_reason()
        )
    })?;
    let lease = Arc::clone(&cache.lease);
    drop(cache);
    let program = policy.with_package(
        selection,
        (root, &lease),
        client,
        offline,
        (fetch, go::get),
        |package| Ok(package.sandboxed_app(resolved)?),
    )?;
    Ok((program, lease))
}
