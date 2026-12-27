use super::super::generation::{Entry, OFFLINE_MISS, RetainedBuild};
use super::super::inputs;
use super::super::runtime::Lease;
use super::go;
use super::{Local, output};
use eyre::{Result, WrapErr, ensure, eyre};
use jdix_lib::nix::{Client, Report};
use jdix_nix_build::{
    BuildDirs, BuildError, FetchedSources, LocalPackage, PlanOptions, ResolvedInstallable,
    SandboxCheck, check_sandbox,
};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(super) struct Prepared<'a> {
    resolved: &'a ResolvedInstallable,
    name: &'a str,
    #[cfg(target_os = "linux")]
    vendor: Option<go::Vendor<'a>>,
}

/// A build that is still there from an earlier run.
struct Earlier {
    dir: output::Prefix,
    /// Where its output is.
    selected: PathBuf,
    digest: [u8; 32],
    /// Whether this version of [jdix_relocate] made it.
    current: bool,
}

impl Earlier {
    fn verify(&self) -> Result<()> {
        ensure!(
            super::super::generation::hash_prefix_tree(&self.dir.path.join("r"))? == self.digest,
            "retained local Nix build prefix {} was modified",
            self.dir.path.display()
        );
        Ok(())
    }

    /// Use this one if `err`, from making it again from the originals in
    /// `store`, allows that.
    fn instead(
        self,
        logical: &str,
        store: &Path,
        err: eyre::Report,
    ) -> Result<(output::Prefix, PathBuf)> {
        if !is_unavailable(&err, store) {
            return Err(err);
        }
        // Again, as the attempt can take minutes.
        self.verify()?;
        warn!(
            "could not relocate {logical} again. Using {}, which another version of mise relocated: {err:#}",
            self.selected.display()
        );
        Ok((self.dir, self.selected))
    }
}

/// The build that `entry` retained, if it is still there. One that was
/// modified is an error, whoever made it.
fn earlier_build(
    entry: &Entry,
    root: &Path,
    logical: &str,
    store_name: &str,
    lease: &std::sync::Arc<Lease>,
) -> Result<Option<Earlier>> {
    let Some(build) = entry.retained_build()? else {
        return Ok(None);
    };
    let dir = match output::retained::candidate_with_lease(root, &build.id, logical, lease) {
        Ok(dir) => dir,
        // Retained prefix was removed externally; relocate fresh.
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let name = build.alias.as_deref().unwrap_or(store_name);
    let earlier = Earlier {
        selected: dir.path.join("r").join(name),
        dir,
        digest: build.digest,
        current: build.transform == Some(jdix_relocate::TRANSFORM_VERSION),
    };
    earlier.verify()?;
    if earlier.selected.symlink_metadata().is_err() {
        // mise 2026.12.15 did not record a shortened name. Relocate fresh,
        // which records it.
        crate::remove_by!("2027.12.0", "nix-build-pin-without-alias");
        return Ok(None);
    }
    Ok(Some(earlier))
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
    ) -> Result<(output::Prefix, PathBuf)> {
        let logical = &selection.resolved.closure.outputs()[selection.name];
        let store_name = logical
            .strip_prefix("/nix/store/")
            .ok_or_else(|| eyre!("invalid Nix store path {logical}"))?;
        let entry = self.entry(root, (selection.resolved, selection.name), offline)?;
        let mut earlier = None;
        if let Some((_, store, _)) = entry.existing()?
            && let Some(found) = earlier_build(&entry, root, logical, store_name, &dir.lease)?
        {
            if found.current {
                return Ok((found.dir, found.selected));
            }
            info!("relocating {logical} again, as another version of mise did it last");
            earlier = Some((found, store));
        }
        let lease = std::sync::Arc::clone(&dir.lease);
        let prefix = dir.path.join("r");
        let made = self.with_package_entry(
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
                    transform: Some(report.relocation.transform_version),
                })?;
                Ok(selected)
            },
        );
        match (made, earlier) {
            (Ok(selected), _) => Ok((dir, selected)),
            (Err(err), Some((earlier, store))) => earlier.instead(logical, &store, err),
            (Err(err), None) => Err(err),
        }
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
            mut vendor,
        } = selection;
        let closure = &resolved.closure;

        let inputs = |offline| inputs::for_plan(self.snapshot, self.cache, closure, offline);
        if let Some((receipt, store, builds)) = entry.existing()? {
            // Noted here, as a missing input is the error if there is one.
            let mut refused = false;
            let restored = inputs::restore(offline, inputs, |inputs| {
                // The attempt with inputs is the last one.
                #[cfg(target_os = "linux")]
                let with_inputs = inputs
                    .and_then(|_| vendor.take())
                    .map(|v| v.with_inputs(inputs));
                #[cfg(target_os = "linux")]
                let vendor = with_inputs.as_ref().or(vendor.as_ref());
                let restore = || {
                    #[cfg(target_os = "linux")]
                    if let Some(v) = vendor {
                        let dirs = (store.as_path(), builds.as_path());
                        return v.request.restore_package(&receipt, client, dirs);
                    }
                    receipt.restore_package(
                        self.snapshot,
                        closure,
                        name,
                        client,
                        BuildDirs::new(&store, &builds),
                        self.plan_options(inputs),
                    )
                };
                restore().map_err(|err| {
                    let err = err.into();
                    refused |= !is_unavailable(&err, &store);
                    err
                })
            });
            let package = match restored {
                Err(err) if refused => return Err(err.wrap_err(Refused)),
                restored => restored?,
            };
            return select(&entry, package);
        }
        ensure!(!offline, OFFLINE_MISS);
        ensure!(
            check_sandbox()? == SandboxCheck::Verified,
            "could not verify the build sandbox"
        );
        let inputs = inputs(offline)?;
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

