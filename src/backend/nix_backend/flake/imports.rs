//! Only the explicit command line can allow a generated input. Shell
//! setup, dependency builders and arbitrary download URLs stay disabled.
use super::super::roots::NixRoot;
use super::fetches::Fetches;
use super::generation::Entry;
use super::runtime::Runtime;
use super::{Settings, SettingsExt, dirs, output, runtime};
use eyre::{Result, ensure, eyre};
use mise_pkg::nix::Client;
use mise_pkg_nix_build::{
    BuildError, FlakeClosure, LocalFlake, RecordedPlan, SandboxCheck, ShallowGitSources,
    check_sandbox,
};
use mise_pkg_store::source::SourceSnapshot;
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::Path;

pub(super) fn realize(
    project: &Path,
    snapshot: &LocalFlake,
    approvals: &[String],
    producer: &FlakeClosure,
    (trees, fetched): (Option<&ShallowGitSources<'_>>, &Fetches<'_>),
) -> Result<(String, SourceSnapshot), BuildError> {
    let offline = Settings::get().offline();
    let prepare = || -> Result<_> {
        let granted = Generator::approve(producer, approvals, trees)?;
        let root = NixRoot::for_project(project)?;
        granted.load(
            project,
            snapshot,
            (&dirs::DATA, root.path()),
            (&Client::default(), fetched),
            offline,
            runtime::transport(),
        )
    };
    prepare().map_err(|e| BuildError::Invalid(format!("generated Nix input: {e:#}")))
}

struct Generator<'a> {
    producer: &'a FlakeClosure,
    trees: Option<&'a ShallowGitSources<'a>>,
    logical: &'a str,
    request: String,
}

impl<'a> Generator<'a> {
    fn approve(
        producer: &'a FlakeClosure,
        approvals: &[String],
        trees: Option<&'a ShallowGitSources<'a>>,
    ) -> Result<Self> {
        let name = producer
            .output_name
            .as_deref()
            .ok_or_else(|| eyre!("missing output name"))?;
        let logical = producer
            .outputs()
            .get(name)
            .ok_or_else(|| eyre!("missing output path"))?;
        let request = format!("{}^{name}", producer.drv_path);
        ensure!(
            approvals.contains(&request),
            "evaluation requires {request}. Review the generator before allowing --build-import '{request}'"
        );

        Ok(Self {
            producer,
            trees: trees.filter(|trees| !trees.is_empty()),
            logical,
            request,
        })
    }

    fn load<R: Read>(
        &self,
        project: &Path,
        snapshot: &LocalFlake,
        (data, path): (&Path, &Path),
        (client, fetched): (&Client, &Fetches<'_>),
        offline: bool,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<(String, SourceSnapshot)> {
        let Self {
            producer,
            trees,
            logical,
            ref request,
        } = *self;
        // Bind the local pin to this checkout, source and exact producer.
        let key = Sha256::digest(serde_json::to_vec(&(
            "generated-input-v2",
            trees.map(|trees| trees.selection_key()).transpose()?,
            path.as_os_str().as_encoded_bytes(),
            project.as_os_str().as_encoded_bytes(),
            snapshot.nar_hash(),
            request,
            logical,
        ))?);
        // Release the writer lock before serializing this single generation.
        let lease = Runtime::open(path, request)?.lease;
        let missing = format!("missing pinned generated input for {request} in offline mode");
        let entry = Entry::lock(
            data,
            project,
            path,
            key.into(),
            offline.then_some(missing.as_str()),
        )?;

        if let Some((receipt, store, builds)) = entry.existing()? {
            ensure!(
                receipt.store_path() == logical,
                "incorrect generated input receipt"
            );
            let dirs = (store.as_path(), builds.as_path());
            let source = match trees {
                Some(trees) => trees.replay_source_with_fetches(
                    &receipt,
                    snapshot,
                    producer,
                    client,
                    (dirs, fetched),
                )?,
                None => {
                    receipt.replay_source_with_fetches(snapshot, producer, client, dirs, fetched)?
                }
            };
            return Ok((logical.to_owned(), source));
        }
        ensure!(!offline, "{missing}");
        let (work, store, builds) = entry.stage()?;
        let key = mise_pkg::narinfo_path(logical).ok_or_else(|| eyre!("invalid producer path"))?;
        let cache = |k: &str| {
            fetch(k).map_err(|e| {
                let e = output::cache_error(k, e);
                if e.kind() == io::ErrorKind::NotFound && k != key {
                    return io::Error::other(e);
                }
                e
            })
        };
        let dirs = (store.as_path(), builds.as_path());
        let recorded = match trees {
            Some(trees) => trees.plan_source_with_fetches(
                snapshot,
                producer,
                client,
                (dirs, fetched),
                cache,
            )?,
            None => RecordedPlan::for_source_with_fetches(
                snapshot, producer, client, dirs, fetched, cache,
            )?,
        };
        let plan = recorded.plan();
        ensure!(
            plan.store_path() == logical
                && plan.fetches().is_empty()
                && (plan.builds().is_empty() || plan.builds() == [producer.drv_path.as_str()]),
            "only the requested generator may run, and its inputs must be cached"
        );
        let running = if plan.builds().is_empty() {
            None
        } else {
            ensure!(
                check_sandbox()? == SandboxCheck::Verified,
                "could not verify the Linux build sandbox"
            );
            Some(lease.before_launch()?)
        };
        // Leave the input generation intact if builder completion is uncertain.
        let work = work.keep();
        let (source, receipt) = recorded.execute_source_trusted()?;
        if let Some(running) = running {
            running.finish()?;
        }
        entry.publish(&work, &receipt)?;
        Ok((logical.to_owned(), source))
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
pub(super) mod tests;
