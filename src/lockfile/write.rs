//! The one place a lock entry is written, by `mise lock` and by the lockfile
//! updates an install makes, in either lockfile mode.
//!
//! A refresh does not write only what it resolved: a record keeps the pins
//! the lockfile already has where the new one has none ([`Lockfile::set_platform_info`]
//! merges them in), and an entry recorded with a login keeps its pins once
//! the login is left out (leaving it out does not re-pin the artifact). A pin
//! carried that way was checked against other bytes, possibly long ago, so it
//! is written only once the artifact a locked install downloads is downloaded
//! again and matches it. A locked install would otherwise refuse the entry, or
//! the pin would vouch for bytes no one checked.

use super::generate::{
    CondaPackageConflict, LOCKED_CHECKSUM, RELEASE_CHECKSUM, artifact_checksum,
    artifact_download_urls, conda_package_conflict, download_url, download_url_api, has_login,
    keep_pins_recorded_with_a_login,
};
use super::*;
use crate::backend::conda::CondaPackageInfo;
use crate::backend::static_helpers::{is_lock_url, is_weak_checksum, lock_url};

/// One platform of a lock entry, as a refresh resolved it.
pub(crate) struct EntryWrite<'a> {
    /// The request the entry is resolved for: its tool decides the safe mode
    /// scope the checks download in, and its options the login a conda
    /// package is downloaded with.
    pub(crate) request: &'a crate::toolset::ToolRequest,
    pub(crate) short: &'a str,
    pub(crate) version: &'a str,
    pub(crate) backend: &'a str,
    pub(crate) options: &'a BTreeMap<String, String>,
    pub(crate) platform: &'a str,
    /// The record resolved; `None` leaves the record the lockfile has as it is.
    pub(crate) info: Option<PlatformInfo>,
    /// The conda packages the record names, as resolved.
    pub(crate) conda: BTreeMap<String, CondaPackageInfo>,
}

/// A pin carried into a lock entry from the lockfile that its artifact could
/// not be checked against: the download failed, or the artifact a locked
/// install downloads is other bytes. The lockfile is not written.
#[derive(Debug)]
pub struct CarriedPinUnchecked {
    /// The entry, as `short@version`.
    tool: String,
    platform: String,
    /// The artifact URL (without a login) or the conda package basename.
    artifact: String,
    pin: String,
    error: String,
    /// The lockfile, once the caller names it ([`in_lockfile`]).
    lockfile: Option<PathBuf>,
}

impl std::fmt::Display for CarriedPinUnchecked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lockfile = self
            .lockfile
            .as_deref()
            .map_or_else(|| "mise.lock".to_string(), display_path);
        write!(
            f,
            "{} on {} needs {}, which {lockfile} pins by {}, and the artifact a locked \
             install downloads could not be checked against that pin, so {lockfile} was \
             not updated: {}",
            self.tool, self.platform, self.artifact, self.pin, self.error,
        )
    }
}

impl std::error::Error for CarriedPinUnchecked {}

/// `error` with `lockfile`, the lockfile it was not written to, named, when it
/// is one of the errors that leave a lockfile unwritten
/// ([`CondaPackageConflict`], [`CarriedPinUnchecked`]); any other error as it is.
pub fn in_lockfile(error: eyre::Report, lockfile: &Path) -> eyre::Report {
    let error = CondaPackageConflict::in_lockfile(error, lockfile);
    match error.downcast::<CarriedPinUnchecked>() {
        Ok(mut unchecked) => {
            unchecked.lockfile = Some(lockfile.to_path_buf());
            unchecked.into()
        }
        Err(error) => error,
    }
}

/// Whether `error` leaves the lockfile it was writing unwritten: a refresh
/// that would point an entry at bytes it was not checked against stops there.
pub fn leaves_lockfile_unwritten(error: &eyre::Report) -> bool {
    error.downcast_ref::<CondaPackageConflict>().is_some()
        || error.downcast_ref::<CarriedPinUnchecked>().is_some()
}