/// Something else than a missing file stopped a finished build from being
/// restored, such as a wrong signature or hash.
#[derive(Debug, thiserror::Error)]
#[error("restoring a finished local Nix build")]
struct Refused;

/// Whether a finished build with its originals in `store` could not be made
/// again only because something is missing, there is no space, or this version
/// refuses the package. Anything that can also be a wrong signature or hash is
/// not among these.
fn is_unavailable(err: &eyre::Report, store: &Path) -> bool {
    use io::ErrorKind::*;
    if err.is::<Refused>() {
        return false;
    }
    err.chain().any(|cause| {
        if let Some(err) = cause.downcast_ref::<io::Error>() {
            return matches!(err.kind(), StorageFull | QuotaExceeded | ReadOnlyFilesystem);
        }
        match cause.downcast_ref::<BuildError>() {
            Some(BuildError::Unsupported(_)) => true,
            Some(BuildError::Io(err)) => matches!(err.kind(), NotFound | Unsupported),
            // A locked input that is no longer cached.
            Some(BuildError::Fetch { source, .. }) => {
                !matches!(source.kind(), InvalidData | UnexpectedEof | Unsupported)
            }
            // A damaged original is still there.
            Some(BuildError::Cache(jdix_store::Error::Store { path, .. })) => path
                .strip_prefix("/nix/store/")
                .is_some_and(|name| matches!(store.join(name).try_exists(), Ok(false))),
            _ => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_no_check_refused_leaves_the_earlier_build() -> Result<()> {
        use jdix_store::Error::{Metadata, Store};
        let store = tempfile::tempdir()?;
        std::fs::write(store.path().join("there"), "")?;
        let unavailable = |err: eyre::Report| is_unavailable(&err, store.path());
        let original = |name: &str| {
            let path = format!("/nix/store/{name}");
            let source = io::Error::other("missing or damaged");
            BuildError::from(Store { path, source })
        };
        let fetch = |source: io::ErrorKind| BuildError::Fetch {
            url: "https://example.org/".into(),
            source: source.into(),
        };
        for err in [
            original("gone"),
            fetch(io::ErrorKind::Other),
            io::Error::from(io::ErrorKind::NotFound).into(),
            io::Error::from(io::ErrorKind::StorageFull).into(),
            BuildError::Unsupported("package".into()),
        ] {
            assert!(unavailable(eyre::Report::from(err).wrap_err("context")));
        }
        assert!(unavailable(
            io::Error::from(io::ErrorKind::QuotaExceeded).into()
        ));
        for err in [
            original("there"),
            fetch(io::ErrorKind::InvalidData),
            io::Error::from(io::ErrorKind::InvalidData).into(),
            BuildError::Invalid("hash".into()),
            BuildError::from(Metadata {
                path: "path".into(),
                reason: "no valid trusted signature",
            }),
        ] {
            assert!(!unavailable(err.into()));
        }
        // Nothing hides what else was wrong.
        let missing = eyre::Report::from(fetch(io::ErrorKind::Other));
        assert!(!unavailable(missing.wrap_err(Refused)));
        Ok(())
    }

    #[test]
    fn a_build_that_changes_while_it_is_made_again_is_not_used() -> Result<()> {
        use crate::backend::nix_backend::flake::{generation::hash_prefix_tree, runtime::Lease};
        let store = tempfile::tempdir()?;
        let lease = std::sync::Arc::new(Lease::acquire(store.path())?);
        for changes in [false, true] {
            let dir = output::Prefix::new(store.path(), &lease)?;
            let prefix = dir.path.join("r");
            std::fs::create_dir(&prefix)?;
            let selected = prefix.join("output");
            std::fs::write(&selected, "earlier")?;
            let earlier = Earlier {
                dir,
                selected: selected.clone(),
                digest: hash_prefix_tree(&prefix)?,
                current: false,
            };
            earlier.verify()?;
            // This is when the attempt fails.
            if changes {
                std::fs::write(&selected, "changed")?;
            }
            let full = io::Error::from(io::ErrorKind::StorageFull);
            let used = earlier.instead("output", store.path(), full.into());
            if changes {
                let err = used.map(|_| ()).unwrap_err();
                assert!(err.to_string().ends_with("was modified"));
            } else {
                assert_eq!(used?.1, selected);
            }
        }
        Ok(())
    }
}
