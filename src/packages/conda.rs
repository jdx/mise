//! Resolve one native group against the configured channel. Neither a lock nor
//! a repodata URL can choose the server or filesystem path to download from.
mod receipt;

use super::provider::CondaGroup as Group;
use crate::backend::conda::CondaBackend;
use crate::config::{Settings, SettingsExt};
use crate::{dirs, file, hash};
use eyre::{Result, WrapErr, bail, ensure, eyre};
use mise_pkg_conda::{LockedPackage, solve_group};
use mise_pkg_core::{Availability, PackageRequest};
use rattler_conda_types::{
    Channel, ChannelConfig, GenericVirtualPackage, MatchSpec, PackageNameMatcher, ParseStrictness,
    RepoDataRecord, Subdir, VersionSpec,
};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use url::Url;

struct Target {
    channel: Channel,
    platform: Subdir,
    virtual_packages: Vec<GenericVirtualPackage>,
}

// Authentication can change independently of the pinned channel. Still
// hash the path, which can itself contain a private identifier.
fn channel_identity(mut url: Url) -> String {
    let _ = url.set_password(None);
    let _ = url.set_username("");
    format!("sha256:{}", hash::hash_sha256_to_str(url.as_str()))
}

impl Target {
    fn current() -> Result<Self> {
        let config = ChannelConfig::default_with_root_dir(std::env::current_dir()?);
        let channel = Channel::from_str(&Settings::get().conda.channel, &config)
            .map_err(|_| eyre!("invalid Conda channel for native packages"))?;
        let url = channel.base_url.url();
        ensure!(
            matches!(url.scheme(), "https" | "file")
                && channel.platforms.is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "native packages require an HTTPS or local Conda channel without platform overrides, query or fragment"
        );
        let platform = CondaBackend::current_conda_platform()?;
        let mut virtual_packages = CondaBackend::detect_virtual_packages(platform)?;
        virtual_packages.sort();
        Ok(Self {
            channel,
            platform,
            virtual_packages,
        })
    }

    fn identity(&self) -> String {
        channel_identity(self.channel.base_url.url().clone().into())
    }

    fn check(&self, group: &Group) -> Result<()> {
        ensure!(
            group.channel == self.identity(),
            "locked Conda channel differs from the configured channel"
        );
        ensure!(
            group.lock.platform == self.platform,
            "locked Conda target differs from this host"
        );
        Ok(())
    }

    // Host facts can change without changing any selected package. Replay the
    // exact locked archives against the actual host, keeping the pin immutable.
    fn host_lock(&self, group: &Group) -> Result<mise_pkg_conda::GroupLock> {
        self.check(group)?;
        let mut lock = group.lock.clone();
        lock.virtual_packages.clone_from(&self.virtual_packages);
        Ok(lock)
    }