/// Write `entry` into `lockfile`. `previous` is the lockfile as the update
/// read it, which pins recorded with a login are carried from; `None` when
/// that is `lockfile` itself, as a merge into the lockfile read is.
///
/// What is written is what a later read of the lockfile gives a locked
/// install, so every pin in it that the resolution did not compute (carried
/// from the lockfile, see the module docs) is checked here by downloading the
/// artifact as a locked install of `entry.request` downloads it, in the tool's
/// safe mode scope: an artifact with the URL and headers the install sends,
/// a conda package with the login of its channel
/// ([`CondaBackend::locked_download_url`]). An md5 or sha1 pin is replaced by
/// the sha256 of the artifact it matched. A record the lockfile already has
/// exactly as it would be written is not checked: nothing in it changes.
///
/// Returns whether anything was written. Nothing is written when a check
/// fails ([`CarriedPinUnchecked`]) or a conda package record is shared with
/// an entry that needs other bytes ([`CondaPackageConflict`]).
///
/// [`CondaBackend::locked_download_url`]: crate::backend::conda::CondaBackend::locked_download_url
pub(crate) async fn write_entry(
    lockfile: &mut Lockfile,
    previous: Option<&Lockfile>,
    entry: EntryWrite<'_>,
) -> Result<bool> {
    let EntryWrite {
        request,
        short,
        version,
        backend,
        options,
        platform,
        info,
        conda,
    } = entry;
    let tool = format!("{short}@{version}");
    let previous = previous.unwrap_or(&*lockfile);
    let recorded = previous
        .tools_for(short)
        .and_then(|entries| {
            entries.iter().find(|entry| {
                entry.version == version
                    && entry.options == *options
                    && entry.backend.as_deref().is_none_or(|b| b == backend)
            })
        })
        .and_then(|entry| entry.platforms.get(platform))
        .cloned();
    let recorded_conda: BTreeMap<String, CondaPackageInfo> = conda
        .keys()
        .filter_map(|basename| {
            previous
                .get_conda_package(platform, basename)
                .map(|package| (basename.clone(), package.clone()))
        })
        .collect();
    // The dependency packages of an entry reused as it was: it brings no
    // records, and keeps the ones the lockfile has.
    let kept_conda_deps: Vec<(String, CondaPackageInfo)> = info
        .iter()
        .filter_map(|info| info.conda_deps.as_ref())
        .flatten()
        .filter(|basename| !conda.contains_key(*basename))
        .filter_map(|basename| {
            previous
                .get_conda_package(platform, basename)
                .map(|package| (basename.clone(), package.clone()))
        })
        .collect();

    let written = info.map(|resolved| {
        let mut carried = resolved.clone();
        if let Some(old) = &recorded {
            keep_pins_recorded_with_a_login(old, &mut carried);
        }
        let written = lockfile.platform_info_to_write(short, version, options, platform, carried);
        (resolved, written)
    });
    let mut packages = Vec::with_capacity(conda.len());
    for (basename, resolved) in conda {
        let package = conda_package_to_write(
            lockfile,
            recorded_conda.get(&basename),
            platform,
            &basename,
            &resolved,
        );
        packages.push((basename, resolved, package));
    }

    let named_before: BTreeSet<&str> = recorded
        .iter()
        .filter_map(|info| info.conda_deps.as_ref())
        .flatten()
        .map(String::as_str)
        .collect();
    let ba = request.ba().clone();
    let checks = async {
        let mut written = written;
        if let Some((resolved, written)) = &mut written {
            let unchanged = lockfile
                .platform_info(short, version, options, platform)
                .is_some_and(|existing| existing.same_persisted_data(written));
            if !unchanged {
                check_carried_artifact_pins(resolved, written)
                    .await
                    .map_err(|(artifact, pin, error)| CarriedPinUnchecked {
                        tool: tool.clone(),
                        platform: platform.to_string(),
                        artifact,
                        pin,
                        error: format!("{error:#}"),
                        lockfile: None,
                    })?;
            }
        }
        for (basename, resolved, package) in &mut packages {
            // A record is shared by every entry that names it, so it is
            // unchanged only for an entry that already named it.
            let unchanged = named_before.contains(basename.as_str())
                && lockfile.get_conda_package(platform, basename) == Some(&*package);
            let Some(pin) = package.checksum.clone() else {
                continue;
            };
            if unchanged || package.checksum == resolved.checksum {
                continue;
            }
            let download = crate::backend::conda::CondaBackend::locked_download_url(
                &request.options(),
                &package.url,
            );
            let mut expected = vec![(pin.as_str(), LOCKED_CHECKSUM)];
            expected.extend(resolved.checksum.as_deref().map(|c| (c, RELEASE_CHECKSUM)));
            let sha256 = artifact_checksum(&download, None, None, &expected)
                .await
                .map_err(|error| CarriedPinUnchecked {
                    tool: tool.clone(),
                    platform: platform.to_string(),
                    artifact: format!("conda package {basename}"),
                    pin: pin.clone(),
                    error: format!("{error:#}"),
                    lockfile: None,
                })?;
            if is_weak_checksum(&pin) {
                package.checksum = Some(sha256);
            }
        }
        eyre::Ok((written, packages))
    };
    let (written, packages) = crate::toolset::with_safe_mode_tool_scope(&ba, checks).await?;

    for (basename, _, package) in &packages {
        if let Some(conflict) = conda_package_conflict(
            lockfile,
            platform,
            basename,
            package,
            (short, version, options),
        ) {
            return Err(conflict.into());
        }
    }
    // A tool written earlier in this run may have replaced a record this
    // entry keeps; checked here too, the conflict does not depend on which of
    // the two is written first.
    for (basename, kept) in &kept_conda_deps {
        if let Some(conflict) = conda_package_conflict(
            lockfile,
            platform,
            basename,
            kept,
            (short, version, options),
        ) {
            return Err(conflict.into());
        }
    }

    let mut applied = false;
    if let Some((_, written)) = written {
        applied |= !written.is_empty();
        lockfile.put_platform_info(short, version, Some(backend), options, platform, written);
    }
    for (basename, _, package) in packages {
        applied = true;
        lockfile.set_conda_package(platform, &basename, package);
    }
    Ok(applied)
}

