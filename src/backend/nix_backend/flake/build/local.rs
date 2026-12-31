use super::super::asked;
use super::super::generation::{
    Entry, OFFLINE_MISS, Origin, RetainedBuild, Reusable, replace_hint,
};
use super::super::inputs;
use super::super::runtime::Lease;
use super::super::sandbox;
use super::go;
use super::{Local, output};
use jdix_lib::nix::{Client, Report};
use jdix_nix_build::{
    BuildDirs, BuildError, FetchedSources, LocalPackage, MissingOfflineInput, PlanOptions,
    ResolvedInstallable, SandboxCheck,
};
use jdx_err::{Result, WrapErr, ensure, err};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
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
    /// The record without which the package is built again.
    pin: PathBuf,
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

    /// Use this one if `err`, from making it again, is [Unavailable].
    fn instead(self, logical: &str, err: jdx_err::Report) -> Result<(output::Prefix, PathBuf)> {
        if !err.is::<Unavailable>() {
            let hint = match inputs::is_wrong(&err) {
                true => String::new(),
                false => replace_hint(&self.pin, &err),
            };
            return Err(err.wrap_err(format!(
                "could not relocate {logical} again{hint}. The earlier output is {}",
                self.selected.display()
            )));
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
        pin: entry.pin().to_owned(),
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

    /// What a finished build of this package is recorded under.
    fn key(&self, root: &Path, (resolved, name): (&ResolvedInstallable, &str)) -> Result<[u8; 32]> {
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
            go::Approvals::key(self.go),
        ))?);
        Ok(key.into())
    }

    /// Where a finished build of this package is, if mise built it.
    pub(super) fn generations(
        &self,
        root: &Path,
        package: (&ResolvedInstallable, &str),
    ) -> Result<PathBuf> {
        let key = hex::encode(self.key(root, package)?);
        Ok(root.join("runtime/local").join(key))
    }

    /// `no_answer`, the error of asking the cache, if there is a finished build to use
    /// instead. This does not check that build.
    pub(super) fn finished(
        &self,
        root: &Path,
        package: (&ResolvedInstallable, &str),
        no_answer: jdx_err::Report,
    ) -> Result<jdx_err::Report> {
        let pinned = self
            .key(root, package)
            .and_then(|key| Entry::pinned(self.data, key));
        match pinned {
            Ok(true) => Ok(no_answer),
            Ok(false) => Err(no_answer),
            Err(err) => asked::instead(
                &package.0.closure.outputs()[package.1],
                &no_answer,
                Err(err),
            ),
        }
    }

    fn entry(
        &self,
        root: &Path,
        package: (&ResolvedInstallable, &str),
        offline: bool,
    ) -> Result<Entry> {
        let entry = Entry::lock(
            self.data,
            self.project,
            root,
            self.key(root, package)?,
            offline.then_some(OFFLINE_MISS),
        )?;
        let origin = Origin::new(
            (self.project, self.flake_dir),
            self.snapshot.nar_hash(),
            &package.0.closure.attribute,
            ("package", package.1),
        )?;
        let output = package.0.closure.outputs()[package.1].clone();
        Ok(entry.with_origin(origin.with_output(output)))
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
            .ok_or_else(|| err!("invalid Nix store path {logical}"))?;
        let entry = self.entry(root, (selection.resolved, selection.name), offline)?;
        let mut earlier = None;
        if entry.existing()?.is_some()
            && let Some(found) = earlier_build(&entry, root, logical, store_name, &dir.lease)?
        {
            // Without its inputs, relocating it again would mean to build it again.
            if found.current || entry.is_emptied()? {
                return Ok((found.dir, found.selected));
            }
            info!("relocating {logical} again, as another version of mise did it last");
            earlier = Some(found);
        }
        entry.need_inputs(offline)?;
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
                    .ok_or_else(|| err!("invalid flake build prefix name"))?;
                // Relocation shortens a name that leaves no room for the prefix.
                let name = selected
                    .strip_prefix(&prefix)?
                    .to_str()
                    .ok_or_else(|| err!("invalid flake build output name"))?;
                let build = RetainedBuild {
                    id: id.to_owned(),
                    digest,
                    alias: (name != store_name).then(|| name.to_owned()),
                    transform: Some(report.relocation.transform_version),
                };
                if let Err(err) = entry.publish_retained_build(&build) {
                    // Every attempt would leave another copy that nothing uses.
                    dir.retained = entry.may_retain(&build.id);
                    return Err(err);
                }
                Ok(selected)
            },
        );
        match (made, earlier) {
            (Ok(selected), _) => Ok((dir, selected)),
            (Err(err), Some(earlier)) => earlier.instead(logical, err),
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
        entry.need_inputs(offline)?;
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
            let attempts = Attempts::default();
            let load = |offline| attempts.run(|| inputs(offline), inputs::is_missing);
            let restored = inputs::restore(offline, load, |inputs| {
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
                attempts.run(|| Ok(restore()?), |err| is_missing(err, &store))
            });
            let package = attempts.finish(restored)?;
            // Only space can be missing from here on.
            let attempts = Attempts::default();
            return attempts.finish(attempts.run(|| select(&entry, package), |_| false));
        }
        ensure!(!offline, OFFLINE_MISS);
        ensure!(
            sandbox::check()? == SandboxCheck::Verified,
            "could not verify the build sandbox"
        );
        let inputs = inputs(offline)?;
        #[cfg(target_os = "linux")]
        let mut vendor = vendor.map(|vendor| vendor.with_inputs(inputs.as_ref()));

        // Until the last statement, so that an interrupted mise also cleans up.
        let _build = super::super::runtime::interrupt::build()?;
        // The project's shells and the state before an edit can have the same derivations.
        // Vendoring takes nothing, as it plans in its own way. Others can take from its builds:
        // the vendored modules have a pinned hash, and the derivations are the same.
        #[cfg(target_os = "linux")]
        let has_vendor = vendor.is_some();
        #[cfg(not(target_os = "linux"))]
        let has_vendor = false;
        let reusable = match has_vendor {
            true => Reusable::default(),
            false => entry.reusable(),
        };
        let (mut work, store, builds) = entry.stage()?;
        let missing = jdix_lib::narinfo_path(&closure.outputs()[name])
            .ok_or_else(|| err!("invalid output path"))?;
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
                self.plan_options(inputs.as_ref())
                    .with_earlier_builds(&reusable.downloads),
                cache,
            )
        };
        #[cfg(target_os = "linux")]
        let recorded = match vendor.as_mut() {
            Some(v) => {
                // mise-pkg plans vendored Go modules without the sources
                // evaluation fetched, so the build could not find them.
                ensure!(
                    self.fetched.sources().fetched().next().is_none(),
                    "--go-vendor cannot build a flake whose evaluation fetched sources itself \
                     (fetchTarball, fetchTree)"
                );
                // Planning can launch bin/go. Keep its generation and GC
                // blocker if the supervisor cannot confirm completion.
                let mut downloads = v.approvals.downloads(&builds);
                let running = lease.before_launch()?;
                work.disable_cleanup(true);
                let plan = v.request.plan_trusted(
                    client,
                    (&store, &builds),
                    Default::default(),
                    &cache,
                    |url| downloads.request(url, &mut modules),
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
        let mut recorded = recorded.wrap_err("planning a local build")?;
        // An uncached fixed output is downloaded, or taken from an earlier build, rather than
        // built.
        let plan = recorded.plan();
        ensure!(
            [plan.builds(), plan.fetches(), plan.reused()]
                .iter()
                .any(|planned| planned.contains(&closure.drv_path)),
            "unexpected local plan without the selected package"
        );
        recorded
            .take_finished(&reusable.finished)
            .wrap_err("reusing earlier local builds of the project")?;
        super::super::runtime::announce(recorded.plan(), &resolved.ignored_nix_config);
        let flake = self.project.join(OsStr::from_bytes(self.flake_dir));
        go::check_builders(self.go, recorded.plan(), closure, &flake)?;
        let running = lease.before_launch()?;
        // Keep the inputs and blocker on an ambiguous execution failure.
        work.disable_cleanup(true);
        // Vendoring fetched its modules while planning. Otherwise only the
        // reviewed public modules may reach the Go proxy, and every other
        // fixed output is downloaded by its pinned hash.
        let realize = || match self.go.filter(|go| go.is_public()) {
            Some(go) => go.realize_public(
                (&flake, closure),
                &builds,
                &mut modules,
                super::super::runtime::download,
                |send, choose| recorded.realize_trusted_choosing(send, choose),
            ),
            None => recorded.realize_trusted_with_requests(go::upstream(
                self.go.filter(|_| !has_vendor),
                &builds,
                &mut modules,
                super::super::runtime::download,
            )),
        };
        let realized = super::super::build_output::reported(realize);
        if running.finish_if_stopped(&realized)? {
            work.disable_cleanup(false);
        }
        let (package, receipt) =
            realized.map_err(|err| super::super::git_source::explain(err, closure))?;
        let result = select(&entry, package)?;
        let work = work.keep();
        entry.publish(&work, &receipt, false)?;
        Ok(result)
    }
}

/// A finished build could not be made again only because an original is missing
/// or there is no space. No check failed. Whatever is not known to be that does
/// not get this.
#[derive(Debug, thiserror::Error)]
#[error("restoring a finished local Nix build")]
struct Unavailable;

/// The attempts to do one thing. One failed check in any of them counts, even if
/// it is not the error that the attempt, or the last attempt, ended with.
#[derive(Default)]
struct Attempts {
    /// The first thing that was wrong.
    refused: RefCell<Option<String>>,
}

impl Attempts {
    /// `missing` tells whether an error is about something that isn't there.
    fn run<T>(
        &self,
        attempt: impl FnOnce() -> Result<T>,
        missing: impl Fn(&jdx_err::Report) -> bool,
    ) -> Result<T> {
        // jdix goes on after some failed checks: an object from the cache with
        // another hash than the pinned one is built instead, and then it is an
        // input of that build that is missing.
        let (result, reports) = jdix_core::checks::watch_all(attempt);
        if let Err(err) = &result {
            // Reports of what is only missing don't count, and don't hide it either.
            let failed = reports
                .first_failed()
                .map(|report| report.text().to_owned());
            let harmless = missing(err) || is_full(err);
            let refused = failed.or_else(|| (!harmless).then(|| format!("{err:#}")));
            let mut first = self.refused.borrow_mut();
            *first = first.take().or(refused);
        }
        result
    }

    fn finish<T>(&self, result: Result<T>) -> Result<T> {
        result.map_err(|err| match self.refused.take() {
            None => err.wrap_err(Unavailable),
            Some(refused) if format!("{err:#}").contains(&refused) => err,
            Some(refused) => err.wrap_err(refused),
        })
    }
}

/// The system refused to write. No check has these errors.
fn is_full(err: &jdx_err::Report) -> bool {
    use io::ErrorKind::*;
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<io::Error>())
        .any(|cause| {
            matches!(
                cause.kind(),
                StorageFull | QuotaExceeded | ReadOnlyFilesystem
            )
        })
}

