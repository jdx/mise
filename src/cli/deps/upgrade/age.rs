use std::collections::{BTreeMap, BTreeSet};

use jdx_err::{Result, WrapErr, bail, err};
use jiff::Timestamp;
use serde::Deserialize;

use super::limits::excluded_moved;
use super::{DepsCommand, ProjectLock};
use crate::backend::{VersionInfo, crates_io_versions};

/// How many days ago `cutoff` was, for a manager that counts in those.
pub(super) fn days(cutoff: Timestamp) -> u64 {
    // Match the clock used to resolve the cutoff. A small delay between
    // discovery and execution must not turn 7d into 8d.
    let seconds = crate::duration::elapsed_seconds_ceil(cutoff, crate::duration::process_now());
    seconds.div_ceil(86_400)
}

impl ProjectLock {
    pub(super) fn configure_age(&self, cmd: &mut DepsCommand) {
        let Some(cutoff) = self.cutoff else {
            return;
        };
        match self.provider {
            "bundler" => {
                cmd.args.insert(1, format!("--cooldown={}", days(cutoff)));
            }
            "poetry" => {
                cmd.env.insert(
                    "POETRY_SOLVER_MIN_RELEASE_AGE".into(),
                    days(cutoff).to_string(),
                );
            }
            "uv" => cmd.args.push(format!("--exclude-newer={cutoff}")),
            "npm" => {
                // The tool upgrade and workspace probes may have taken a
                // while. Convert the original deadline only when launching
                // aube. An explicit zero age is a future cutoff.
                let delta = Timestamp::now().as_nanosecond() - cutoff.as_nanosecond();
                let minute = 60_000_000_000;
                let minutes = (delta.max(0) + minute - 1) / minute;
                cmd.env
                    .insert("AUBE_MINIMUM_RELEASE_AGE".into(), minutes.to_string());
                cmd.env
                    .insert("AUBE_MINIMUM_RELEASE_AGE_STRICT".into(), "true".into());
            }
            _ => {}
        }
    }

