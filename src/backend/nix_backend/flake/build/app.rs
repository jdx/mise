//! Select an app in the original store, without creating a host prefix.
use super::{Local, asked, go, output, runtime};
use jdix_lib::nix::Client;
use jdix_nix_build::{
    AppProgram, CachedProgramReceipt, ResolvedInstallable, SandboxedProgram, SubstitutionReceipt,
};
use jdx_err::{Result, ensure, err};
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
    let selection = format!("output:{path}");
    // The sandbox mounts the objects from either store, without a copy.
    let cache = runtime::Runtime::open(root, &selection)?;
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
    let mut no_answer = None;
    if offline {
        ensure!(
            local.is_some(),
            "missing signed sandboxed app receipt for {path} in offline mode"
        );
    } else {
        let asked = asked::Asked::default();
        let (found, unanswered) = asked.run(|| {
            Ok(
                app.stage_recorded_concurrent(&cache.store, &[client], |_, key| {
                    asked
                        .fetch(key, &fetch)
                        .map_err(|err| output::cache_error(key, err))
                })?,
            )
        });
        match (found, &local) {
            (Ok(Some((program, receipt))), _) => {
                cache.publish(&output::SignedOutput::from(SubstitutionReceipt::try_from(
                    receipt,
                )?))?;
                return Ok((program.into_program(), cache.lease));
            }
            (Ok(None), _) => {}
            (Err(err), Some(policy)) if unanswered => {
                no_answer = Some(policy.finished(root, (resolved, app.output()), err)?);
            }
            (Err(err), _) => return Err(err),
        }
    }
    // As with --offline from here on: no request, and no new build.
    let offline = offline || no_answer.is_some();

    // Only a definite signed miss reaches a new build. Offline, the local
    // path can only reopen a previously pinned generation.
    let (policy, selection) = local.zip(prepared).ok_or_else(|| {
        err!(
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
        (fetch, go::transport(policy.go)),
        |package| Ok(package.sandboxed_app(resolved)?),
    );
    let program = match no_answer {
        Some(err) => asked::instead(path, &err, program),
        None => program,
    }?;
    Ok((program, lease))
}