/// Whether restoring from the originals in `store` failed as one of them is not
/// there.
fn is_missing(err: &jdx_err::Report, store: &Path) -> bool {
    let is_gone = |path: &str| {
        path.strip_prefix("/nix/store/").is_some_and(|name| {
            // A dangling link is there.
            let found = store.join(name).symlink_metadata();
            found.is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
        })
    };
    // The receipt or the store doesn't have a file. Other errors here can be about a
    // wrong one.
    let is_miss = |source: &io::Error| MissingOfflineInput::of(source).is_some();
    err.chain()
        .any(|cause| match cause.downcast_ref::<BuildError>() {
            // The directory of an output that was built here. One that lacks
            // a file is an invalid output instead.
            Some(BuildError::Io(err)) => err.kind() == io::ErrorKind::NotFound,
            // The receipt has no metadata for it, as it came from an input.
            Some(BuildError::Fetch { source, .. }) => is_miss(source),
            // A damaged original is still there.
            Some(BuildError::Cache(jdix_store::Error::Store { path, source })) => {
                is_miss(source) && is_gone(path)
            }
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn miss() -> io::Error {
        MissingOfflineInput::new("a.narinfo").into()
    }

    fn fetch(source: impl Into<io::Error>) -> BuildError {
        BuildError::Fetch {
            url: "https://example.org/".into(),
            source: source.into(),
        }
    }

    #[test]
    fn only_a_missing_original_or_no_space_leaves_the_earlier_build() -> Result<()> {
        use jdix_store::Error::{Metadata, Store};
        let store = tempfile::tempdir()?;
        std::fs::write(store.path().join("there"), "")?;
        std::os::unix::fs::symlink("nowhere", store.path().join("dangling"))?;
        let unavailable = |err: BuildError| {
            let attempts = Attempts::default();
            let failed = attempts.run(
                || Err::<(), _>(jdx_err::Report::from(err).wrap_err("context")),
                |err| is_missing(err, store.path()),
            );
            attempts.finish(failed).unwrap_err().is::<Unavailable>()
        };
        let original = |name: &str, source: io::Error| {
            let path = format!("/nix/store/{name}");
            BuildError::from(Store { path, source })
        };
        for err in [
            original("gone", miss()),
            fetch(miss()),
            io::Error::from(io::ErrorKind::NotFound).into(),
            io::Error::from(io::ErrorKind::StorageFull).into(),
            io::Error::from(io::ErrorKind::QuotaExceeded).into(),
        ] {
            assert!(unavailable(err));
        }
        for err in [
            original("there", miss()),
            original("dangling", miss()),
            original("gone", io::Error::other("hash mismatch")),
            // Only the text is the same.
            fetch(io::Error::other(miss().to_string())),
            fetch(io::Error::other("hash mismatch")),
            fetch(io::ErrorKind::InvalidData),
            io::Error::from(io::ErrorKind::InvalidData).into(),
            io::Error::from(io::ErrorKind::Unsupported).into(),
            BuildError::Invalid("hash".into()),
            // This can be about a hash, too.
            BuildError::Unsupported("package".into()),
            BuildError::from(Metadata {
                path: "path".into(),
                reason: "no valid trusted signature",
            }),
        ] {
            assert!(!unavailable(err));
        }
        Ok(())
    }

    #[test]
    fn a_failed_check_in_any_attempt_counts() {
        use jdix_core::checks::{missing as gone, refused};
        let missing = |reports: &[fn(&str)]| {
            for report in reports {
                report("/nix/store/a: entity not found");
            }
            Err::<(), _>(fetch(io::ErrorKind::NotFound).into())
        };
        let gone: fn(&str) = |what| gone(what);
        // Something damaged can lack a file, too.
        let wrong: fn(&str) = |what| refused(what);
        for (attempts, allowed) in [
            (&[&[][..], &[gone]][..], true),
            (&[&[gone], &[]], true),
            (&[&[], &[wrong]], false),
            (&[&[wrong], &[]], false),
            (&[&[wrong, gone]], false),
            (&[&[gone, wrong]], false),
        ] {
            let all = Attempts::default();
            let mut last = Ok(());
            for failed in attempts {
                last = all.run(|| missing(failed), |_| true);
            }
            let err = all.finish(last).unwrap_err();
            assert_eq!(err.is::<Unavailable>(), allowed);
            assert_eq!(format!("{err:#}").contains("/nix/store/a"), !allowed);
        }
        // An error that nothing knows is one, too.
        let all = Attempts::default();
        assert!(all.run(|| missing(&[]), |_| false).is_err());
        let last = all.run(|| missing(&[]), |_| true);
        assert!(!all.finish(last).unwrap_err().is::<Unavailable>());
    }

    #[test]
    fn only_a_wrong_build_is_to_be_deleted() -> Result<()> {
        use crate::backend::nix_backend::flake::runtime::Lease;
        let store = tempfile::tempdir()?;
        let lease = std::sync::Arc::new(Lease::acquire(store.path())?);
        let os = |errno: nix::errno::Errno| io::Error::from_raw_os_error(errno as i32);
        let full = BuildError::Io(os(nix::errno::Errno::ENOSPC));
        for (err, hint) in [
            (BuildError::Invalid("hash".into()).into(), true),
            (
                BuildError::from(os(nix::errno::Errno::ENOTDIR)).into(),
                true,
            ),
            (
                BuildError::from(os(nix::errno::Errno::EACCES)).into(),
                false,
            ),
            (BuildError::from(os(nix::errno::Errno::EIO)).into(), false),
            (jdx_err::Report::from(full).wrap_err("syncing"), false),
        ] {
            let dir = output::Prefix::new(store.path(), &lease)?;
            let earlier = Earlier {
                selected: dir.path.join("r/output"),
                dir,
                digest: [0; 32],
                current: false,
                pin: "/pins/key".into(),
            };
            let output = earlier.selected.display().to_string();
            let err: jdx_err::Report = err;
            let err = earlier.instead("output", err).err().unwrap().to_string();
            assert!(err.ends_with(&format!(". The earlier output is {output}")));
            let says = err.contains("delete /pins/key and run this again with network access");
            assert_eq!(says, hint, "{err}");
        }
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
                pin: "pin".into(),
            };
            earlier.verify()?;
            // This is when the attempt fails.
            if changes {
                std::fs::write(&selected, "changed")?;
            }
            let full = io::Error::from(io::ErrorKind::StorageFull);
            let full = jdx_err::Report::from(full).wrap_err(Unavailable);
            let used = earlier.instead("output", full);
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
