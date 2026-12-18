use super::super::generation::{Entry, OFFLINE_MISS};
use super::{Local, output};
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::{Client, Report};
use mise_pkg_nix_build::{ResolvedInstallable, SandboxCheck, check_sandbox};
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
            "local-package-v3",
            root.as_os_str().as_encoded_bytes(),
            self.project.as_os_str().as_encoded_bytes(),
            self.snapshot.nar_hash(),
            &closure.attribute,
            &closure.drv_path,
            name,
            &closure.outputs()[name],
            self.go.map(|go| &go.versions),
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

    pub(super) fn realize<R: Read>(
        self,
        (resolved, name): (&ResolvedInstallable, &str),
        root: &Path,
        client: &Client,
        dir: &output::Prefix,
        offline: bool,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Report> {
        let closure = &resolved.closure;
        let mut dependency_keys = std::collections::BTreeSet::new();
        for drv in self.dependencies {
            let input = closure.derivations.get(drv)
                .filter(|input| drv != &closure.drv_path &&
                    ordinary_outputs(&input.json))
                .ok_or_else(|| eyre!("--build-dependency requires the exact .drv path of an ordinary dependency of the selected package"))?;
            dependency_keys.extend(
                input
                    .outputs
                    .values()
                    .filter_map(|out| mise_pkg::narinfo_path(out)),
            );
        }
        let entry = self.entry(root, (resolved, name), offline)?;
        let prefix = dir.path.join("r");

        if let Some((receipt, store, builds)) = entry.existing()? {
            let target = (&*prefix, &*prefix);
            let report = match self.go {
                Some(go) => receipt.replay_with_public_go_proxy(
                    self.snapshot,
                    (closure, name),
                    client,
                    (&store, &builds),
                    &go.policy,
                    target,
                )?,
                None => receipt.replay(
                    self.snapshot,
                    (closure, name),
                    client,
                    &store,
                    &builds,
                    target,
                )?,
            };
            return Ok(report.relocation);
        }
        ensure!(!offline, OFFLINE_MISS);
        ensure!(
            check_sandbox()? == SandboxCheck::Verified,
            "could not verify the Linux build sandbox"
        );

        let (work, store, builds) = entry.stage()?;
        let missing = mise_pkg::narinfo_path(&closure.outputs()[name])
            .ok_or_else(|| eyre!("invalid output path"))?;
        // Only approved inputs may fall back on a definite narinfo miss.
        // Check the actual planner selections again before any execution.
        let mut approved = std::collections::BTreeMap::new();
        if let Some(go) = self.go {
            for (path, drv) in &closure.derivations {
                if go.approves(&drv.json)
                    && let Some(output) = drv.outputs.get("out")
                    && let Some(key) = mise_pkg::narinfo_path(output)
                {
                    approved.insert(path, key);
                }
            }
        }
        let cache = |key: &str| {
            if key == missing {
                return Err(io::ErrorKind::NotFound.into());
            }
            fetch(key).map_err(|e| {
                let error = output::cache_error(key, e);
                if error.kind() != io::ErrorKind::NotFound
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
                io::Error::other(error)
            })
        };
        let recorded = match self.go {
            Some(go) => self.snapshot.plan_recorded_with_public_go_proxy(
                (closure, name),
                client,
                (&store, &builds),
                &go.policy,
                cache,
            ),
            None => self
                .snapshot
                .plan_recorded((closure, name), client, &store, &builds, cache),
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
        let running = dir.lease.before_launch()?;
        // Keep the inputs and blocker on an ambiguous execution failure.
        let work = work.keep();
        let (report, receipt) = match self.go {
            Some(go) => {
                let mut downloads = go.downloads();
                recorded.execute_trusted_with_downloads(
                    |url| downloads.fetch(url),
                    &prefix,
                    &prefix,
                )?
            }
            None => recorded.execute_trusted(&prefix, &prefix)?,
        };
        running.finish()?;
        ensure!(
            report
                .relocation
                .objects
                .first()
                .is_some_and(|o| o.source.store_path == closure.outputs()[name]),
            "unexpected local build output"
        );

        entry.publish(&work, &receipt)?;
        Ok(report.relocation)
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