    pub(super) async fn update_cargo(
        &self,
        cmd: &DepsCommand,
        accepted: Option<String>,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<String> {
        self.resolve_cargo(cmd, accepted, execute, crates_io_versions)
            .await
    }

    /// Runs `cmd` until every package it moves is old enough and within the
    /// limits, asking Cargo for another release of each that is not.
    async fn resolve_cargo(
        &self,
        cmd: &DepsCommand,
        accepted: Option<String>,
        execute: impl Fn(&DepsCommand) -> Result<()>,
        lookup: impl AsyncFn(&str) -> Result<Vec<VersionInfo>>,
    ) -> Result<String> {
        // Cargo 1.97+ can resolve against an independent lockfile. Never
        // expose a candidate, even on cancellation or a hard interruption.
        let original = std::fs::read_to_string(&self.lockfile)?;
        let old = packages(&original)?;
        let temp = super::private_tempdir()?;
        let candidate = temp.path().join("Cargo.lock");
        std::fs::write(&candidate, &original)?;
        let mut cmd = cmd.clone();
        cmd.env.insert(
            "CARGO_RESOLVER_LOCKFILE_PATH".into(),
            candidate
                .to_str()
                .ok_or_else(|| err!("temporary path is not UTF-8"))?
                .into(),
        );
        let mut cache = BTreeMap::new();
        execute(&cmd)?;
        let mut seen = BTreeSet::new();
        let mut unlock = Vec::<String>::new();
        loop {
            if !candidate.symlink_metadata()?.is_file() {
                bail!("invalid Cargo.lock candidate");
            }
            let contents = std::fs::read_to_string(&candidate)?;
            let current = packages(&contents)?;
            let mut blocked = None;
            let mut advanced = false;
            let mut stalled = Vec::new();
            if unlock.is_empty()
                && !seen.insert(current.difference(&old).cloned().collect::<Vec<_>>())
            {
                bail!(
                    "could not satisfy the release cutoff and limits, Cargo repeated a previous resolution"
                );
            }
            'packages: for pkg in current.difference(&old) {
                // The registry filters out yanked versions, so gather
                // exact original identities directly from the input.
                let locked = old
                    .iter()
                    .filter(|p| p.name == pkg.name && p.source == pkg.source)
                    .map(|p| p.version.as_str());
                // One that was not there before has nothing to stay at.
                let excluded =
                    self.limits.excludes(&pkg.name) && old.iter().any(|p| p.name == pkg.name);
                let allowed = self.limits.allows(&pkg.name, &pkg.version);
                if self.cutoff.is_none() && !excluded && allowed {
                    continue;
                }
                let limit = match (excluded, allowed) {
                    (true, _) => Some(excluded_moved(&pkg.name, &pkg.version)),
                    (_, false) => Some(self.limits.disallowed(&pkg.name, &pkg.version)),
                    _ => None,
                };
                if !excluded
                    && pkg.source != "registry+https://github.com/rust-lang/crates.io-index"
                {
                    bail!(
                        "cannot check the releases of {} from {}",
                        pkg.name,
                        pkg.source
                    );
                }
                if !pkg
                    .name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                {
                    bail!("invalid crate name {:?}", pkg.name);
                }
                let any_age = self.cutoff.is_none() || self.age_exclude.contains(&pkg.name);
                if limit.is_none() && (any_age || self.is_fix(&pkg.name, &pkg.version)) {
                    continue;
                }
                // Retrying may keep a version that was already in the input.
                // Downgrading below it can violate a parent's lower bound.
                let versions = if excluded {
                    Ok(Some(newest_first(locked)))
                } else {
                    let releases = match cache.entry(pkg.name.clone()) {
                        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            let mut releases = lookup(&pkg.name).await?;
                            releases.retain(|r| self.limits.allows(&pkg.name, &r.version));
                            entry.insert(releases)
                        }
                    };
                    let is_fix = |version: &str| self.is_fix(&pkg.name, version);
                    match self.cutoff.filter(|_| allowed) {
                        Some(cutoff) => {
                            replacements(releases, &pkg.version, cutoff, locked, is_fix)
                                .wrap_err_with(|| format!("checking {} {}", pkg.name, pkg.version))
                        }
                        None => {
                            let old_enough = |r: &&VersionInfo| {
                                any_age
                                    || is_fix(&r.version)
                                    || published(r).is_some_and(|date| Some(date) <= self.cutoff)
                            };
                            let releases = releases.iter().filter(old_enough);
                            let releases = releases.map(|r| r.version.as_str());
                            Ok(Some(allowed_instead(releases, &pkg.version, locked)))
                        }
                    }
                };
                let versions = match (versions, &limit) {
                    (Ok(None), _) => continue,
                    (Ok(Some(versions)), Some(limit)) if versions.is_empty() => {
                        blocked = Some(err!("{limit}"));
                        continue;
                    }
                    (Ok(Some(versions)), _) => versions,
                    (Err(err), _) => {
                        blocked = Some(err);
                        continue;
                    }
                };
                // A young child can be pinned by another newly selected
                // crate. Try the other candidates before giving up on it.
                let spec = format!("{}@{}", pkg.name, pkg.version);
                for version in versions {
                    let mut precise = cmd.clone();
                    precise.args = vec![
                        "update".into(),
                        "-p".into(),
                        spec.clone(),
                        "--precise".into(),
                        version,
                    ];
                    // Cargo applies --precise to the first -p. Additional
                    // packages can move with it in the same resolution.
                    for other in &unlock {
                        if other != &spec {
                            precise.args.extend(["-p".into(), other.clone()]);
                        }
                    }
                    precise.description = format!("cargo {}", precise.args.join(" "));
                    if let Err(err) = execute(&precise) {
                        self.check_files()?;
                        if contents != std::fs::read_to_string(&candidate)? {
                            return Err(err);
                        }
                        blocked = Some(match &limit {
                            Some(limit) => err.wrap_err(limit.clone()),
                            None => err,
                        });
                        continue;
                    }
                    // A successful retry can move transitives. Recheck the
                    // complete new delta before accepting any resolution.
                    advanced = true;
                    break 'packages;
                }
                stalled.push(spec);
            }
            if advanced {
                unlock.clear();
            } else if unlock.is_empty() && stalled.len() > 1 {
                // Two parents can pin the same child exactly (web-sys and
                // wasm-bindgen-futures both pin js-sys). If no single crate
                // can move, retry this candidate once with those pins free.
                unlock = stalled;
            } else {
                if let Some(err) = blocked {
                    return Err(err);
                }
                let contents = self.settle_cargo_lock(&cmd, &original, contents, &execute);
                self.check_files()?;
                if std::fs::read_to_string(&self.lockfile)? != original {
                    bail!("Cargo.lock changed while its update was checked");
                }
                let contents = if accepted.as_ref() == Some(&original)
                    && super::cargo_lock::only_repoints(&original, &contents)
                {
                    info!("cargo updated no package, keeping Cargo.lock as it was");
                    original.clone()
                } else {
                    contents
                };
                if contents != original
                    && let Err(error) = crate::file::write_atomic(&self.lockfile, &contents)
                {
                    // Directory sync can fail after rename. When the verified
                    // result is already visible, keep its matching manifest.
                    // A rollback write could clobber another writer's changes.
                    if self.check_files().is_err()
                        || std::fs::read_to_string(&self.lockfile).as_ref().ok() != Some(&contents)
                    {
                        return Err(error);
                    }
                    warn!("Cargo.lock was updated but its durability is uncertain: {error:#}");
                }
                return Ok(contents);
            }
        }
    }
}