    async fn query(&self, requests: &[PackageRequest]) -> Result<Vec<RepoDataRecord>> {
        ensure!(
            !Settings::get().offline() || self.channel.base_url.url().scheme() == "file",
            "offline mode requires locally verified Conda package metadata"
        );
        let specs = requests
            .iter()
            .map(|request| {
                Ok(MatchSpec {
                    name: PackageNameMatcher::Exact(request.name.parse()?),
                    version: Some(VersionSpec::from_str(
                        &request.version,
                        ParseStrictness::Strict,
                    )?),
                    ..Default::default()
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let data = CondaBackend::query_channel(&specs, self.platform, self.channel.clone())
            .await
            .map_err(|_| {
                eyre!(
                    "failed to fetch native Conda metadata for {}",
                    self.platform
                )
            })?;
        Ok(data.iter().flat_map(|repo| repo.iter()).cloned().collect())
    }

    async fn snapshot(
        &self,
        requests: &[PackageRequest],
        locked: Option<&Group>,
        before_date: Option<jiff::Timestamp>,
    ) -> Result<(Group, Vec<RepoDataRecord>)> {
        if let Some(group) = locked {
            let host = self.host_lock(group)?;
            if let Some(records) = receipt::cached_records(&group_dir(group)?)?
                && host
                    .verify(requests, self.platform, &self.virtual_packages, &records)
                    .is_ok()
            {
                return Ok((group.clone(), records));
            }
        }
        // Missing or inconsistent cached metadata can be refreshed, but a
        // fresh query must still reproduce exactly the original lock.
        let mut records = self.query(requests).await?;
        let lock = if let Some(group) = locked {
            self.host_lock(group)?
                .verify(requests, self.platform, &self.virtual_packages, &records)
                .wrap_err(
                    "locked Conda packages do not match these requests and channel metadata",
                )?;
            group.lock.clone()
        } else {
            // Release age limits new selections. A matching pin still needs
            // its original records for verification, even after a stricter cutoff.
            if let Some(before) = crate::install_before::resolve_before_date(before_date, None)? {
                records.retain(|r| {
                    CondaBackend::record_released_at(&r.package_record).is_none_or(|t| t <= before)
                });
            }
            let solved = file::run_blocking(|| {
                solve_group(requests, self.platform, &self.virtual_packages, &records)
            })?;
            let Availability::Available(lock) = solved else {
                bail!("no compatible Conda package group for {}", self.platform);
            };
            lock
        };
        let group = Group {
            channel: self.identity(),
            lock,
        };
        // Replay uses only the selected records. Don't persist URLs from
        // repodata, which may include credentials or a different origin.
        let selected: HashSet<_> = group
            .lock
            .packages
            .iter()
            .map(|p| (p.subdir.clone(), p.filename.clone()))
            .collect();
        records.retain(|r| {
            selected.contains(&(r.package_record.subdir.clone(), r.identifier.to_file_name()))
        });
        for record in &mut records {
            record.channel = None;
            record.url = Url::parse("https://conda.invalid/")?;
        }
        Ok((group, records))
    }
}

fn group_dir(group: &Group) -> Result<PathBuf> {
    let identity = serde_json::to_string(&(&group.channel, &group.lock))?;
    Ok(dirs::DATA
        .join("packages/conda-v1")
        .join(hash::hash_sha256_to_str(&identity)))
}

pub(super) async fn resolve(
    requests: &[PackageRequest],
    locked: Option<&Group>,
    before_date: Option<jiff::Timestamp>,
) -> Result<(Group, Vec<RepoDataRecord>)> {
    Target::current()?
        .snapshot(requests, locked, before_date)
        .await
}

pub(super) fn same_channel(group: &Group) -> Result<bool> {
    Ok(Target::current()?.identity() == group.channel)
}

pub(super) fn installed(group: &Group, records: &[RepoDataRecord]) -> Result<bool> {
    let dir = group_dir(group)?;
    file::run_blocking(|| {
        Ok(receipt::cached_records(&dir)?.as_deref() == Some(records)
            && receipt::reusable(&dir)?.is_some())
    })
}

pub(super) fn check_lock(group: &Group, requests: &[PackageRequest]) -> Result<()> {
    let target = Target::current()?;
    target.check(group)?;
    for request in requests {
        let selected = group
            .lock
            .packages
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(&request.name))
            .ok_or_else(|| eyre!("missing native package {}", request.name))?;
        let spec = VersionSpec::from_str(&request.version, ParseStrictness::Strict)?;
        ensure!(
            spec.matches(&selected.version.parse()?),
            "locked Conda version for {} does not match {}",
            request.name,
            request.version
        );
    }
    // A fresh checkout only has root versions and dependency digests.
    // Always check the full graph when local records provide the rules.
    if let Some(records) = receipt::records(&group_dir(group)?)? {
        target.host_lock(group)?.verify(
            requests,
            target.platform,
            &target.virtual_packages,
            &records,
        )?;
    } else if target.virtual_packages != group.lock.virtual_packages {
        bail!("cannot verify changed Conda host offline, run mise install --locked");
    } else {
        warn_once!(
            "checked only native package roots because dependency records are missing. Run mise install --locked to verify the dependency graph"
        );
    }
    Ok(())
}

pub(super) fn installed_for(group: &Group, requests: &[PackageRequest]) -> Result<PathBuf> {
    let dir = group_dir(group)?;
    let records = receipt::records(&dir)?
        .ok_or_else(|| eyre!("missing verified Conda metadata, run mise install"))?;
    let target = Target::current()?;
    target
        .host_lock(group)?
        .verify(
            requests,
            target.platform,
            &target.virtual_packages,
            &records,
        )
        .wrap_err("installed Conda group does not match these requests")?;
    receipt::prefix(&dir, receipt::Verification::Metadata)?
        .ok_or_else(|| eyre!("native Conda packages are not installed"))
}

async fn archive(channel: &Channel, package: &LockedPackage, temp: &Path) -> Result<PathBuf> {
    // Called only after verifying the lock against the selected channel.
    let mut url = channel.platform_url(package.subdir.parse()?);
    url.path_segments_mut()
        .map_err(|_| eyre!("invalid Conda channel"))?
        .pop_if_empty()
        .push(&package.filename);
    if url.scheme() == "file" {
        return url
            .to_file_path()
            .map_err(|_| eyre!("invalid local Conda channel"));
    }
    if Settings::get().offline() {
        let cached = CondaBackend::archive_cache_path(url.as_str());
        ensure!(
            cached.is_file(),
            "missing cached archive for {} in offline mode",
            package.name
        );
        return Ok(cached);
    }
    CondaBackend::download_to_with_limit(
        url.as_str(),
        &CondaBackend::archive_cache_path(url.as_str()),
        Some(&format!("sha256:{}", package.sha256)),
        temp,
        Some(MAX_ARCHIVE_BYTES),
    )
    .await
    .map_err(|_| {
        eyre!(
            "failed to download or verify Conda archive for {}",
            package.name
        )
    })
}

const MAX_ARCHIVE_BYTES: u64 = 128 << 20;

fn read_archive(path: &Path) -> io::Result<Vec<u8>> {
    // materialize checks both the 128 MiB limit and SHA-256 on these exact bytes.
    let mut data = Vec::new();
    use std::os::unix::fs::OpenOptionsExt;
    let archive = fs::File::options()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
        .open(path)?;
    if !archive.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular Conda archive",
        ));
    }
    archive.take(MAX_ARCHIVE_BYTES + 1).read_to_end(&mut data)?;
    Ok(data)
}

