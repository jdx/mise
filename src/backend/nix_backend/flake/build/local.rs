use super::super::generation::{Entry, OFFLINE_MISS, RetainedBuild};
use super::super::inputs;
use super::super::runtime::Lease;
use super::go;
use super::{Local, output};
use eyre::{Result, WrapErr, ensure, eyre};
use jdix_lib::nix::{Client, Report};
use jdix_nix_build::{
    BuildDirs, FetchedSources, LocalPackage, PlanOptions, ResolvedInstallable, SandboxCheck,
    check_sandbox,
};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::Path;

pub(super) struct Prepared<'a> {
    resolved: &'a ResolvedInstallable,
    name: &'a str,
    #[cfg(target_os = "linux")]
    vendor: Option<go::Vendor<'a>>,
}

impl Local<'_> {
    /// The planning options this build was approved with: the flake's
    /// locked fetches and `inputs`, plus Go module approvals or, without them,
    /// shallow Git trees.
    fn plan_options<'a>(&'a self, inputs: Option<&'a FetchedSources>) -> PlanOptions<'a> {
        let options = super::super::runtime::plan_options(self.fetched, inputs);
        match (self.go, self.trees) {
            (Some(go), _) => options.with_public_go_proxy(&go.policy),
            (None, Some(trees)) => options.with_shallow_git(trees),
            (None, None) => options,
        }
    }

    fn entry(
        &self,
        root: &Path,
        (resolved, name): (&ResolvedInstallable, &str),
        offline: bool,
    ) -> Result<Entry> {
        let closure = &resolved.closure;
        // Bind replay to the original path bytes and independent host approvals.
        let key = Sha256::digest(serde_json::to_vec(&(
            "local-package-v5",
            self.trees.map(|trees| trees.selection_key()).transpose()?,
            root.as_os_str().as_encoded_bytes(),
            self.project.as_os_str().as_encoded_bytes(),
            self.snapshot.nar_hash(),
            &closure.attribute,
            &closure.drv_path,
            name,
            &closure.outputs()[name],
            self.go.map(go::Approvals::key),
        ))?);
        Entry::lock(
            self.data,
            self.project,
            root,
            key.into(),
            offline.then_some(OFFLINE_MISS),
        )
    }

    // Invalid approvals must stop an app even if its output is cached.
    pub(super) fn prepare<'a>(
        &'a self,
        resolved: &'a ResolvedInstallable,
        name: &'a str,
    ) -> Result<Prepared<'a>> {
        #[cfg(target_os = "linux")]
        let vendor = match self.go {
            Some(go) => go.vendor_request(self.snapshot, (&resolved.closure, name))?,
            None => None,
        };
        Ok(Prepared {
            resolved,
            name,
            #[cfg(target_os = "linux")]
            vendor,
        })
    }

    pub(super) fn realize<R: Read, M: Read>(
        self,
        selection: Prepared<'_>,
        root: &Path,
        client: &Client,
        dir: &output::Prefix,
        offline: bool,
        transport: (
            impl Fn(&str) -> io::Result<R> + Sync,
            impl FnMut(&str) -> io::Result<M>,
        ),
    ) -> Result<Report> {
        let logical = &selection.resolved.closure.outputs()[selection.name];
        let prefix = dir.path.join("r");
        self.with_package(
            selection,
            (root, &dir.lease),
            client,
            offline,
            transport,
            |package| {
                let report = package.relocate(&prefix, &prefix)?;
                ensure!(
                    report
                        .relocation
                        .objects
                        .first()
                        .is_some_and(|o| &o.source.store_path == logical),
                    "unexpected local build output"
                );
                Ok(report.relocation)
            },
        )
    }

    pub(super) fn realize_build<R: Read, M: Read>(
        self,
        selection: Prepared<'_>,
        root: &Path,
        client: &Client,
        mut dir: output::Prefix,
        offline: bool,
        transport: (
            impl Fn(&str) -> io::Result<R> + Sync,
            impl FnMut(&str) -> io::Result<M>,
        ),
    ) -> Result<(output::Prefix, std::path::PathBuf)> {
        let logical = &selection.resolved.closure.outputs()[selection.name];
        let store_name = logical
            .strip_prefix("/nix/store/")
            .ok_or_else(|| eyre!("invalid Nix store path {logical}"))?;
        let entry = self.entry(root, (selection.resolved, selection.name), offline)?;
        if entry.existing()?.is_some()
            && let Some(build) = entry.retained_build()?
        {
            match output::retained::candidate_with_lease(root, &build.id, logical, &dir.lease) {
                Ok(reused) => {
                    let prefix = reused.path.join("r");
                    let actual_digest = super::super::generation::hash_prefix_tree(&prefix)?;
                    ensure!(
                        actual_digest == build.digest,
                        "retained local Nix build prefix {} was modified",
                        reused.path.display()
                    );
                    let selected = prefix.join(build.alias.as_deref().unwrap_or(store_name));
                    if selected.symlink_metadata().is_ok() {
                        return Ok((reused, selected));
                    }
                    // mise 2026.12.15 did not record a shortened name.
                    // Relocate fresh below, which records it.
                    crate::remove_by!("2027.12.0", "nix-build-pin-without-alias");
                }
                Err(err)
                    if err
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
                {
                    // Retained prefix was removed externally; relocate fresh below.
                }
                Err(err) => return Err(err),
            }
        }
        let lease = std::sync::Arc::clone(&dir.lease);
        let prefix = dir.path.join("r");
        let report = self.with_package_entry(
            (entry, &lease),
            selection,
            client,
            offline,
            transport,
            |entry, package| {
                let report = package.relocate(&prefix, &prefix)?;
                ensure!(
                    report
                        .relocation
                        .objects
                        .first()
                        .is_some_and(|o| &o.source.store_path == logical),
                    "unexpected local build output"
                );
                let selected = output::selected(&report.relocation, logical)?;
                dir.retain(logical)?;
                let digest = super::super::generation::hash_prefix_tree(&prefix)?;
                let id = dir
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| eyre!("invalid flake build prefix name"))?;
                // Relocation shortens a name that leaves no room for the prefix.
                let name = selected
                    .strip_prefix(&prefix)?
                    .to_str()
                    .ok_or_else(|| eyre!("invalid flake build output name"))?;
                entry.publish_retained_build(&RetainedBuild {
                    id: id.to_owned(),
                    digest,
                    alias: (name != store_name).then(|| name.to_owned()),
                })?;
                Ok(selected)
            },
        )?;
        Ok((dir, report))
    }

    // Validate the requested use before publishing the independent pin.
    // The entry lock never escapes to an app invocation.
    pub(super) fn with_package<R: Read, M: Read, T>(
        self,
        selection: Prepared<'_>,
        (root, lease): (&Path, &Lease),
        client: &Client,
        offline: bool,
        transport: (
            impl Fn(&str) -> io::Result<R> + Sync,
            impl FnMut(&str) -> io::Result<M>,
        ),
        select: impl FnOnce(LocalPackage) -> Result<T>,
    ) -> Result<T> {
        let entry = self.entry(root, (selection.resolved, selection.name), offline)?;
        self.with_package_entry(
            (entry, lease),
            selection,
            client,
            offline,
            transport,
            |_, package| select(package),
        )
    }

    fn with_package_entry<R: Read, M: Read, T>(
        self,
        (entry, lease): (Entry, &Lease),
        selection: Prepared<'_>,
        client: &Client,
        offline: bool,
        (fetch, mut modules): (
            impl Fn(&str) -> io::Result<R> + Sync,
            impl FnMut(&str) -> io::Result<M>,
        ),
        select: impl FnOnce(&Entry, LocalPackage) -> Result<T>,
    ) -> Result<T> {
        let Prepared {
            resolved,
            name,
            #[cfg(target_os = "linux")]
            vendor,
        } = selection;
        let closure = &resolved.closure;

        let inputs = || inputs::for_plan(self.snapshot, self.cache, closure, offline);
        if let Some((receipt, store, builds)) = entry.existing()? {
            let package = inputs::restore(inputs(), offline, |inputs| {
                #[cfg(target_os = "linux")]
                if let Some(v) = vendor {
                    let dirs = (store.as_path(), builds.as_path());
                    let request = v.with_inputs(inputs).request;
                    return Ok(request.restore_package(&receipt, client, dirs)?);
                }
                Ok(receipt.restore_package(
                    self.snapshot,
                    closure,
                    name,
                    client,
                    BuildDirs::new(&store, &builds),
                    self.plan_options(inputs),
                )?)
            })?;
            return select(&entry, package);
        }
        ensure!(!offline, OFFLINE_MISS);
        ensure!(
            check_sandbox()? == SandboxCheck::Verified,
            "could not verify the build sandbox"
        );
        let inputs = inputs()?;
        #[cfg(target_os = "linux")]
        let mut vendor = vendor.map(|vendor| vendor.with_inputs(inputs.as_ref()));

        let (mut work, store, builds) = entry.stage()?;
        let missing = jdix_lib::narinfo_path(&closure.outputs()[name])
            .ok_or_else(|| eyre!("invalid output path"))?;
        // As in Nix, every definite narinfo miss is built or fetched. Any
        // other cache failure stops planning.
        let cache = |key: &str| {
            if key == missing {
                return Err(io::ErrorKind::NotFound.into());
            }
            fetch(key).map_err(|e| output::cache_error(key, e))
        };
        // The plan without vendored modules. Vendoring still asks the cache
        // for one object at a time.
        let local = || {
            self.snapshot.plan_recorded_concurrent(
                closure,
                name,
                client,
                BuildDirs::new(&store, &builds),
                self.plan_options(inputs.as_ref()),
                cache,
            )
        };
        #[cfg(target_os = "linux")]
        let recorded = match vendor.as_mut() {
            Some(v) => {
                // mise-pkg plans vendored Go modules without the sources
                // evaluation fetched, so the build could not find them.
                ensure!(
                    self.fetched.fetched().next().is_none(),
                    "--go-vendor cannot build a flake whose evaluation fetched sources itself \
                     (fetchTarball, fetchTree)"
                );
                // Planning can launch bin/go. Keep its generation and GC
                // blocker if the supervisor cannot confirm completion.
                let running = lease.before_launch()?;
                work.disable_cleanup(true);
                let plan = v.request.plan_trusted(
                    client,
                    (&store, &builds),
                    Default::default(),
                    &cache,
                    |url| v.downloads.request(url, &mut modules),
                );
                // Cache/proxy work is synchronous and outside the child lifetime.
                // A wait I/O failure, on the other hand, is ambiguous.
                if running.finish_if_stopped(&plan)? {
                    work.disable_cleanup(false);
                }
                plan
            }
            None => local(),
        };
        #[cfg(not(target_os = "linux"))]
        let recorded = local();
        let recorded = recorded.wrap_err("planning a local build")?;
        // An uncached fixed output is downloaded rather than built.
        ensure!(
            recorded.plan().builds().contains(&closure.drv_path)
                || recorded.plan().fetches().contains(&closure.drv_path),
            "unexpected local plan without the selected package"
        );
        super::super::runtime::announce(recorded.plan());
        let running = lease.before_launch()?;
        // Keep the inputs and blocker on an ambiguous execution failure.
        work.disable_cleanup(true);
        // Vendoring fetched its modules while planning. Otherwise only the
        // reviewed public modules may reach the Go proxy, and every other
        // fixed output is downloaded by its pinned hash.
        #[cfg(target_os = "linux")]
        let vendored = vendor.is_some();
        #[cfg(not(target_os = "linux"))]
        let vendored = false;
        let realized = recorded.realize_trusted_with_downloads(go::upstream(
            self.go.filter(|_| !vendored),
            &mut modules,
            super::super::runtime::download,
        ));
        if running.finish_if_stopped(&realized)? {
            work.disable_cleanup(false);
        }
        let (package, receipt) = realized?;
        let result = select(&entry, package)?;
        let work = work.keep();
        entry.publish(&work, &receipt)?;
        Ok(result)
    }
}
