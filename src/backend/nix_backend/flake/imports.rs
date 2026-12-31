//! Only the explicit command line can allow a generated input. Shell
//! setup, dependency builders and arbitrary download URLs stay disabled.
use super::super::roots::NixRoot;
use super::fetches::Fetches;
use super::generation::{Entry, Origin};
use super::runtime::Runtime;
use super::{Settings, SettingsExt, dirs, output, runtime};
use jdix_lib::nix::Client;
use jdix_nix_build::{
    BuildDirs, BuildError, FetchedSources, FlakeClosure, LocalFlake, PlanOptions, RecordedPlan,
    SandboxCheck, ShallowGitSources, check_sandbox,
};
use jdix_store::source::SourceSnapshot;
use jdx_err::{Result, ensure, err};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::Path;

pub(super) fn realize(
    (project, flake_dir): (&Path, &[u8]),
    snapshot: &LocalFlake,
    approvals: &[String],
    producer: &FlakeClosure,
    (trees, fetched, inputs): (
        Option<&ShallowGitSources<'_>>,
        &Fetches<'_>,
        &FetchedSources,
    ),
) -> Result<(String, SourceSnapshot), BuildError> {
    let offline = Settings::get().offline();
    let prepare = || -> Result<_> {
        let granted = Generator::approve(producer, approvals, trees)?;
        let root = NixRoot::for_project(project)?;
        granted.load(
            (project, flake_dir),
            snapshot,
            (&dirs::DATA, root.path()),
            (&Client::default(), fetched, inputs),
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
            .ok_or_else(|| err!("missing output name"))?;
        let logical = producer
            .outputs()
            .get(name)
            .ok_or_else(|| err!("missing output path"))?;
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
        (project, flake_dir): (&Path, &[u8]),
        snapshot: &LocalFlake,
        (data, path): (&Path, &Path),
        (client, fetched, inputs): (&Client, &Fetches<'_>, &FetchedSources),
        offline: bool,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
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
        // The generator has a store of its own, so nix.system_store changes nothing here.
        let lease = Runtime::open_private(path, request)?.lease;
        let missing = format!("missing pinned generated input for {request} in offline mode");
        let entry = Entry::lock(
            data,
            project,
            path,
            key.into(),
            offline.then_some(missing.as_str()),
        )?;
        // Its hash changes with what the generator is made of, its name doesn't.
        let generator = request
            .split_once('-')
            .map_or(request.as_str(), |(_, name)| name);
        let origin = Origin::new(
            (project, flake_dir),
            snapshot.nar_hash(),
            generator,
            "import",
        )?;
        let entry = entry.with_origin(origin);

        if let Some((receipt, store, builds)) = entry.existing()? {
            ensure!(
                receipt.store_path() == logical,
                "incorrect generated input receipt"
            );
            let source = receipt.replay_source(
                snapshot,
                producer,
                client,
                BuildDirs::new(&store, &builds),
                plan_options(trees, fetched, inputs),
            )?;
            return Ok((logical.to_owned(), source));
        }
        ensure!(!offline, "{missing}");
        // Until the last statement, so that an interrupted mise also cleans up.
        let _build = super::runtime::interrupt::build()?;
        let (mut work, store, builds) = entry.stage()?;
        let key = jdix_lib::narinfo_path(logical).ok_or_else(|| err!("invalid producer path"))?;
        let cache = |k: &str| {
            fetch(k).map_err(|e| {
                let e = output::cache_error(k, e);
                if e.kind() == io::ErrorKind::NotFound && k != key {
                    return io::Error::other(e);
                }
                e
            })
        };
        let recorded = RecordedPlan::for_source_concurrent(
            snapshot,
            producer,
            client,
            BuildDirs::new(&store, &builds),
            plan_options(trees, fetched, inputs),
            cache,
        )?;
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
        if running.is_some() {
            work.disable_cleanup(true);
        }
        let executed = super::build_output::reported(|| recorded.execute_source_trusted());
        if let Some(running) = running
            && running.finish_if_stopped(&executed)?
        {
            work.disable_cleanup(false);
        }
        let (source, receipt) = executed?;
        let work = work.keep();
        entry.publish(&work, &receipt)?;
        Ok((logical.to_owned(), source))
    }
}

/// Planning options for a generator: the flake's locked inputs and fetches, and
/// the shallow Git trees it reads.
fn plan_options<'a>(
    trees: Option<&'a ShallowGitSources<'a>>,
    fetched: &'a Fetches<'a>,
    inputs: &'a FetchedSources,
) -> PlanOptions<'a> {
    let options = PlanOptions::new()
        .with_inputs(inputs)
        .with_fetches(fetched.sources());
    match trees {
        Some(trees) => options.with_shallow_git(trees),
        None => options,
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
pub(super) mod tests;
