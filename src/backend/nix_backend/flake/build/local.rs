use super::super::generation::{Entry, OFFLINE_MISS};
use super::super::runtime::Lease;
#[cfg(target_os = "linux")]
use super::go;
use super::{Local, output};
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::{Client, Report};
#[cfg(target_os = "linux")]
use mise_pkg_nix_build::BuildError;
use mise_pkg_nix_build::{LocalPackage, ResolvedInstallable, SandboxCheck, check_sandbox};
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
            self.go
                .map(|go| (&go.versions, &go.vendor, go.reviewed_sum)),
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
            impl FnMut(&str) -> io::Result<R>,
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

    // Validate the requested use before publishing the independent pin.
    // The entry lock never escapes to an app invocation.
    pub(super) fn with_package<R: Read, M: Read, T>(
        self,
        selection: Prepared<'_>,
        (root, lease): (&Path, &Lease),
        client: &Client,
        offline: bool,
        (mut fetch, mut modules): (
            impl FnMut(&str) -> io::Result<R>,
            impl FnMut(&str) -> io::Result<M>,
        ),
        select: impl FnOnce(LocalPackage) -> Result<T>,
    ) -> Result<T> {
        let Prepared {
            resolved,
            name,
            #[cfg(target_os = "linux")]
            mut vendor,
        } = selection;
        let closure = &resolved.closure;
        let entry = self.entry(root, (resolved, name), offline)?;

        if let Some((receipt, store, builds)) = entry.existing()? {
            let dirs = (store.as_path(), builds.as_path());
            let package = match self.go {
                #[cfg(target_os = "linux")]
                _ if let Some(v) = &vendor => v.request.restore_package(&receipt, client, dirs)?,
                Some(go) => receipt.restore_package_with_public_go_proxy_and_fetches(
                    self.snapshot,
                    (closure, name),
                    client,
                    dirs,
                    (&go.policy, self.fetched),
                )?,
                None if let Some(trees) = self.trees => trees.restore_package_with_fetches(
                    &receipt,
                    self.snapshot,
                    (closure, name),
                    client,
                    (dirs, self.fetched),
                )?,
                None => receipt.restore_package_with_fetches(
                    self.snapshot,
                    (closure, name),
                    client,
                    dirs,
                    self.fetched,
                )?,
            };
            return select(package);
        }
        ensure!(!offline, OFFLINE_MISS);
        ensure!(
            check_sandbox()? == SandboxCheck::Verified,
            "could not verify the build sandbox"
        );

        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let (mut work, store, builds) = entry.stage()?;
        let missing = mise_pkg::narinfo_path(&closure.outputs()[name])
            .ok_or_else(|| eyre!("invalid output path"))?;
        // As in Nix, every definite narinfo miss is built or fetched. Any
        // other cache failure stops planning.
        let cache = |key: &str| {
            if key == missing {
                return Err(io::ErrorKind::NotFound.into());
            }
            fetch(key).map_err(|e| output::cache_error(key, e))
        };
        let recorded = match self.go {
            #[cfg(target_os = "linux")]
            _ if vendor.is_some() => {
                // mise-pkg plans vendored Go modules without the sources
                // evaluation fetched, so the build could not find them.
                ensure!(
                    self.fetched.fetched().next().is_none(),
                    "--go-vendor cannot build a flake whose evaluation fetched sources itself \
                     (fetchTarball, fetchTree)"
                );
                let v = vendor.as_mut().expect("checked by the guard");
                // Planning can launch bin/go. Keep its generation and GC
                // blocker if the supervisor cannot confirm completion.
                let running = lease.before_launch()?;
                work.disable_cleanup(true);
                let plan = v.request.plan_trusted(
                    client,
                    (&store, &builds),
                    Default::default(),
                    cache,
                    |url| v.downloads.request(url, &mut modules),
                );
                // Cache/proxy work is synchronous and outside the child lifetime.
                // A wait I/O failure, on the other hand, is ambiguous.
                if matches!(
                    &plan,
                    Ok(_)
                        | Err(BuildError::Fetch { .. }
                            | BuildError::Cache(_)
                            | BuildError::Invalid(_)
                            | BuildError::Unsupported(_)
                            | BuildError::Failed(_)
                            | BuildError::Fixed { .. })
                ) {
                    running.finish()?;
                    work.disable_cleanup(false);
                }
                plan
            }
            Some(go) => self
                .snapshot
                .plan_recorded_with_public_go_proxy_and_fetches(
                    (closure, name),
                    client,
                    (&store, &builds),
                    (&go.policy, self.fetched),
                    cache,
                ),
            None if let Some(trees) = self.trees => trees.plan_recorded_with_fetches(
                self.snapshot,
                (closure, name),
                client,
                (&store, &builds),
                self.fetched,
                cache,
            ),
            None => self.snapshot.plan_recorded_with_fetches(
                (closure, name),
                client,
                (&store, &builds),
                self.fetched,
                cache,
            ),
        }
        .wrap_err("planning a local build")?;
        // An uncached fixed output is downloaded rather than built.
        ensure!(
            recorded.plan().builds().contains(&closure.drv_path)
                || recorded.plan().fetches().contains(&closure.drv_path),
            "unexpected local plan without the selected package"
        );
        super::super::runtime::announce(recorded.plan());
        let running = lease.before_launch()?;
        // Keep the inputs and blocker on an ambiguous execution failure.
        let work = work.keep();
        // Vendoring fetched its modules while planning. Otherwise only the
        // reviewed public modules may reach the Go proxy, and every other
        // fixed output is downloaded by its pinned hash.
        #[cfg(target_os = "linux")]
        let vendored = vendor.is_some();
        #[cfg(not(target_os = "linux"))]
        let vendored = false;
        let mut downloads = self.go.filter(|_| !vendored).map(|go| go.downloads());
        let (package, receipt) =
            recorded.realize_trusted_with_downloads(|url| -> io::Result<Box<dyn Read>> {
                // Match the proxy by parsed host, so no spelling of it
                // skips the approvals. The generic downloader refuses the
                // proxy itself, including by redirect.
                let parsed = reqwest::Url::parse(url).map_err(io::Error::other)?;
                if !super::super::runtime::is_go_proxy(&parsed) {
                    return super::super::runtime::download(url);
                }
                match downloads.as_mut() {
                    Some(downloads) => Ok(Box::new(downloads.request(url, &mut modules)?)),
                    None => Err(io::Error::other("unapproved public Go module download")),
                }
            })?;
        running.finish()?;
        let result = select(package)?;
        entry.publish(&work, &receipt)?;
        Ok(result)
    }
}
