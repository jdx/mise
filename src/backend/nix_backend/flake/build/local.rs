use super::super::generation::{Entry, OFFLINE_MISS};
use super::super::runtime::Lease;
use super::{Local, go, output};
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::{Client, Report};
use mise_pkg_nix_build::{
    BuildError, LocalPackage, ResolvedInstallable, SandboxCheck, check_sandbox,
};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::Path;

// An ordinary v4 derivation names a path for every output. A fixed or
// content-addressed output can have any name, including a sibling of out.
fn ordinary_outputs(drv: &serde_json::Value) -> bool {
    let Some(outputs) = drv["outputs"].as_object() else {
        return false;
    };
    !outputs.is_empty()
        && outputs.values().all(|output| {
            matches!(output.as_object(), Some(fields) if fields.len() == 1)
                && output["path"].as_str().is_some_and(|path| !path.is_empty())
        })
}

pub(super) struct Prepared<'a> {
    resolved: &'a ResolvedInstallable,
    name: &'a str,
    vendor: Option<go::Vendor<'a>>,
    dependency_keys: std::collections::BTreeSet<String>,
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
            "local-package-v4",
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
            self.dependencies,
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
        let closure = &resolved.closure;
        let mut dependency_keys = std::collections::BTreeSet::new();
        for drv in self.dependencies {
            let input = closure.derivations.get(drv)
                .filter(|input| drv != &closure.drv_path &&
                    ordinary_outputs(&input.json))
                .ok_or_else(|| eyre!("--build-dependency requires the exact .drv path of an ordinary dependency of the selected output"))?;
            if let Some((_, toolchain)) = self.go.and_then(|go| go.vendor.as_ref()) {
                ensure!(
                    !input.outputs.values().any(|path| path == toolchain),
                    "--go-toolchain must come from the signed cache"
                );
            }
            dependency_keys.extend(
                input
                    .outputs
                    .values()
                    .filter_map(|out| mise_pkg::narinfo_path(out)),
            );
        }
        let vendor = match self.go {
            Some(go) => go.vendor_request(self.snapshot, (closure, name))?,
            None => None,
        };
        Ok(Prepared {
            resolved,
            name,
            vendor,
            dependency_keys,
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
            mut vendor,
            dependency_keys,
        } = selection;
        let closure = &resolved.closure;
        let entry = self.entry(root, (resolved, name), offline)?;

        if let Some((receipt, store, builds)) = entry.existing()? {
            let dirs = (store.as_path(), builds.as_path());
            let package = match (&vendor, self.go) {
                (Some(v), _) => v.request.restore_package(&receipt, client, dirs)?,
                (None, Some(go)) => receipt.restore_package_with_public_go_proxy(
                    self.snapshot,
                    (closure, name),
                    client,
                    dirs,
                    &go.policy,
                )?,
                (None, None) if let Some(trees) = self.trees => {
                    trees.restore_package(&receipt, self.snapshot, (closure, name), client, dirs)?
                }
                (None, None) => {
                    receipt.restore_package(self.snapshot, (closure, name), client, dirs)?
                }
            };
            return select(package);
        }
        ensure!(!offline, OFFLINE_MISS);
        ensure!(
            check_sandbox()? == SandboxCheck::Verified,
            "could not verify the Linux build sandbox"
        );

        let (mut work, store, builds) = entry.stage()?;
        let missing = mise_pkg::narinfo_path(&closure.outputs()[name])
            .ok_or_else(|| eyre!("invalid output path"))?;
        // Only approved inputs may fall back on a definite narinfo miss.
        // Check the actual planner selections again before any execution.
        let mut approved = std::collections::BTreeMap::new();
        if let Some(go) = self.go
            && vendor.is_none()
        {
            for (path, drv) in &closure.derivations {
                if go.approves(&drv.json)
                    && let Some(output) = drv.outputs.get("out")
                    && let Some(key) = mise_pkg::narinfo_path(output)
                {
                    approved.insert(path, key);
                }
            }
        }
        let vendor_key = vendor.as_ref().map(|v| v.key.clone());
        let cache = |key: &str| {
            if key == missing {
                return Err(io::ErrorKind::NotFound.into());
            }
            fetch(key).map_err(|e| {
                let error = output::cache_error(key, e);
                if error.kind() != io::ErrorKind::NotFound
                    || vendor_key.as_deref() == Some(key)
                    || dependency_keys.contains(key)
                    || approved.values().any(|narinfo| narinfo == key)
                {
                    return error;
                }
                // Keep the miss fatal, but identify the exact builder to review.
                if let Some((drv, _)) = closure.derivations.iter().find(|(drv, input)| {
                    *drv != &closure.drv_path
                        && ordinary_outputs(&input.json)
                        && input.outputs.values().any(|out| mise_pkg::narinfo_path(out).as_deref() == Some(key))
                }) {
                    return io::Error::other(format!(
                        "dependency {drv} is missing from the signed cache. For build inputs, review the builder before using --build-dependency. Signed outputs require all references in the signed cache."
                    ));
                }
                // Downloads (fixed-output derivations) and sources have no
                // approval here yet. Say which one instead of "entity not found".
                match output::describe_miss(closure, key) {
                    Some(what) => io::Error::other(format!(
                        "{what} is missing from the signed cache, and a local build cannot fetch it"
                    )),
                    None => io::Error::other(error),
                }
            })
        };
        let recorded = match (&mut vendor, self.go) {
            (Some(v), _) => {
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
            (None, Some(go)) => self.snapshot.plan_recorded_with_public_go_proxy(
                (closure, name),
                client,
                (&store, &builds),
                &go.policy,
                cache,
            ),
            (None, None) if let Some(trees) = self.trees => trees.plan_recorded(
                self.snapshot,
                (closure, name),
                client,
                (&store, &builds),
                cache,
            ),
            (None, None) => {
                self.snapshot
                    .plan_recorded((closure, name), client, &store, &builds, cache)
            }
        }
        .wrap_err("planning a local build with signed dependencies")?;
        ensure!(
            recorded.plan().builds().contains(&closure.drv_path)
                && recorded
                    .plan()
                    .builds()
                    .iter()
                    .all(|drv| drv == &closure.drv_path || self.dependencies.contains(drv))
                && recorded
                    .plan()
                    .fetches()
                    .iter()
                    .all(|drv| approved.contains_key(drv)),
            "local plan requires unapproved dependency builders or downloads"
        );
        let running = lease.before_launch()?;
        // Keep the inputs and blocker on an ambiguous execution failure.
        let work = work.keep();
        let (package, receipt) = match (vendor, self.go) {
            (None, Some(go)) => {
                let mut downloads = go.downloads();
                recorded
                    .realize_trusted_with_downloads(|url| downloads.request(url, &mut modules))?
            }
            _ => recorded.realize_trusted()?,
        };
        running.finish()?;
        let result = select(package)?;
        entry.publish(&work, &receipt)?;
        Ok(result)
    }
}

#[test]
fn ordinary_build_approval_checks_every_output_by_kind() {
    use serde_json::json;
    let ordinary = json!({"path": "abc-result"});
    let fixed = json!({"hash":"sha256-test", "method":"nar"});
    assert!(ordinary_outputs(&json!({"outputs":{"dev":ordinary}})));
    assert!(ordinary_outputs(
        &json!({"outputs":{"dev":ordinary,"out":ordinary}})
    ));
    for outputs in [
        json!({"dev":fixed}),
        json!({"out":ordinary,"dev":fixed}),
        json!({"doc":{"method":"nar","hashAlgo":"sha256"}}),
        json!({"out":{"path":"abc","hash":"unexpected"}}),
        json!({"doc":{}}),
        json!({}),
    ] {
        assert!(!ordinary_outputs(&json!({"outputs":outputs})), "{outputs}");
    }
}
