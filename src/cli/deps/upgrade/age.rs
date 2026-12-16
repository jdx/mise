use std::collections::BTreeSet;

use eyre::{Result, WrapErr, bail, eyre};
use jiff::Timestamp;
use serde::Deserialize;

use super::{DepsCommand, ProjectLock};
use crate::backend::{VersionInfo, crates_io_versions};

impl ProjectLock {
    pub(super) fn configure_age(&mut self) {
        let Some(cutoff) = self.cutoff else {
            return;
        };
        let cmd = &mut self.command;
        match self.provider {
            "uv" => cmd.args.push(format!("--exclude-newer={cutoff}")),
            "npm" => {
                let seconds = Timestamp::now().as_second() - cutoff.as_second();
                let minutes = (seconds.max(1) + 59) / 60;
                cmd.env
                    .insert("AUBE_MINIMUM_RELEASE_AGE".into(), minutes.to_string());
                cmd.env
                    .insert("AUBE_MINIMUM_RELEASE_AGE_STRICT".into(), "true".into());
            }
            _ => {}
        }
        cmd.description
            .push_str(&format!(" (release cutoff {cutoff})"));
    }

    pub(super) async fn update_cargo(
        &self,
        cmd: &DepsCommand,
        cutoff: Timestamp,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<()> {
        let original = std::fs::read_to_string(&self.lockfile)?;
        let old = packages(&original)?;
        let result = async {
            execute(cmd)?;
            let mut retried = BTreeSet::new();
            loop {
                let current = packages(&std::fs::read_to_string(&self.lockfile)?)?;
                let mut retry = None;
                for pkg in current.difference(&old) {
                    if pkg.source != "registry+https://github.com/rust-lang/crates.io-index" {
                        bail!(
                            "cannot check release age of {} from {}",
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
                    let releases = crates_io_versions(&pkg.name).await?;
                    if let Some(version) = replacement(&releases, &pkg.version, cutoff)
                        .wrap_err_with(|| format!("checking {} {}", pkg.name, pkg.version))?
                    {
                        retry = Some((pkg.clone(), version));
                        break;
                    }
                }
                let Some((pkg, version)) = retry else {
                    return Ok(());
                };
                let spec = format!("{}@{}", pkg.name, pkg.version);
                if !retried.insert(spec.clone()) {
                    bail!("could not satisfy release cutoff for {spec}");
                }
                // A precise update can change other dependencies. Check the entire
                // delta again, including transitives introduced by the retry.
                let mut precise = cmd.clone();
                precise.args = vec![
                    "update".into(),
                    "-p".into(),
                    spec,
                    "--precise".into(),
                    version,
                ];
                precise.description = format!("cargo {}", precise.args.join(" "));
                execute(&precise)?;
            }
        }
        .await;
        if result.is_err() {
            self.check_files()?;
            crate::file::write_atomic(&self.lockfile, original)?;
        }
        result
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

fn replacement(
    releases: &[VersionInfo],
    selected: &str,
    cutoff: Timestamp,
) -> Result<Option<String>> {
    let published = |r: &VersionInfo| r.created_at.as_ref()?.parse::<Timestamp>().ok();
    let date = releases
        .iter()
        .find(|r| r.version == selected)
        .and_then(published)
        .ok_or_else(|| eyre!("no publication date for {selected}"))?;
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
    let version = releases
        .iter()
        .filter(|r| published(r).is_some_and(|date| date <= cutoff))
        .filter_map(|r| semver::Version::parse(&r.version).ok())
        .filter(|v| v < &target && compatible.matches(v))
        .max()
        .ok_or_else(|| eyre!("no compatible release before {cutoff}"))?;
    Ok(Some(version.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_back_only_young_cargo_releases_and_respects_zero_major() {
        let cutoff = "2026-01-08T00:00:00Z".parse().unwrap();
        let versions =
            [("0.1.8", 1), ("0.2.0", 8), ("0.2.1", 9), ("0.3.0", 9)].map(|(version, day)| {
                VersionInfo {
                    version: version.into(),
                    created_at: Some(format!("2026-01-{day:02}T00:00:00Z")),
                    ..Default::default()
                }
            });
        assert_eq!(replacement(&versions, "0.2.0", cutoff).unwrap(), None);
        assert_eq!(
            replacement(&versions, "0.2.1", cutoff).unwrap().as_deref(),
            Some("0.2.0")
        );
        assert!(replacement(&versions, "0.3.0", cutoff).is_err());
        assert!(replacement(&versions, "1.0.0", cutoff).is_err());
    }
}
