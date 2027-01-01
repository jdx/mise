//! What a flake reads from the output of a derivation while it is evaluated. mise downloads a
//! file that the flake pins by hash itself, under the rules of [runtime::download]. Only the
//! explicit command line can allow a builder, and only that of the output itself. Shell setup
//! and dependency builders stay disabled.
use super::super::roots::NixRoot;
use super::advice;
use super::build::go;
use super::fetches::Fetches;
use super::generation::{Entry, Origin};
use super::runtime::Runtime;
use super::{Settings, SettingsExt, dirs, output, runtime};
use jdix_lib::nix::Client;
use jdix_nix_build::{
    BuildDirs, BuildError, FetchedSources, FlakeClosure, LocalFlake, PlanOptions, RecordedPlan,
    SandboxCheck, ShallowGitSources,
};
use jdix_store::source::SourceSnapshot;
use jdx_err::{Result, bail, ensure, err};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::io::{self, Read};
use std::path::Path;

/// What one evaluation may get.
pub(super) struct Permits<'a> {
    /// The outputs that the command line allows, as `/nix/store/...drv^output`.
    pub(super) approvals: &'a [String],
    /// Why there may be none, not even a pinned file: only a project that the user trusts may
    /// have one, and only if local builds are enabled.
    pub(super) refusal: Option<&'a str>,
    /// What the evaluation could not get, and why.
    pub(super) refused: RefCell<Option<advice::Refused>>,
}

pub(super) fn realize(
    (project, flake_dir): (&Path, &[u8]),
    snapshot: &LocalFlake,
    permits: &Permits<'_>,
    producer: &FlakeClosure,
    (trees, fetched, inputs): (
        Option<&ShallowGitSources<'_>>,
        &Fetches<'_>,
        &FetchedSources,
    ),
) -> Result<(String, SourceSnapshot), BuildError> {
    let offline = Settings::get().offline();
    let prepare = || -> Result<_> {
        let granted = Generator::approve(producer, permits, trees)?;
        let root = NixRoot::for_project(project)?;
        granted.load(
            (project, flake_dir),
            snapshot,
            (&dirs::DATA, root.path()),
            (&Client::default(), fetched, inputs),
            offline,
            (runtime::transport(), runtime::download),
        )
    };
    prepare().map_err(|e| {
        if let Some(refused) = e.downcast_ref::<advice::Refused>() {
            permits.refused.replace(Some(refused.clone()));
        }
        BuildError::Invalid(format!("generated Nix input: {e:#}"))
    })
}

struct Generator<'a> {
    producer: &'a FlakeClosure,
    trees: Option<&'a ShallowGitSources<'a>>,
    logical: &'a str,
    request: String,
    /// Whether the command line allows its builder.
    approved: bool,
}

/// The method of the output `out` if its hash is pinned. Such a derivation has no other output.
fn pinned_method(producer: &FlakeClosure) -> Option<&str> {
    let out = &producer.derivations.get(&producer.drv_path)?.json["outputs"]["out"];
    out["hash"].as_str()?;
    out["method"].as_str()
}

/// Why mise can't download the pinned output of `producer`, and what to do. jdix says `why` it has
/// no download for it.
fn not_downloadable(producer: &FlakeClosure, why: &str) -> String {
    let json = (producer.derivations.get(&producer.drv_path)).map(|drv| &drv.json);
    let field = |pointer| json.and_then(|json| json.pointer(pointer)?.as_str());
    let hash = field("/outputs/out/hash").unwrap_or_default();
    for (algo, name) in [("sha1-", "SHA-1"), ("md5-", "MD5")] {
        if hash.starts_with(algo) {
            return format!(
                "mise doesn't accept {name} for a download. In the flake, give it a SHA-256 hash \
                 instead"
            );
        }
    }
    let how = match field("/builder") {
        // That is Nix itself.
        Some("builtin:fetchurl") => "",
        _ => " without its own builder",
    };
    format!(
        "mise can't download it{how} ({why}). In the flake, use `builtins.fetchurl` with an HTTPS \
         URL for it"
    )
}

/// Whether the output is a single file and the flake pins the hash of its bytes.
fn is_pinned_file(producer: &FlakeClosure) -> bool {
    pinned_method(producer) == Some("flat")
}

impl<'a> Generator<'a> {
    fn approve(
        producer: &'a FlakeClosure,
        permits: &Permits<'_>,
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
        if let Some(why) = permits.refusal {
            return Err(advice::Refused::new(&request, why).into());
        }
        let approved = permits.approvals.contains(&request);
        if !approved && !is_pinned_file(producer) {
            if !cfg!(target_os = "linux") {
                let why = "mise can't build it during evaluation on macOS. Use Nix for this flake";
                return Err(advice::Refused::new(&request, why).into());
            }
            bail!("{}", advice::unapproved(&request));
        }

        Ok(Self {
            producer,
            trees: trees.filter(|trees| !trees.is_empty()),
            logical,
            request,
            approved,
        })
    }

    fn load<R: Read>(
        &self,
        (project, flake_dir): (&Path, &[u8]),
        snapshot: &LocalFlake,
        (data, path): (&Path, &Path),
        (client, fetched, inputs): (&Client, &Fetches<'_>, &FetchedSources),
        offline: bool,
        // From the Nix cache, and from the host that the flake names.
        (fetch, download): (
            impl Fn(&str) -> io::Result<R> + Sync,
            impl FnMut(&str) -> io::Result<Box<dyn Read>>,
        ),
    ) -> Result<(String, SourceSnapshot)> {
        let Self {
            producer,
            trees,
            logical,
            ref request,
            approved,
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
        let missing = format!(
            "missing pinned generated input for {request} in offline mode. Run this once online"
        );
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
        );
        let recorded = match recorded {
            // No option allows that builder, as it would have network access.
            Err(BuildError::Unsupported(why)) if pinned_method(producer).is_some() => {
                return Err(advice::Refused::new(request, not_downloadable(producer, &why)).into());
            }
            recorded => recorded?,
        };
        let plan = recorded.plan();
        ensure!(plan.store_path() == logical, "unexpected generated input");
        let only = [producer.drv_path.as_str()];
        let allowed = (plan.fetches().is_empty() || plan.fetches() == only)
            && (plan.builds().is_empty() || approved && plan.builds() == only);
        if !allowed {
            let why = "it needs something else that isn't in the signed Nix cache, which mise \
                       doesn't build during evaluation. Use Nix for this flake";
            return Err(advice::Refused::new(request, why).into());
        }
        for drv in plan.fetches() {
            debug!("downloading {drv} by pinned hash to evaluate the flake");
        }
        let running = if plan.builds().is_empty() {
            None
        } else {
            ensure!(
                super::sandbox::check()? == SandboxCheck::Verified,
                "could not verify the Linux build sandbox"
            );
            Some(lease.before_launch()?)
        };
        // Leave the input generation intact if builder completion is uncertain.
        if running.is_some() {
            work.disable_cleanup(true);
        }
        let executed = super::build_output::reported(|| {
            recorded.execute_source_trusted_with_requests(go::upstream(
                None,
                &builds,
                |_| Err::<io::Empty, _>(io::Error::other("unapproved public Go module download")),
                download,
            ))
        });
        if let Some(running) = running
            && running.finish_if_stopped(&executed)?
        {
            work.disable_cleanup(false);
        }
        let (source, receipt) = executed?;
        let work = work.keep();
        entry.publish(&work, &receipt, false)?;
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

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(super) mod tests;