#[derive(Clone, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
struct Package {
    name: String,
    version: String,
    #[serde(default)]
    source: String,
}

fn packages(contents: &str) -> Result<BTreeSet<Package>> {
    #[derive(Deserialize)]
    struct Lock {
        package: Vec<Package>,
    }
    let lock: Lock = toml::from_str(contents)?;
    Ok(lock
        .package
        .into_iter()
        .filter(|p| !p.source.is_empty())
        .collect())
}

fn published(release: &VersionInfo) -> Option<Timestamp> {
    release.created_at.as_ref()?.parse().ok()
}

fn newest_first<'a>(versions: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let versions: BTreeSet<_> = versions
        .into_iter()
        .filter_map(|v| semver::Version::parse(v).ok())
        .collect();
    versions.into_iter().rev().map(|v| v.to_string()).collect()
}

/// The versions to try in place of `selected`, which the project does not
/// allow: what was locked, the newest of the allowed `releases` that is
/// compatible with it, and the newest of them all, for a requirement that spans
/// several compatible ranges. Next to those, the newest prerelease of each
/// release, for a requirement that asks for one. Cargo knows which of them the
/// requirements take.
fn allowed_instead<'a>(
    releases: impl Iterator<Item = &'a str>,
    selected: &str,
    locked: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let (releases, prereleases): (BTreeMap<_, _>, BTreeMap<_, _>) = releases
        .filter_map(|v| Some((semver::Version::parse(v).ok()?, v)))
        .partition(|(version, _)| version.pre.is_empty());
    // In order, so the last one of a release is its newest.
    let prereleases: BTreeMap<_, _> = prereleases
        .into_iter()
        .map(|(version, v)| ((version.major, version.minor, version.patch), v))
        .collect();
    let compatible = |version: &semver::Version| {
        semver::VersionReq::parse(&format!("^{version}")).is_ok_and(|req| {
            semver::Version::parse(selected).is_ok_and(|selected| req.matches(&selected))
        })
    };
    let near = releases
        .iter()
        .rev()
        .find(|(version, _)| compatible(version));
    let newest = releases.iter().next_back();
    let found = near.into_iter().chain(newest).map(|(_, version)| *version);
    newest_first(
        locked
            .into_iter()
            .chain(found)
            .chain(prereleases.into_values()),
    )
}