pub(super) async fn install(
    group: &Group,
    requests: &[PackageRequest],
    records: &[RepoDataRecord],
) -> Result<PathBuf> {
    let target = Target::current()?;
    let host_lock = target.host_lock(group)?;
    let dir = group_dir(group)?;
    receipt::save_records(&dir, records)?;
    if let Some(prefix) = file::run_blocking(|| receipt::reusable(&dir))? {
        return Ok(prefix);
    }
    let temp = tempfile::tempdir_in(&dir)?;
    let mut archives = std::collections::HashMap::new();
    for package in &group.lock.packages {
        archives.insert(
            &package.name,
            archive(&target.channel, package, temp.path()).await?,
        );
    }
    file::run_blocking(|| {
        receipt::publish(&dir, |parent| {
            let installed = host_lock.materialize(
                requests,
                target.platform,
                &target.virtual_packages,
                records,
                parent,
                |p| read_archive(&archives[&p.name]),
            )?;
            Ok(installed.prefix)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn channel_identity_excludes_credentials_but_preserves_the_source() -> Result<()> {
        let id = channel_identity(Url::parse("https://example.com:8080/base/")?);
        for login in ["user:old", "alice:new", "token"] {
            assert_eq!(
                id,
                channel_identity(Url::parse(&format!(
                    "https://{login}@example.com:8080/base/"
                ))?)
            );
        }
        assert_ne!(
            id,
            channel_identity(Url::parse("https://example.com:8080/other/")?)
        );
        assert_ne!(
            id,
            channel_identity(Url::parse("https://example.com/base/")?)
        );
        Ok(())
    }

    #[test]
    fn archive_reader_rejects_fifos_and_symlinks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let fifo = dir.path().join("archive");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRUSR)?;
        assert_eq!(
            read_archive(&fifo).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&fifo, &link)?;
        assert!(read_archive(&link).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn local_channel_verifies_transitive_records_and_ignores_repodata_urls() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let channel = Channel::try_from_directory(tmp.path())?;
        let target = Target {
            channel,
            platform: Subdir::Linux64,
            virtual_packages: vec![],
        };
        for (dir, name, deps) in [
            ("linux-64", "app", vec!["dep >=1"]),
            ("noarch", "dep", vec![]),
        ] {
            let path = tmp.path().join(dir);
            fs::create_dir(&path)?;
            let data = json!({
                "info": {"subdir": dir, "base_url":"https://untrusted.invalid/"},
                "packages": {format!("{name}-1-0.tar.bz2"): {
                    "name": name, "version": "1", "build": "0", "build_number": 0,
                    "subdir": dir, "depends": deps, "sha256": "a".repeat(64)
                }}
            });
            fs::write(path.join("repodata.json"), serde_json::to_vec(&data)?)?;
        }
        let mut requests = [PackageRequest {
            name: "app".into(),
            version: "*".into(),
            outputs: vec![],
        }];
        let records = target.query(&requests).await?;
        let Availability::Available(lock) = solve_group(&requests, target.platform, &[], &records)?
        else {
            bail!("expected a compatible group");
        };
        assert_eq!(lock.packages.len(), 2);
        let mut group = Group {
            channel: target.identity(),
            lock,
        };
        target.check(&group)?;
        let dep = &group.lock.packages[1];
        assert_eq!(
            archive(&target.channel, dep, tmp.path()).await?,
            tmp.path().join("noarch/dep-1-0.tar.bz2")
        );
        group
            .lock
            .verify(&requests, target.platform, &[], &records)?;
        requests[0].version = ">=2".into();
        assert!(
            group
                .lock
                .verify(&requests, target.platform, &[], &records)
                .is_err()
        );
        requests[0].version = "*".into();
        group.lock.packages[1].sha256 = "b".repeat(64);
        assert!(
            group
                .lock
                .verify(&requests, target.platform, &[], &records)
                .is_err()
        );
        let mut records = records;
        records[0].package_record.depends.push("__test >=1".into());
        let original = serde_json::from_value(json!("__test=1=0"))?;
        let Availability::Available(lock) =
            solve_group(&requests, target.platform, &[original], &records)?
        else {
            bail!("expected a compatible group");
        };
        group.lock = lock;
        let mut target = target;
        for (version, compatible) in [("2", true), ("0", false)] {
            target.virtual_packages = vec![serde_json::from_value(json!(format!(
                "__test={version}=0"
            )))?];
            let host = target.host_lock(&group)?;
            assert_eq!(
                host.verify(
                    &requests,
                    target.platform,
                    &target.virtual_packages,
                    &records
                )
                .is_ok(),
                compatible
            );
            assert_eq!(host.packages, group.lock.packages);
            assert_ne!(host.virtual_packages, group.lock.virtual_packages);
        }
        group.channel = "file:///elsewhere".into();
        assert!(target.check(&group).is_err());
        Ok(())
    }
}