/// The record of conda package `basename` on `platform` to write for
/// `resolved`, the package as resolved: with the pin of `recorded`, its record
/// in the lockfile the update read, when that was written with the channel's
/// login and names the same URL without it (leaving the login out does not
/// re-pin it), else with the pin of the record `lockfile` has for the same URL
/// when the channel gives no checksum for it (replacing the record would drop
/// the pin a locked install checks the package against).
fn conda_package_to_write(
    lockfile: &Lockfile,
    recorded: Option<&CondaPackageInfo>,
    platform: &str,
    basename: &str,
    resolved: &CondaPackageInfo,
) -> CondaPackageInfo {
    let mut package = resolved.clone();
    if let Some(old) = recorded
        && has_login(&old.url)
        && is_lock_url(Some(&old.url), &package.url)
        && old.checksum.is_some()
    {
        package.checksum = old.checksum.clone();
    } else if package.checksum.is_none()
        && let Some(existing) = lockfile.get_conda_package(platform, basename)
        && is_lock_url(Some(&existing.url), &package.url)
    {
        package.checksum = existing.checksum.clone();
    }
    package
}

/// Check each pin of `written` that is not the checksum of the same artifact
/// in `resolved`, by downloading the artifact from where a locked install
/// downloads it: the URLs and headers `resolved` gives it, or, for an
/// artifact `resolved` does not name, the URL `written` records. It must
/// match the pin and the checksum resolved. A carried md5 or sha1 pin becomes
/// the sha256 of the artifact; a pin checked is no longer unconfirmed.
///
/// Returns the artifact, the pin and the error of the first that fails.
async fn check_carried_artifact_pins(
    resolved: &PlatformInfo,
    written: &mut PlatformInfo,
) -> std::result::Result<(), (String, String, eyre::Report)> {
    if let Some(pin) = written.checksum.clone()
        && written.checksum != resolved.checksum
        && let Some(url) = written.url.clone()
    {
        let (download, api, headers) = if is_lock_url(resolved.url.as_deref(), &url) {
            (
                download_url(resolved).unwrap_or(&url).to_owned(),
                download_url_api(resolved).map(str::to_owned),
                resolved.download_headers.as_ref(),
            )
        } else {
            (url.clone(), written.url_api.clone(), None)
        };
        let mut expected = vec![(pin.as_str(), LOCKED_CHECKSUM)];
        expected.extend(resolved.checksum.as_deref().map(|c| (c, RELEASE_CHECKSUM)));
        let sha256 = artifact_checksum(&download, api.as_deref(), headers, &expected)
            .await
            .map_err(|error| (lock_url(&url), pin.clone(), error))?;
        if is_weak_checksum(&pin) {
            written.checksum = Some(sha256);
        }
        written.checksum_source = None;
    }
    for artifact in &mut written.additional_artifacts {
        let Some(pin) = artifact.checksum.clone() else {
            continue;
        };
        let fresh = resolved
            .additional_artifacts
            .iter()
            .find(|fresh| is_lock_url(Some(&fresh.url), &artifact.url));
        if fresh.is_some_and(|fresh| fresh.checksum == artifact.checksum) {
            continue;
        }
        let (download, api, headers) = match fresh {
            Some(fresh) => {
                let (url, api) = artifact_download_urls(fresh);
                (url, api, fresh.download_headers.as_ref())
            }
            None => (artifact.url.clone(), artifact.url_api.clone(), None),
        };
        let mut expected = vec![(pin.as_str(), LOCKED_CHECKSUM)];
        expected.extend(
            fresh
                .and_then(|fresh| fresh.checksum.as_deref())
                .map(|c| (c, RELEASE_CHECKSUM)),
        );
        let sha256 = artifact_checksum(&download, api.as_deref(), headers, &expected)
            .await
            .map_err(|error| (lock_url(&artifact.url), pin.clone(), error))?;
        if is_weak_checksum(&pin) {
            artifact.checksum = Some(sha256);
        }
        artifact.checksum_source = None;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::BackendArg;
    use crate::toolset::{ToolRequest, ToolSource, ToolVersionOptions};

    const PLATFORM: &str = "linux-x64";
    /// The checksums of the bytes `artifact`.
    const ARTIFACT_MD5: &str = "md5:8e5b948a454515dbabfc7eb718daa52f";
    const ARTIFACT_SHA256: &str =
        "sha256:c7c5c1d70c5dec4416ab6158afd0b223ef40c29b1dc1f97ed9428b94d4cadb1c";
    const OTHER_SHA256: &str =
        "sha256:0000000000000000000000000000000000000000000000000000000000000000";

    fn request(backend: &str, channel: Option<&str>) -> ToolRequest {
        let ba = BackendArg::new("fixture".into(), Some(backend.into()));
        let mut options = ToolVersionOptions::default();
        if let Some(channel) = channel {
            options
                .opts
                .insert("channel".into(), toml::Value::String(channel.into()));
        }
        ToolRequest::new_with_options(Arc::new(ba), "1", options, ToolSource::Argument).unwrap()
    }

    fn entry<'a>(
        request: &'a ToolRequest,
        backend: &'a str,
        options: &'a BTreeMap<String, String>,
        info: Option<PlatformInfo>,
        conda: BTreeMap<String, CondaPackageInfo>,
    ) -> EntryWrite<'a> {
        EntryWrite {
            request,
            short: "fixture",
            version: "1.0",
            backend,
            options,
            platform: PLATFORM,
            info,
            conda,
        }
    }

    fn with_login(url: &str) -> String {
        url.replace("http://", "http://ci:token@")
    }

    /// The strong pin of an entry recorded with a login is kept once the login
    /// is left out, and so is downloaded with the URL a locked install sends
    /// and checked: other bytes there fail the update and leave the lockfile
    /// as it was. This copy used to be written unchecked.
    #[tokio::test]
    async fn a_pin_recorded_with_a_login_is_checked_before_it_is_kept() {
        let mut server = mockito::Server::new_async().await;
        for (path, body) in [("/kept.tar.gz", "artifact"), ("/swapped.tar.gz", "other")] {
            server
                .mock("GET", path)
                .match_header("authorization", "Basic Y2k6dG9rZW4=")
                .with_body(body)
                .create_async()
                .await;
        }
        let request = request("http:fixture", None);
        let options = BTreeMap::new();
        for (path, ok) in [("/kept.tar.gz", true), ("/swapped.tar.gz", false)] {
            let url = format!("{}{path}", server.url());
            let mut previous = Lockfile::default();
            previous.set_platform_info(
                "fixture",
                "1.0",
                Some("http:fixture"),
                &options,
                PLATFORM,
                PlatformInfo {
                    url: Some(with_login(&url)),
                    checksum: Some(ARTIFACT_SHA256.into()),
                    ..Default::default()
                },
            );
            let resolved = PlatformInfo {
                url: Some(url.clone()),
                download_url: LoginUrl::of(&with_login(&url)),
                ..Default::default()
            };
            let mut lockfile = Lockfile::default();
            let result = write_entry(
                &mut lockfile,
                Some(&previous),
                entry(
                    &request,
                    "http:fixture",
                    &options,
                    Some(resolved),
                    BTreeMap::new(),
                ),
            )
            .await;
            if ok {
                assert!(result.unwrap());
                let written = lockfile.platform_info("fixture", "1.0", &options, PLATFORM);
                assert_eq!(
                    written.and_then(|info| info.checksum.as_deref()),
                    Some(ARTIFACT_SHA256)
                );
            } else {
                let error = in_lockfile(result.unwrap_err(), Path::new("mise.lock"));
                let message = format!("{error:#}");
                assert!(leaves_lockfile_unwritten(&error), "{message}");
                assert!(
                    message.contains("fixture@1.0 on linux-x64 needs"),
                    "{message}"
                );
                assert!(message.contains("swapped.tar.gz"), "{message}");
                assert!(!message.contains("token"), "{message}");
                assert!(lockfile.tools.is_empty());
            }
        }
    }

    /// A conda package pinned with the channel's login keeps its pin once the
    /// login is left out. The package is downloaded with the login a locked
    /// install of the tool sends, checked, and an md5 pin becomes the sha256;
    /// other bytes fail the update and name the package.
    #[tokio::test]
    async fn a_conda_pin_recorded_with_a_login_is_checked_with_the_locked_login() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/channel/linux-64/zlib-1.3-h0_0.conda")
            .match_header("authorization", "Basic Y2k6dG9rZW4=")
            .with_body("artifact")
            .create_async()
            .await;
        let channel = with_login(&format!("{}/channel", server.url()));
        let request = request("conda:fixture", Some(&channel));
        let options = BTreeMap::new();
        let url = format!("{}/channel/linux-64/zlib-1.3-h0_0.conda", server.url());
        for (pin, ok) in [(ARTIFACT_MD5, true), (OTHER_SHA256, false)] {
            let mut lockfile = Lockfile::default();
            lockfile.set_conda_package(
                PLATFORM,
                "zlib-1.3-h0_0",
                CondaPackageInfo {
                    url: with_login(&url),
                    checksum: Some(pin.into()),
                },
            );
            let before = lockfile.clone();
            let conda = BTreeMap::from([(
                "zlib-1.3-h0_0".to_string(),
                CondaPackageInfo {
                    url: url.clone(),
                    checksum: None,
                },
            )]);
            let result = write_entry(
                &mut lockfile,
                None,
                entry(&request, "conda:fixture", &options, None, conda),
            )
            .await;
            if ok {
                assert!(result.unwrap());
                assert_eq!(
                    lockfile.get_conda_package(PLATFORM, "zlib-1.3-h0_0"),
                    Some(&CondaPackageInfo {
                        url: url.clone(),
                        checksum: Some(ARTIFACT_SHA256.into()),
                    })
                );
            } else {
                let error = result.unwrap_err();
                let message = format!("{error:#}");
                assert!(leaves_lockfile_unwritten(&error), "{message}");
                assert!(message.contains("conda package zlib-1.3-h0_0"), "{message}");
                assert_eq!(format!("{lockfile:?}"), format!("{before:?}"));
            }
        }
    }

    /// A `mise lock` merge that resolves an entry without a checksum keeps the
    /// pin the lockfile has. When the record changes, that pin is checked
    /// against the artifact: other bytes fail and leave the entry as it was.
    #[tokio::test]
    async fn a_merge_checks_the_pin_it_keeps_from_the_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool.tar.gz");
        std::fs::write(&path, "artifact").unwrap();
        let url = url::Url::from_file_path(&path).unwrap().to_string();
        let request = request("http:fixture", None);
        let options = BTreeMap::new();
        for (pin, ok) in [(ARTIFACT_SHA256, true), (OTHER_SHA256, false)] {
            let mut lockfile = Lockfile::default();
            lockfile.set_platform_info(
                "fixture",
                "1.0",
                Some("http:fixture"),
                &options,
                PLATFORM,
                PlatformInfo {
                    url: Some(url.clone()),
                    checksum: Some(pin.into()),
                    ..Default::default()
                },
            );
            let before = lockfile.clone();
            let resolution = (
                "fixture".to_string(),
                "1.0".to_string(),
                "http:fixture".to_string(),
                crate::platform::Platform::parse(PLATFORM).unwrap(),
                Ok(PlatformInfo {
                    url: Some(url.clone()),
                    size: Some(8),
                    url_api: Some(url.clone()),
                    ..Default::default()
                }),
                options.clone(),
                BTreeMap::new(),
                LockResolutionStatus::Optional,
            );
            let result = apply_lock_result(&mut lockfile, &request, resolution).await;
            if ok {
                assert!(result.unwrap());
                let written = lockfile.platform_info("fixture", "1.0", &options, PLATFORM);
                assert_eq!(written.and_then(|info| info.checksum.as_deref()), Some(pin));
            } else {
                let error = result.unwrap_err();
                assert!(leaves_lockfile_unwritten(&error), "{error:#}");
                assert_eq!(format!("{lockfile:?}"), format!("{before:?}"));
            }
        }
    }

    /// A `mise lock` merge used to write conda package records over the one
    /// another entry needs. It is a conflict, as it is when the lockfile is
    /// generated.
    #[tokio::test]
    async fn a_merge_does_not_replace_a_conda_record_another_entry_needs() {
        let request = request("conda:fixture", None);
        let options = BTreeMap::new();
        let mut lockfile = Lockfile::default();
        lockfile.set_platform_info(
            "other",
            "2.0",
            Some("conda:other"),
            &options,
            PLATFORM,
            PlatformInfo {
                url: Some("https://conda.example/linux-64/other-2.0-h0_0.conda".into()),
                checksum: Some("sha256:other".into()),
                conda_deps: Some(vec!["zlib-1.3-h0_0".into()]),
                ..Default::default()
            },
        );
        lockfile.set_conda_package(
            PLATFORM,
            "zlib-1.3-h0_0",
            CondaPackageInfo {
                url: "https://conda.example/conda-forge/linux-64/zlib-1.3-h0_0.conda".into(),
                checksum: Some("sha256:conda-forge".into()),
            },
        );
        let before = lockfile.clone();
        let resolution = (
            "fixture".to_string(),
            "1.0".to_string(),
            "conda:fixture".to_string(),
            crate::platform::Platform::parse(PLATFORM).unwrap(),
            Ok(PlatformInfo {
                url: Some("https://conda.example/linux-64/fixture-1.0-h0_0.conda".into()),
                checksum: Some("sha256:main".into()),
                conda_deps: Some(vec!["zlib-1.3-h0_0".into()]),
                ..Default::default()
            }),
            options,
            BTreeMap::from([(
                "zlib-1.3-h0_0".to_string(),
                CondaPackageInfo {
                    url: "https://conda.example/bioconda/linux-64/zlib-1.3-h0_0.conda".into(),
                    checksum: Some("sha256:bioconda".into()),
                },
            )]),
            LockResolutionStatus::Optional,
        );
        let error = apply_lock_result(&mut lockfile, &request, resolution)
            .await
            .unwrap_err();
        assert!(error.is::<CondaPackageConflict>(), "{error:#}");
        assert!(leaves_lockfile_unwritten(&error));
        assert_eq!(format!("{lockfile:?}"), format!("{before:?}"));
    }
}