fn replacements<'a>(
    releases: &'a [VersionInfo],
    selected: &str,
    cutoff: Timestamp,
    locked: impl IntoIterator<Item = &'a str>,
    is_fix: impl Fn(&str) -> bool,
) -> Result<Option<Vec<String>>> {
    let date = releases
        .iter()
        .find(|r| r.version == selected)
        .and_then(published)
        .ok_or_else(|| err!("no publication date for {selected}"))?;
    if date <= cutoff {
        return Ok(None);
    }
    // Apply Cargo's compatibility rules to crates.io releases only. Cargo
    // still verifies the actual workspace requirements and feature graph.
    let target = semver::Version::parse(selected)?;
    let mut floor = target.clone();
    floor.patch = 0;
    if floor.major != 0 {
        floor.minor = 0;
    } else if floor.minor == 0 {
        floor.patch = target.patch;
    }
    let compatible = semver::VersionReq::parse(&format!("^{floor}"))?;
    // A locked crate may depend on a yanked version that Cargo has
    // already discarded. If Cargo can't restore that graph with --precise,
    // still try the best published alternative. Bound the retries to the
    // original pins and one registry choice, regardless of crate history.
    let compatible_version = |v: &str| {
        let v = semver::Version::parse(v).ok()?;
        (v < target && compatible.matches(&v)).then_some(v)
    };
    let available = releases
        .iter()
        .filter(|r| published(r).is_some_and(|date| date <= cutoff) || is_fix(&r.version))
        .filter_map(|r| compatible_version(&r.version))
        .max();
    let choices: BTreeSet<_> = locked
        .into_iter()
        .filter_map(compatible_version)
        .chain(available)
        .collect();
    if choices.is_empty() {
        bail!("no compatible release before {cutoff}");
    }
    Ok(Some(
        choices.into_iter().rev().map(|v| v.to_string()).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_lock(dir: &std::path::Path) -> ProjectLock {
        ProjectLock {
            manifest: dir.join("Cargo.toml"),
            lockfile: dir.join("Cargo.lock"),
            provider: "cargo",
            age_exclude: BTreeSet::new(),
            fixes: Default::default(),
            security: None,
            limits: Default::default(),
            selected: vec![],
            within_major: false,
            majors: None,
            raised: None,
            cutoff: Some("2026-01-01T00:00:00Z".parse().unwrap()),
            command: DepsCommand {
                inline: false,
                program: "cargo".into(),
                args: vec!["update".into()],
                env: Default::default(),
                cwd: None,
                description: String::new(),
            },
        }
    }

    #[tokio::test]
    async fn tries_published_alternative_when_cargo_cannot_restore_yanked_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let lock = test_lock(dir.path());
        let entry = |version: &str| {
            format!(
                "[[package]]\nname='demo'\nversion='{version}'\nsource='registry+https://github.com/rust-lang/crates.io-index'\n"
            )
        };
        std::fs::write(&lock.manifest, "").unwrap();
        std::fs::write(&lock.lockfile, entry("1.0.1")).unwrap();
        let calls = std::cell::Cell::new(0);
        let execute = |cmd: &DepsCommand| {
            let step = calls.get();
            calls.set(step + 1);
            let version = match step {
                0 => "1.0.2",
                1 => {
                    assert_eq!(cmd.args.last().unwrap(), "1.0.1");
                    bail!("yanked dependency unavailable");
                }
                2 => {
                    assert_eq!(cmd.args.last().unwrap(), "1.0.0");
                    "1.0.0"
                }
                _ => panic!("unexpected extra retry"),
            };
            std::fs::write(&cmd.env["CARGO_RESOLVER_LOCKFILE_PATH"], entry(version))?;
            Ok(())
        };
        lock.resolve_cargo(&lock.command, None, execute, async |_| {
            Ok([("1.0.0", "2025"), ("1.0.2", "2027")]
                .map(|(version, year)| VersionInfo {
                    version: version.into(),
                    created_at: Some(format!("{year}-01-01T00:00:00Z")),
                    ..Default::default()
                })
                .to_vec())
        })
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&lock.lockfile).unwrap(),
            entry("1.0.0")
        );
    }

    #[tokio::test]
    async fn retries_stalled_crates_together_and_rechecks_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let lock = test_lock(dir.path());
        let entry = |name: &str, version: &str| {
            format!(
                "[[package]]\nname='{name}'\nversion='{version}'\nsource='registry+https://github.com/rust-lang/crates.io-index'\n"
            )
        };
        let original = "version=4\npackage=[]\n";
        std::fs::write(&lock.manifest, "").unwrap();
        std::fs::write(&lock.lockfile, original).unwrap();
        let pair = |version| entry("child", version) + &entry("parent", version);
        let expected = pair("1.0.0") + &entry("new", "1.0.0");
        let execute = |cmd: &DepsCommand| {
            assert_eq!(std::fs::read_to_string(&lock.lockfile)?, original);
            let args: Vec<_> = cmd.args.iter().map(String::as_str).collect();
            let data = match args.as_slice() {
                ["update"] => pair("1.1.0"),
                [
                    "update",
                    "-p",
                    "child@1.1.0" | "parent@1.1.0",
                    "--precise",
                    "1.0.0",
                ] => {
                    bail!("locked to the other crate");
                }
                [
                    "update",
                    "-p",
                    "child@1.1.0",
                    "--precise",
                    "1.0.0",
                    "-p",
                    "parent@1.1.0",
                ] => pair("1.0.0") + &entry("new", "1.1.0"),
                ["update", "-p", "new@1.1.0", "--precise", "1.0.0"] => expected.clone(),
                _ => panic!("unexpected command: {args:?}"),
            };
            std::fs::write(&cmd.env["CARGO_RESOLVER_LOCKFILE_PATH"], data)?;
            Ok(())
        };
        lock.resolve_cargo(&lock.command, None, execute, async |_| {
            Ok([("1.0.0", "2025"), ("1.1.0", "2027")]
                .map(|(version, year)| VersionInfo {
                    version: version.into(),
                    created_at: Some(format!("{year}-01-01T00:00:00Z")),
                    ..Default::default()
                })
                .to_vec())
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&lock.lockfile).unwrap(), expected);
    }

    #[tokio::test]
    async fn keeps_the_lockfile_when_cargo_updates_no_package() {
        let dir = tempfile::tempdir().unwrap();
        let lock = test_lock(dir.path());
        let entry = |dependency: &str| {
            let source = "source='registry+https://github.com/rust-lang/crates.io-index'";
            format!(
                "[[package]]\nname='a'\nversion='1.0.0'\n{source}\ndependencies=['b {dependency}']\n\
                 [[package]]\nname='b'\nversion='1.0.0'\n{source}\n\
                 [[package]]\nname='b'\nversion='2.0.0'\n{source}\n"
            )
        };
        std::fs::write(&lock.manifest, "").unwrap();
        std::fs::write(&lock.lockfile, entry("2.0.0")).unwrap();
        let execute = |cmd: &DepsCommand| {
            std::fs::write(&cmd.env["CARGO_RESOLVER_LOCKFILE_PATH"], entry("1.0.0"))?;
            Ok(())
        };
        // Cargo has to have accepted the very lockfile that is kept.
        for (accepted, expected) in [
            (Some(entry("2.0.0")), "2.0.0"),
            (Some(entry("3.0.0")), "1.0.0"),
            (None, "1.0.0"),
        ] {
            std::fs::write(&lock.lockfile, entry("2.0.0")).unwrap();
            let lookup = async |_: &str| panic!("no package is new");
            let contents = lock
                .resolve_cargo(&lock.command, accepted, execute, lookup)
                .await
                .unwrap();
            // The pull request is checked against the contents this returns.
            assert_eq!(contents, entry(expected));
            assert_eq!(std::fs::read_to_string(&lock.lockfile).unwrap(), contents);
        }
    }

    #[tokio::test]
    async fn retry_rechecks_transitives_and_restores_on_failure_or_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let lock = test_lock(dir.path());
        let original = "version=4\npackage=[]\n";
        std::fs::write(&lock.manifest, "").unwrap();
        std::fs::write(&lock.lockfile, original).unwrap();
        let calls = std::cell::Cell::new(0);
        let execute = |cmd: &DepsCommand| {
            let retry = cmd.args.len() > 1;
            if retry {
                assert_eq!(
                    cmd.args,
                    ["update", "-p", "demo@1.1.0", "--precise", "1.0.0"]
                );
            }
            let mut data = String::new();
            for (name, version) in if retry {
                vec![("demo", "1.0.0"), ("other", "2.0.0")]
            } else {
                vec![("demo", "1.1.0")]
            } {
                data.push_str(&format!("[[package]]\nname='{name}'\nversion='{version}'\nsource='registry+https://github.com/rust-lang/crates.io-index'\n"));
            }
            std::fs::write(&cmd.env["CARGO_RESOLVER_LOCKFILE_PATH"], data)?;
            Ok(())
        };
        let result = lock
            .resolve_cargo(&lock.command, None, execute, async |name: &str| {
                if name == "other" {
                    bail!("second lookup failed")
                }
                calls.set(calls.get() + 1);
                Ok([("1.0.0", "2025"), ("1.1.0", "2027")]
                    .map(|(version, year)| VersionInfo {
                        version: version.into(),
                        created_at: Some(format!("{year}-01-01T00:00:00Z")),
                        ..Default::default()
                    })
                    .to_vec())
            })
            .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("second lookup failed")
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(std::fs::read_to_string(&lock.lockfile).unwrap(), original);
        {
            let pending = lock.resolve_cargo(&lock.command, None, execute, async |_| {
                std::future::pending().await
            });
            tokio::pin!(pending);
            assert!(futures_util::poll!(pending).is_pending());
            assert_eq!(std::fs::read_to_string(&lock.lockfile).unwrap(), original);
        }
        assert_eq!(std::fs::read_to_string(&lock.lockfile).unwrap(), original);
    }

    #[tokio::test]
    async fn excluded_and_capped_crates_go_back_to_what_they_may_be() {
        let entry = |name: &str, version: &str| {
            format!(
                "[[package]]\nname='{name}'\nversion='{version}'\nsource='registry+https://github.com/rust-lang/crates.io-index'\n"
            )
        };
        let pair = |aws: &str, rand: &str| entry("aws-config", aws) + &entry("rand", rand);
        let limits = |rand: &str| {
            let allowed = [("rand".to_string(), rand.to_string())].into();
            super::super::limits::Limits::new("cargo", &["aws-*".to_string()], &allowed).unwrap()
        };
        // Without a release age, and with one that 0.8.6 has not reached.
        for (cutoff, range, expected) in [
            (None, "<0.9", Ok("0.8.6")),
            (Some("2026-01-01T00:00:00Z"), "<0.9", Ok("0.8.5")),
            (None, ">=1", Err("0.9.1 is not an allowed version of rand")),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut lock = test_lock(dir.path());
            lock.cutoff = cutoff.map(|cutoff| cutoff.parse().unwrap());
            lock.limits = std::sync::Arc::new(limits(range));
            std::fs::write(&lock.manifest, "").unwrap();
            // Nothing keeps rand at the version it had when none was locked.
            let original = entry("aws-config", "1.0.0");
            std::fs::write(&lock.lockfile, &original).unwrap();
            let execute = |cmd: &DepsCommand| {
                let path = &cmd.env["CARGO_RESOLVER_LOCKFILE_PATH"];
                let now = std::fs::read_to_string(path)?;
                let data = match cmd.args.last().unwrap().as_str() {
                    "update" => pair("1.1.0", "0.9.1"),
                    "1.0.0" => now.replace("1.1.0", "1.0.0"),
                    rand => now.replace("0.9.1", rand),
                };
                std::fs::write(path, data)?;
                Ok(())
            };
            let result = lock
                .resolve_cargo(&lock.command, None, execute, async |name: &str| {
                    assert_eq!(name, "rand", "an excluded crate needs no lookup");
                    Ok([("0.8.5", "2025"), ("0.8.6", "2027"), ("0.9.1", "2025")]
                        .map(|(version, year)| VersionInfo {
                            version: version.into(),
                            created_at: Some(format!("{year}-01-01T00:00:00Z")),
                            ..Default::default()
                        })
                        .to_vec())
                })
                .await;
            let left = std::fs::read_to_string(&lock.lockfile).unwrap();
            match expected {
                Ok(rand) => {
                    result.unwrap();
                    assert_eq!(left, pair("1.0.0", rand));
                }
                Err(why) => {
                    let err = format!("{:#}", result.unwrap_err());
                    assert!(err.contains(why), "{err}");
                    assert_eq!(left, original);
                }
            }
        }
    }

    #[test]
    fn a_capped_crate_can_go_back_to_a_prerelease() {
        let instead = |releases: &[&'static str], selected, locked: &[&'static str]| {
            allowed_instead(releases.iter().copied(), selected, locked.iter().copied())
        };
        // For `>=1.0.0-beta.1, <2` with a limit of `<1.0.0-beta.3`.
        assert_eq!(
            instead(
                &["0.9.0", "1.0.0-beta.1", "1.0.0-beta.2"],
                "1.0.0",
                &["1.0.0-beta.1"]
            ),
            ["1.0.0-beta.2", "1.0.0-beta.1", "0.9.0"]
        );
        // One that Cargo refuses for `^1` does not hide the stable release, and
        // one below the locked version comes after it.
        assert_eq!(
            instead(
                &["1.4.0-rc.1", "1.5.0", "1.6.0-rc.1", "1.6.0-rc.2"],
                "2.0.0",
                &["1.4.0"]
            ),
            ["1.6.0-rc.2", "1.5.0", "1.4.0", "1.4.0-rc.1"]
        );
    }

    #[test]
    fn holds_back_only_young_cargo_releases_and_respects_zero_major() {
        let cutoff = "2026-01-08T00:00:00Z".parse().unwrap();
        let versions = [
            ("0.1.8", 1),
            ("0.2.0", 8),
            ("0.2.1", 9),
            ("0.2.2", 10),
            ("0.3.0", 9),
        ]
        .map(|(version, day)| VersionInfo {
            version: version.into(),
            created_at: Some(format!("2026-01-{day:02}T00:00:00Z")),
            ..Default::default()
        });
        assert_eq!(
            replacements(&versions, "0.2.0", cutoff, [], |_| false).unwrap(),
            None
        );
        assert_eq!(
            replacements(&versions, "0.2.1", cutoff, [], |_| false)
                .unwrap()
                .unwrap(),
            ["0.2.0"]
        );
        assert_eq!(
            replacements(&versions, "0.2.2", cutoff, ["0.2.1"], |_| false)
                .unwrap()
                .unwrap(),
            ["0.2.1", "0.2.0"]
        );
        // A young release that fixes an advisory is one to go back to.
        assert_eq!(
            replacements(&versions, "0.2.2", cutoff, [], |v| v == "0.2.1")
                .unwrap()
                .unwrap(),
            ["0.2.1"]
        );
        let filtered: Vec<_> = versions
            .into_iter()
            .filter(|r| r.version != "0.2.1")
            .collect();
        assert_eq!(
            replacements(&filtered, "0.2.2", cutoff, ["0.2.1"], |_| false)
                .unwrap()
                .unwrap(),
            ["0.2.1", "0.2.0"]
        );
        assert_eq!(
            replacements(&filtered, "0.2.2", cutoff, [], |_| false)
                .unwrap()
                .unwrap(),
            ["0.2.0"]
        );
        assert!(replacements(&filtered, "0.3.0", cutoff, [], |_| false).is_err());
        assert!(replacements(&filtered, "1.0.0", cutoff, [], |_| false).is_err());
    }

    #[test]
    fn an_update_for_advisories_stays_in_the_locked_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut lock = test_lock(dir.path());
        let mut fixes = crate::cli::deps::upgrade::advisories::Fixes::default();
        for (name, version) in [("a", "1.2.0"), ("b", "1.2.0")] {
            fixes.affected.insert((name.into(), version.into()));
        }
        for (name, fix) in [("a", "1.2.1"), ("a", "2.0.1"), ("b", "2.0.1")] {
            let fix = crate::audit::Release::parse("crates.io", fix).unwrap();
            fixes.releases.entry(name.into()).or_default().insert(fix);
        }
        lock.fixes = fixes.into();
        // A regular update may take anything.
        assert!(lock.may_bump_to("a", "1", "2.0.1"));

        lock.security = Some(Default::default());
        assert!(lock.may_bump_to("a", "=1.2.0", "1.2.1"));
        assert!(!lock.may_bump_to("a", "1", "2.0.1"));
        // Its own line has no fix.
        assert!(lock.may_bump_to("b", "^1.2", "2.0.1"));
        // What another package has locked says nothing about the requirement.
        let mut fixes = crate::cli::deps::upgrade::advisories::Fixes::default();
        for version in ["1.0.0", "2.3.0"] {
            fixes.affected.insert(("a".into(), version.into()));
        }
        for fix in ["1.0.1", "3.0.0"] {
            let fix = crate::audit::Release::parse("crates.io", fix).unwrap();
            fixes.releases.entry("a".into()).or_default().insert(fix);
        }
        let mut other = lock.clone();
        other.fixes = fixes.into();
        assert!(other.may_bump_to("a", "2", "3.0.0"));
        assert!(!other.may_bump_to("a", "1", "3.0.0"));
        // No version with an advisory is locked for it.
        assert!(!other.may_bump_to("a", "2.4", "3.0.0"));
        // A fix for another locked version of its line is not one for 1.5.0.
        let mut fixes = crate::cli::deps::upgrade::advisories::Fixes::default();
        for version in ["1.0.0", "1.5.0"] {
            fixes.affected.insert(("a".into(), version.into()));
        }
        for fix in ["1.0.1", "2.0.0"] {
            let fix = crate::audit::Release::parse("npm", fix).unwrap();
            fixes.releases.entry("a".into()).or_default().insert(fix);
        }
        let mut two = lock.clone();
        two.provider = "npm";
        two.fixes = fixes.into();
        assert!(two.may_bump_to("a", "^1.5.0", "2.0.0"));
        assert!(!two.may_bump_to("a", "~1.0.0", "2.0.0"));
        assert!(two.may_bump_to("a", "~1.0.0", "1.0.1"));
        // A requirement for both has to leave the line for 1.5.0.
        assert!(two.may_bump_to("a", "^1.0.0", "2.0.0"));
        // Short of the fix there is nothing to gain, nor when there is no later one.
        assert!(!two.may_bump_to("a", "^1.5.0", "1.6.0"));
        let mut fixes = crate::cli::deps::upgrade::advisories::Fixes::default();
        for version in ["1.0.0", "2.5.0"] {
            fixes.affected.insert(("a".into(), version.into()));
        }
        let fix = crate::audit::Release::parse("npm", "1.0.1").unwrap();
        fixes.releases.entry("a".into()).or_default().insert(fix);
        two.fixes = fixes.into();
        assert!(two.may_bump_to("a", "~1.0.0", "1.0.1"));
        assert!(!two.may_bump_to("a", "^2.5.0", "3.0.0"));
        // A bare version is a caret range for Cargo, and only itself for npm.
        assert!(other.may_bump_to("a", "2.1.0", "3.0.0"));
        let mut fixes = crate::cli::deps::upgrade::advisories::Fixes::default();
        fixes.affected.insert(("a".into(), "2.3.0".into()));
        let fix = crate::audit::Release::parse("npm", "3.0.0").unwrap();
        fixes.releases.entry("a".into()).or_default().insert(fix);
        let mut npm = other.clone();
        npm.provider = "npm";
        npm.fixes = fixes.into();
        assert!(!npm.may_bump_to("a", "2.1.0", "3.0.0"));
        assert!(npm.may_bump_to("a", "2.3.0", "3.0.0"));
        assert!(npm.may_bump_to("a", "^2.1.0", "3.0.0"));

        let entry = |version: &str| {
            format!(
                "[[package]]\nname='a'\nversion='{version}'\nsource='registry+https://github.com/rust-lang/crates.io-index'\n"
            )
        };
        let others = |contents: &str| lock.others_in("a", contents);
        assert_eq!(others(&entry("1.2.1")), Some(Default::default()));
        assert_eq!(others(&(entry("1.2.0") + &entry("1.2.1"))), None);
        assert_eq!(others("not a lockfile"), None);
        // Another registry's release is not the fix.
        let elsewhere =
            entry("1.2.1").replace("https://github.com/rust-lang", "https://example.com");
        let asked = BTreeSet::from(["1.2.1".to_string()]);
        assert_eq!(others(&elsewhere), Some(asked));
        // OSV is asked about one that is neither.
        let asked = BTreeSet::from(["1.2.2".to_string()]);
        assert_eq!(others(&(entry("1.2.1") + &entry("1.2.2"))), Some(asked));
    }
}
