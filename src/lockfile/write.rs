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
    ArtifactMismatch, CondaPackageConflict, LOCKED_CHECKSUM, RELEASE_CHECKSUM, artifact_checksum,
    artifact_download_urls, checksum_algorithm, conda_package_conflict, download_url,
    download_url_api, existing_conda_row, has_login, headers_for_old_urls,
    keep_pins_recorded_with_a_login,
};
use super::*;
use crate::backend::conda::CondaPackageInfo;
use crate::backend::static_helpers::{is_lock_url, is_strong_pin, is_weak_checksum, lock_url};
use std::borrow::Cow;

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
             install downloads could not be checked against that pin, so the entry was \
             not written to {lockfile}: {}",
            self.tool, self.platform, self.artifact, self.pin, self.error,
        )
    }
}

impl std::error::Error for CarriedPinUnchecked {}

/// `error` with `lockfile`, the lockfile it was not written to, named, when it
/// is one of the errors that leave a lockfile unwritten
/// ([`CondaPackageConflict`], [`CarriedPinUnchecked`]); any other error as it is.
pub fn in_lockfile(error: jdx_err::Report, lockfile: &Path) -> jdx_err::Report {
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
pub fn leaves_lockfile_unwritten(error: &jdx_err::Report) -> bool {
    error.downcast_ref::<CondaPackageConflict>().is_some()
        || error.downcast_ref::<CarriedPinUnchecked>().is_some()
}

/// The key of an entry on a platform: short name, version, options, platform.
type EntryKey = (String, String, BTreeMap<String, String>, String);

/// One update of a lockfile: the lockfile as the update read it, and what it
/// has written since. A conda package record is shared by every entry that
/// names it, so whether writing one conflicts depends on the entries the
/// completed update keeps, not on the order the entries are written in.
pub struct LockfileUpdate<'a> {
    /// The lockfile as the update read it.
    read: Cow<'a, Lockfile>,
    /// The entries written, on the platform they were written for.
    written: BTreeSet<EntryKey>,
    /// The entry that wrote each conda package record, by platform and basename.
    conda_written_by: BTreeMap<(String, String), EntryKey>,
}

impl<'a> LockfileUpdate<'a> {
    /// An update that writes a new lockfile from `read`, which starts with
    /// the records of `read` and the entries of it the update keeps.
    pub(crate) fn generating(read: &'a Lockfile) -> Self {
        Self {
            read: Cow::Borrowed(read),
            written: BTreeSet::new(),
            conda_written_by: BTreeMap::new(),
        }
    }

    /// An update that writes into `lockfile`, the lockfile it read, keeping
    /// the entries it does not write.
    pub fn merging(lockfile: &Lockfile) -> LockfileUpdate<'static> {
        LockfileUpdate {
            read: Cow::Owned(lockfile.clone()),
            written: BTreeSet::new(),
            conda_written_by: BTreeMap::new(),
        }
    }

    fn was_written(&self, short: &str, entry: &LockfileTool, platform: &str) -> bool {
        self.written.contains(&(
            short.to_string(),
            entry.version.clone(),
            entry.options.clone(),
            platform.to_string(),
        ))
    }

    /// Check the update, once every entry is written into `lockfile` and
    /// `lockfile` holds only the entries it will be written with (stale
    /// versions pruned): a conda package record it replaced must not be one
    /// an entry it did not write names, such as another version of a tool it
    /// wrote that the lockfile still keeps, unless that entry can use the new
    /// record too. Entries it wrote were checked against each other as they
    /// were written.
    pub fn finish(&self, lockfile: &Lockfile) -> Result<()> {
        if self.conda_written_by.is_empty() {
            return Ok(());
        }
        // The entries `lockfile` has, with the records the update read.
        let before = Lockfile {
            conda_packages: self.read.conda_packages.clone(),
            ..lockfile.clone()
        };
        for ((platform, basename), (short, version, options, _)) in &self.conda_written_by {
            let Some(package) = lockfile.get_conda_package(platform, basename) else {
                continue;
            };
            if let Some(conflict) = conda_package_conflict(
                &before,
                platform,
                basename,
                package,
                (short, version, options),
                |other, entry| !self.was_written(other, entry, platform),
            ) {
                return Err(conflict.into());
            }
        }
        Ok(())
    }
}

/// The entry `lockfile` records for `short`@`version` with `options` and
/// `backend` on `platform`: the one whose pins [`write_entry`] carries.
pub(super) fn recorded_entry<'a>(
    lockfile: &'a Lockfile,
    short: &str,
    version: &str,
    options: &BTreeMap<String, String>,
    backend: &str,
    platform: &str,
) -> Option<&'a PlatformInfo> {
    lockfile
        .tools_for(short)
        .and_then(|entries| {
            entries.iter().find(|entry| {
                entry.version == version
                    && entry.options == *options
                    && entry.backend.as_deref().is_none_or(|b| b == backend)
            })
        })
        .and_then(|entry| entry.platforms.get(platform))
}

/// Write `entry` into `lockfile`, as part of `update`: the lockfile it read
/// is where pins recorded with a login are carried from.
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
/// In safe mode a record that changes keeps no URL that only a project's
/// lockfile names, so none is requested ([`names_no_downloads`]).
///
/// Returns whether anything was written. Nothing is written when a check
/// fails ([`CarriedPinUnchecked`]) or a conda package record is shared with
/// an entry `update` wrote that needs other bytes ([`CondaPackageConflict`]).
/// The entries a merge keeps are checked once it is done
/// ([`LockfileUpdate::finish`]).
///
/// [`CondaBackend::locked_download_url`]: crate::backend::conda::CondaBackend::locked_download_url
pub(crate) async fn write_entry(
    lockfile: &mut Lockfile,
    update: &mut LockfileUpdate<'_>,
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
    let previous = &*update.read;
    let recorded = recorded_entry(previous, short, version, options, backend, platform).cloned();
    // Found by key, or by URL for a row an older mise keyed by file name alone.
    let recorded_conda: BTreeMap<String, CondaPackageInfo> = conda
        .iter()
        .filter_map(|(basename, resolved)| {
            existing_conda_row(previous, platform, basename, &resolved.url)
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
        let written = if names_no_downloads(request) {
            let (written, left_out) = lockfile
                .resolved_platform_info_to_write(short, version, options, platform, carried);
            if !left_out.is_empty() {
                warn!(
                    "leaving {} out of the lock entry of {tool} on {platform}: only the lockfile names it, and safe mode does not download from there",
                    left_out.join(", ")
                );
            }
            written
        } else {
            lockfile.platform_info_to_write(short, version, options, platform, carried)
        };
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
                check_carried_artifact_pins(request, resolved, written)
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
            let carried = package.checksum != resolved.checksum;
            // A weak pin carried over the strong checksum the channel now
            // gives is checked and upgraded, even in a record the entry named.
            let upgraded = carried
                && is_weak_checksum(&pin)
                && resolved.checksum.as_deref().is_some_and(|checksum| {
                    crate::hash::is_well_formed_checksum(checksum) && !is_weak_checksum(checksum)
                });
            if unchanged && !upgraded {
                continue;
            }
            // The record replaced, for the same URL, pinned with another
            // algorithm: an entry that names it was resolved with those
            // bytes, which the pins do not show are the same.
            let replaced = existing_conda_row(lockfile, platform, basename, &package.url)
                .filter(|existing| is_lock_url(Some(&existing.url), &package.url))
                .and_then(|existing| existing.checksum.clone())
                .filter(|existing| crate::hash::is_well_formed_checksum(existing))
                .filter(|existing| checksum_algorithm(existing) != checksum_algorithm(&pin));
            if !carried && replaced.is_none() {
                continue;
            }
            let download = crate::backend::conda::CondaBackend::locked_download_url(
                &request.options(),
                &package.url,
            );
            let mut expected = Vec::new();
            if carried {
                expected.push((pin.as_str(), LOCKED_CHECKSUM));
            }
            // A checksum mise computed is of a download, not one the channel
            // vouches for: the pin is what the archive is checked against.
            expected.extend(
                resolved
                    .checksum
                    .as_deref()
                    .filter(|_| !resolved.computed)
                    .map(|c| (c, RELEASE_CHECKSUM)),
            );
            expected.extend(replaced.as_deref().map(|c| (c, LOCKED_CHECKSUM)));
            let sha256 = artifact_checksum(None, &download, None, None, &expected)
                .await
                .map_err(|error| CarriedPinUnchecked {
                    tool: tool.clone(),
                    platform: platform.to_string(),
                    artifact: format!("conda package {basename}"),
                    pin: pin.clone(),
                    error: conda_check_error(&error),
                    lockfile: None,
                })?;
            if !is_strong_pin(&pin) {
                package.checksum = Some(sha256);
            }
        }
        // A kept record whose URL holds a login is written without it, and a
        // locked install then downloads it with the login of the tool's
        // channel instead: checked the same way.
        let mut kept_rewritten = Vec::new();
        for (basename, kept) in &kept_conda_deps {
            // One an entry written before replaced is that entry's record.
            let Some(pin) = kept.checksum.clone().filter(|_| {
                has_login(&kept.url) && lockfile.get_conda_package(platform, basename) == Some(kept)
            }) else {
                continue;
            };
            let url = lock_url(&kept.url);
            let download =
                crate::backend::conda::CondaBackend::locked_download_url(&request.options(), &url);
            let sha256 = artifact_checksum(None, &download, None, None, &[(&pin, LOCKED_CHECKSUM)])
                .await
                .map_err(|error| CarriedPinUnchecked {
                    tool: tool.clone(),
                    platform: platform.to_string(),
                    artifact: format!("conda package {basename}"),
                    pin: pin.clone(),
                    error: conda_check_error(&error),
                    lockfile: None,
                })?;
            let checksum = if is_strong_pin(&pin) { pin } else { sha256 };
            kept_rewritten.push((
                basename.clone(),
                CondaPackageInfo {
                    url,
                    checksum: Some(checksum),
                    computed: false,
                },
            ));
        }
        jdx_err::Ok((written, packages, kept_rewritten))
    };
    let (written, packages, kept_rewritten) =
        crate::toolset::with_safe_mode_tool_scope(&ba, checks).await?;

    // Against the entries this update wrote: one it has yet to write is
    // checked when it is, and one it keeps once it is done.
    let written_before =
        |other: &str, entry: &LockfileTool| update.was_written(other, entry, platform);
    for (basename, _, package) in &packages {
        if let Some(conflict) = conda_package_conflict(
            lockfile,
            platform,
            basename,
            package,
            (short, version, options),
            written_before,
        ) {
            return Err(conflict.into());
        }
    }
    // A tool written earlier in this update may have replaced a record this
    // entry keeps; checked here too, the conflict does not depend on which of
    // the two is written first.
    for (basename, kept) in &kept_conda_deps {
        if let Some(conflict) = conda_package_conflict(
            lockfile,
            platform,
            basename,
            kept,
            (short, version, options),
            written_before,
        ) {
            return Err(conflict.into());
        }
    }

    let key: EntryKey = (
        short.to_string(),
        version.to_string(),
        options.clone(),
        platform.to_string(),
    );
    let mut applied = false;
    if let Some((_, written)) = written {
        applied |= !written.is_empty();
        lockfile.put_platform_info(short, version, Some(backend), options, platform, written);
    }
    for (basename, _, package) in packages {
        applied = true;
        lockfile.set_conda_package(platform, &basename, package);
        update
            .conda_written_by
            .insert((platform.to_string(), basename), key.clone());
    }
    // The same bytes, checked: nothing an entry needs changes.
    for (basename, package) in kept_rewritten {
        applied = true;
        lockfile.set_conda_package(platform, &basename, package);
    }
    update.written.insert(key);
    Ok(applied)
}

/// Why a conda package could not be checked, without the cause's archive
/// URL: a channel's token can be part of its path, which no redaction of a
/// login or query removes.
fn conda_check_error(error: &jdx_err::Report) -> String {
    match error.downcast_ref::<ArtifactMismatch>() {
        Some(mismatch) => format!("its archive does not match {}", mismatch.what),
        None => "its archive could not be downloaded".to_string(),
    }
}

/// The record of conda package `basename` on `platform` to write for
/// `resolved`, the package as resolved: with the pin of `recorded`, its record
/// in the lockfile the update read, when that was written with the channel's
/// login and names the same URL without it (leaving the login out does not
/// re-pin it), else, when the channel gives no checksum for it (mise's own
/// sha256 of a download does not re-pin it) or one of another algorithm,
/// with the pin of the record for the same URL that the
/// lockfile the update read has, or failing that `lockfile` (replacing the
/// record would drop the pin a locked install checks the package against, and
/// a checksum of another algorithm says nothing about the bytes it names).
/// The record read comes first, so the pin does not depend on which entry
/// naming it was written first. A malformed pin, such as a bare hash with no
/// algorithm, is not carried: no download is checked against it. A pin
/// carried is checked against the archive and the checksum resolved before it
/// is written ([`write_entry`]).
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
        && old
            .checksum
            .as_deref()
            .is_some_and(crate::hash::is_well_formed_checksum)
    {
        package.checksum = old.checksum.clone();
    } else if let Some(pin) = recorded
        .into_iter()
        .chain(existing_conda_row(
            lockfile,
            platform,
            basename,
            &package.url,
        ))
        .filter(|existing| is_lock_url(Some(&existing.url), &package.url))
        .filter_map(|existing| existing.checksum.as_deref())
        // A malformed pin pins nothing: it is what `mise lock` repairs.
        .find(|pin| crate::hash::is_well_formed_checksum(pin))
        && (package.computed
            || package
                .checksum
                .as_deref()
                .is_none_or(|new| checksum_algorithm(new) != checksum_algorithm(pin)))
    {
        package.checksum = Some(pin.to_string());
    }
    package.computed = false;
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
    request: &crate::toolset::ToolRequest,
    resolved: &PlatformInfo,
    written: &mut PlatformInfo,
) -> std::result::Result<(), (String, String, jdx_err::Report)> {
    if let Some(pin) = written.checksum.clone()
        && written.checksum != resolved.checksum
        && let Some(url) = written.url.clone()
    {
        let (download, api, headers) = if is_lock_url(resolved.url.as_deref(), &url) {
            let download = download_url(resolved).unwrap_or(&url).to_owned();
            match download_url_api(resolved) {
                Some(api) => (
                    download,
                    Some(api.to_owned()),
                    resolved.download_headers.as_ref(),
                ),
                // The merge keeps the API URL the lockfile has, which a locked
                // install falls back to; the headers resolved go there only on
                // the server they were resolved for.
                None => (
                    download,
                    written.url_api.clone(),
                    headers_for_old_urls(
                        &url,
                        written.url_api.as_deref(),
                        resolved.url.as_deref(),
                        None,
                        resolved.download_headers.as_ref(),
                    ),
                ),
            }
        } else {
            (url.clone(), written.url_api.clone(), None)
        };
        let mut expected = vec![(pin.as_str(), LOCKED_CHECKSUM)];
        expected.extend(resolved.checksum.as_deref().map(|c| (c, RELEASE_CHECKSUM)));
        let sha256 =
            artifact_checksum(Some(request), &download, api.as_deref(), headers, &expected)
                .await
                .map_err(|error| (lock_url(&url), pin.clone(), error))?;
        if !is_strong_pin(&pin) {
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
            Some(fresh) => match artifact_download_urls(fresh) {
                (url, Some(api)) => (url, Some(api), fresh.download_headers.as_ref()),
                // As for the main artifact: the API URL the merge kept, and
                // the headers resolved only on the server they were for.
                (url, None) => (
                    url,
                    artifact.url_api.clone(),
                    headers_for_old_urls(
                        &artifact.url,
                        artifact.url_api.as_deref(),
                        Some(&fresh.url),
                        None,
                        fresh.download_headers.as_ref(),
                    ),
                ),
            },
            None => (artifact.url.clone(), artifact.url_api.clone(), None),
        };
        let mut expected = vec![(pin.as_str(), LOCKED_CHECKSUM)];
        expected.extend(
            fresh
                .and_then(|fresh| fresh.checksum.as_deref())
                .map(|c| (c, RELEASE_CHECKSUM)),
        );
        let sha256 =
            artifact_checksum(Some(request), &download, api.as_deref(), headers, &expected)
                .await
                .map_err(|error| (lock_url(&artifact.url), pin.clone(), error))?;
        if !is_strong_pin(&pin) {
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
                &mut LockfileUpdate::generating(&previous),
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
    /// other bytes fail the update and name the package. A bare hash pins
    /// nothing, so it is not kept over the sha256 the channel gives.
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
        let bare = ARTIFACT_SHA256.trim_start_matches("sha256:");
        for (pin, channel_checksum, ok) in [
            (ARTIFACT_MD5, None, true),
            (bare, Some(ARTIFACT_SHA256), true),
            (OTHER_SHA256, None, false),
        ] {
            let mut lockfile = Lockfile::default();
            lockfile.set_conda_package(
                PLATFORM,
                "zlib-1.3-h0_0",
                CondaPackageInfo {
                    url: with_login(&url),
                    checksum: Some(pin.into()),
                    computed: false,
                },
            );
            let before = lockfile.clone();
            let conda = BTreeMap::from([(
                "zlib-1.3-h0_0".to_string(),
                CondaPackageInfo {
                    url: url.clone(),
                    checksum: channel_checksum.map(str::to_string),
                    computed: false,
                },
            )]);
            let mut update = LockfileUpdate::merging(&lockfile);
            let result = write_entry(
                &mut lockfile,
                &mut update,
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
                        computed: false,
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

    /// A channel that now gives a sha256 for a package the lockfile pinned by
    /// md5 replaces a record other entries may name: the bytes are checked
    /// against both pins before the md5 one is dropped.
    #[tokio::test]
    async fn a_conda_record_pinned_with_another_algorithm_is_checked_before_it_is_replaced() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/channel/linux-64/zlib-1.3-h0_0.conda")
            .with_body("artifact")
            .create_async()
            .await;
        let request = request("conda:fixture", Some(&format!("{}/channel", server.url())));
        let options = BTreeMap::new();
        let url = format!("{}/channel/linux-64/zlib-1.3-h0_0.conda", server.url());
        let other_md5 = "md5:00000000000000000000000000000000";
        for (pin, ok) in [(ARTIFACT_MD5, true), (other_md5, false)] {
            let mut lockfile = Lockfile::default();
            lockfile.set_conda_package(
                PLATFORM,
                "zlib-1.3-h0_0",
                CondaPackageInfo {
                    url: url.clone(),
                    checksum: Some(pin.into()),
                    computed: false,
                },
            );
            let before = lockfile.clone();
            let resolved = CondaPackageInfo {
                url: url.clone(),
                checksum: Some(ARTIFACT_SHA256.into()),
                computed: false,
            };
            let conda = BTreeMap::from([("zlib-1.3-h0_0".to_string(), resolved.clone())]);
            let mut update = LockfileUpdate::merging(&lockfile);
            let result = write_entry(
                &mut lockfile,
                &mut update,
                entry(&request, "conda:fixture", &options, None, conda),
            )
            .await;
            if ok {
                assert!(result.unwrap());
                assert_eq!(
                    lockfile.get_conda_package(PLATFORM, "zlib-1.3-h0_0"),
                    Some(&resolved)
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

    /// An entry that already names a package the lockfile pinned by md5 has
    /// its record upgraded to the sha256 the channel now gives, once the
    /// archive matches both, rather than keep the md5 pin as it was.
    #[tokio::test]
    async fn a_named_conda_record_pinned_by_md5_is_upgraded_to_the_channel_sha256() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/channel/linux-64/zlib-1.3-h0_0.conda")
            .with_body("artifact")
            .create_async()
            .await;
        let request = request("conda:fixture", Some(&format!("{}/channel", server.url())));
        let options = BTreeMap::new();
        let url = format!("{}/channel/linux-64/zlib-1.3-h0_0.conda", server.url());
        let info = PlatformInfo {
            url: Some(format!(
                "{}/channel/linux-64/fixture-1.0-h0_0.conda",
                server.url()
            )),
            checksum: Some(OTHER_SHA256.into()),
            conda_deps: Some(vec!["zlib-1.3-h0_0".into()]),
            ..Default::default()
        };
        let other_md5 = "md5:00000000000000000000000000000000";
        for (pin, ok) in [(ARTIFACT_MD5, true), (other_md5, false)] {
            let mut lockfile = Lockfile::default();
            lockfile.set_platform_info(
                "fixture",
                "1.0",
                Some("conda:fixture"),
                &options,
                PLATFORM,
                info.clone(),
            );
            lockfile.set_conda_package(
                PLATFORM,
                "zlib-1.3-h0_0",
                CondaPackageInfo {
                    url: url.clone(),
                    checksum: Some(pin.into()),
                    computed: false,
                },
            );
            let before = lockfile.clone();
            let resolved = CondaPackageInfo {
                url: url.clone(),
                checksum: Some(ARTIFACT_SHA256.into()),
                computed: false,
            };
            let conda = BTreeMap::from([("zlib-1.3-h0_0".to_string(), resolved.clone())]);
            let mut update = LockfileUpdate::merging(&lockfile);
            let result = write_entry(
                &mut lockfile,
                &mut update,
                entry(
                    &request,
                    "conda:fixture",
                    &options,
                    Some(info.clone()),
                    conda,
                ),
            )
            .await;
            if ok {
                result.unwrap();
                assert_eq!(
                    lockfile.get_conda_package(PLATFORM, "zlib-1.3-h0_0"),
                    Some(&resolved)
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

    /// A package the channel gives no checksum for is pinned by the sha256 of
    /// a download, which does not replace the sha256 `mise.lock` pins it by:
    /// the pin is kept once the archive matches it, and other bytes fail the
    /// update, leaving the lockfile as it was.
    #[tokio::test]
    async fn a_computed_conda_checksum_does_not_replace_the_recorded_pin() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/channel/linux-64/zlib-1.3-h0_0.conda")
            .with_body("artifact")
            .create_async()
            .await;
        let request = request("conda:fixture", Some(&format!("{}/channel", server.url())));
        let options = BTreeMap::new();
        let url = format!("{}/channel/linux-64/zlib-1.3-h0_0.conda", server.url());
        let info = PlatformInfo {
            url: Some(format!(
                "{}/channel/linux-64/fixture-1.0-h0_0.conda",
                server.url()
            )),
            checksum: Some(OTHER_SHA256.into()),
            conda_deps: Some(vec!["zlib-1.3-h0_0".into()]),
            ..Default::default()
        };
        // The channel serves other bytes than the pin names, and mise hashes
        // what it downloaded; the right pin is kept over another hash.
        for (pin, computed, ok) in [
            (ARTIFACT_SHA256, OTHER_SHA256, true),
            (OTHER_SHA256, ARTIFACT_SHA256, false),
        ] {
            let mut lockfile = Lockfile::default();
            let recorded = CondaPackageInfo {
                url: url.clone(),
                checksum: Some(pin.into()),
                computed: false,
            };
            lockfile.set_conda_package(PLATFORM, "zlib-1.3-h0_0", recorded.clone());
            let before = lockfile.clone();
            let resolved = CondaPackageInfo {
                url: url.clone(),
                checksum: Some(computed.into()),
                computed: true,
            };
            let conda = BTreeMap::from([("zlib-1.3-h0_0".to_string(), resolved)]);
            let mut update = LockfileUpdate::merging(&lockfile);
            let result = write_entry(
                &mut lockfile,
                &mut update,
                entry(
                    &request,
                    "conda:fixture",
                    &options,
                    Some(info.clone()),
                    conda,
                ),
            )
            .await;
            if ok {
                result.unwrap();
                assert_eq!(
                    lockfile.get_conda_package(PLATFORM, "zlib-1.3-h0_0"),
                    Some(&recorded)
                );
            } else {
                let error = result.unwrap_err();
                let message = format!("{error:#}");
                assert!(leaves_lockfile_unwritten(&error), "{message}");
                assert!(message.contains("conda package zlib-1.3-h0_0"), "{message}");
                assert!(message.contains(OTHER_SHA256), "{message}");
                assert_eq!(format!("{lockfile:?}"), format!("{before:?}"));
            }
        }
    }

    /// A channel that now gives only an md5 for a package the lockfile pinned
    /// by sha256 does not weaken the pin: the sha256 is kept, under the key that
    /// names the channel even when an older mise keyed the row by file name
    /// alone, once the archive matches both. Other bytes fail the update, and
    /// the error leaves out the archive URL, whose path can hold a token.
    #[tokio::test]
    async fn a_conda_sha256_pin_is_kept_over_a_weaker_checksum_once_checked() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/channel/linux-64/zlib-1.3-h0_0.conda")
            .with_body("artifact")
            .create_async()
            .await;
        let request = request("conda:fixture", Some(&format!("{}/channel", server.url())));
        let options = BTreeMap::new();
        let url = format!("{}/channel/linux-64/zlib-1.3-h0_0.conda", server.url());
        let key = "zlib-1.3-h0_0@0123456789abcdef0123456789abcdef";
        for (pin, ok) in [(ARTIFACT_SHA256, true), (OTHER_SHA256, false)] {
            let mut lockfile = Lockfile::default();
            lockfile.set_conda_package(
                PLATFORM,
                "zlib-1.3-h0_0",
                CondaPackageInfo {
                    url: url.clone(),
                    checksum: Some(pin.into()),
                    computed: false,
                },
            );
            let before = lockfile.clone();
            let conda = BTreeMap::from([(
                key.to_string(),
                CondaPackageInfo {
                    url: url.clone(),
                    checksum: Some(ARTIFACT_MD5.into()),
                    computed: false,
                },
            )]);
            let mut update = LockfileUpdate::merging(&lockfile);
            let result = write_entry(
                &mut lockfile,
                &mut update,
                entry(&request, "conda:fixture", &options, None, conda),
            )
            .await;
            if ok {
                assert!(result.unwrap());
                assert_eq!(
                    lockfile.get_conda_package(PLATFORM, key),
                    Some(&CondaPackageInfo {
                        url: url.clone(),
                        checksum: Some(ARTIFACT_SHA256.into()),
                        computed: false,
                    })
                );
            } else {
                let error = result.unwrap_err();
                let message = format!("{error:#}");
                assert!(leaves_lockfile_unwritten(&error), "{message}");
                assert!(
                    message
                        .contains("its archive does not match the checksum mise.lock pinned it by"),
                    "{message}"
                );
                assert!(!message.contains("/channel/"), "{message}");
                assert_eq!(format!("{lockfile:?}"), format!("{before:?}"));
            }
        }
    }

    /// An entry reused as it was keeps the records of its dependencies. One
    /// recorded with the channel's login is written without it, so it is
    /// downloaded with the login a locked install sends and checked first.
    #[tokio::test]
    async fn a_kept_conda_dependency_recorded_with_a_login_is_checked() {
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
        let info = PlatformInfo {
            url: Some(format!(
                "{}/channel/linux-64/fixture-1.0-h0_0.conda",
                server.url()
            )),
            checksum: Some(OTHER_SHA256.into()),
            conda_deps: Some(vec!["zlib-1.3-h0_0".into()]),
            ..Default::default()
        };
        for (pin, ok) in [(ARTIFACT_MD5, true), (OTHER_SHA256, false)] {
            let mut lockfile = Lockfile::default();
            lockfile.set_conda_package(
                PLATFORM,
                "zlib-1.3-h0_0",
                CondaPackageInfo {
                    url: with_login(&url),
                    checksum: Some(pin.into()),
                    computed: false,
                },
            );
            let before = lockfile.clone();
            let mut update = LockfileUpdate::merging(&lockfile);
            let result = write_entry(
                &mut lockfile,
                &mut update,
                entry(
                    &request,
                    "conda:fixture",
                    &options,
                    Some(info.clone()),
                    BTreeMap::new(),
                ),
            )
            .await;
            if ok {
                assert!(result.unwrap());
                assert_eq!(
                    lockfile.get_conda_package(PLATFORM, "zlib-1.3-h0_0"),
                    Some(&CondaPackageInfo {
                        url: url.clone(),
                        checksum: Some(ARTIFACT_SHA256.into()),
                        computed: false,
                    })
                );
            } else {
                let error = result.unwrap_err();
                let message = format!("{error:#}");
                assert!(leaves_lockfile_unwritten(&error), "{message}");
                assert!(message.contains("conda package zlib-1.3-h0_0"), "{message}");
                assert!(!message.contains("token"), "{message}");
                assert_eq!(format!("{lockfile:?}"), format!("{before:?}"));
            }
        }
    }

    /// A `mise lock` merge that resolves an entry without a checksum keeps the
    /// pin the lockfile has. When the record changes, that pin is checked
    /// against the artifact: other bytes fail and leave the entry as it was.
    /// A bare hash, which names no algorithm to check, becomes the sha256 of
    /// the download; it used to be kept unchecked.
    #[tokio::test]
    async fn a_merge_checks_the_pin_it_keeps_from_the_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool.tar.gz");
        std::fs::write(&path, "artifact").unwrap();
        let url = url::Url::from_file_path(&path).unwrap().to_string();
        let request = request("http:fixture", None);
        let options = BTreeMap::new();
        let bare = ARTIFACT_SHA256.trim_start_matches("sha256:");
        for (pin, written) in [
            (ARTIFACT_SHA256, Some(ARTIFACT_SHA256)),
            (bare, Some(ARTIFACT_SHA256)),
            (OTHER_SHA256, None),
        ] {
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
            let mut update = LockfileUpdate::merging(&lockfile);
            let result = apply_lock_result(&mut lockfile, &mut update, &request, resolution).await;
            if let Some(checksum) = written {
                assert!(result.unwrap());
                let written = lockfile.platform_info("fixture", "1.0", &options, PLATFORM);
                assert_eq!(
                    written.and_then(|info| info.checksum.as_deref()),
                    Some(checksum)
                );
            } else {
                let error = result.unwrap_err();
                assert!(leaves_lockfile_unwritten(&error), "{error:#}");
                assert_eq!(format!("{lockfile:?}"), format!("{before:?}"));
            }
        }
    }

    /// Where the lockfile may not name a place to download from, a record that
    /// changes keeps the pins of the artifacts the resolution names and none of
    /// the URLs it does not. One that stays the same is kept whole.
    #[test]
    fn a_changed_record_keeps_no_url_only_the_lockfile_names() {
        let artifact = |name: &str, api: Option<&str>| crate::lockfile::ArtifactInfo {
            url: format!("https://release.example/{name}"),
            url_api: api.map(str::to_string),
            checksum: Some(ARTIFACT_SHA256.into()),
            ..Default::default()
        };
        let recorded = PlatformInfo {
            url: Some("https://release.example/main".into()),
            url_api: Some("https://other.example/main".into()),
            checksum: Some(ARTIFACT_SHA256.into()),
            tree: Some("digest".into()),
            additional_artifacts: vec![
                artifact("named", Some("https://other.example/named")),
                artifact("unnamed", None),
            ],
            ..Default::default()
        };
        let options = BTreeMap::new();
        let mut lockfile = Lockfile::default();
        lockfile.set_platform_info("fixture", "1.0", None, &options, PLATFORM, recorded.clone());
        let write = |resolved| {
            lockfile.resolved_platform_info_to_write("fixture", "1.0", &options, PLATFORM, resolved)
        };

        let same = PlatformInfo {
            url: recorded.url.clone(),
            ..Default::default()
        };
        assert_eq!(write(same.clone()), (recorded.clone(), vec![]));

        let mut named = artifact("named", None);
        named.checksum = None;
        let (written, left_out) = write(PlatformInfo {
            signer: Some("signer".into()),
            additional_artifacts: vec![named],
            ..same
        });
        assert_eq!(written.url, recorded.url);
        assert_eq!(written.checksum, recorded.checksum);
        assert_eq!((written.url_api, written.tree), (None, None));
        assert_eq!(written.additional_artifacts, [artifact("named", None)]);
        assert_eq!(
            left_out,
            [
                "the API URL",
                "the API URL of an additional artifact",
                "an additional artifact",
            ]
        );

        // One the resolution names is not left out because it has fewer.
        let (written, left_out) = write(PlatformInfo {
            url: recorded.url.clone(),
            url_api: recorded.url_api.clone(),
            additional_artifacts: vec![artifact("unnamed", None)],
            ..Default::default()
        });
        assert_eq!(written.additional_artifacts, [artifact("unnamed", None)]);
        assert!(left_out.is_empty(), "{left_out:?}");

        let (written, left_out) = write(PlatformInfo {
            install: Some("source".into()),
            ..Default::default()
        });
        assert_eq!((written.url, written.checksum), (None, None));
        assert!(written.additional_artifacts.is_empty());
        assert_eq!(left_out.len(), 4);
    }

    /// A merge that resolves an artifact with no checksum and no API URL keeps
    /// both from the lockfile, so a locked install downloads it through that
    /// API URL. The kept pin is checked there too, for the main artifact and
    /// an additional one. An additional artifact used to be checked at the
    /// browser URL only.
    #[tokio::test]
    async fn a_merge_checks_a_kept_pin_through_the_api_url_it_keeps() {
        let mut server = mockito::Server::new_async().await;
        let mut mocks = Vec::new();
        for name in ["main", "extra"] {
            // The browser URL answers with a sign-in page, so the API URL is used.
            mocks.push(
                server
                    .mock("HEAD", format!("/download/{name}.tar.gz").as_str())
                    .with_header("content-type", "text/html")
                    .create_async()
                    .await,
            );
            mocks.push(
                server
                    .mock("GET", format!("/api/assets/{name}").as_str())
                    .with_body("artifact")
                    .expect_at_least(1)
                    .create_async()
                    .await,
            );
        }
        let url = |name: &str| format!("{}/download/{name}.tar.gz", server.url());
        let api = |name: &str| format!("{}/api/assets/{name}", server.url());
        let request = request("github:fixture", None);
        let options = BTreeMap::new();
        let mut lockfile = Lockfile::default();
        lockfile.set_platform_info(
            "fixture",
            "1.0",
            Some("github:fixture"),
            &options,
            PLATFORM,
            PlatformInfo {
                url: Some(url("main")),
                url_api: Some(api("main")),
                checksum: Some(ARTIFACT_SHA256.into()),
                additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                    url: url("extra"),
                    url_api: Some(api("extra")),
                    checksum: Some(ARTIFACT_SHA256.into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let resolution = (
            "fixture".to_string(),
            "1.0".to_string(),
            "github:fixture".to_string(),
            crate::platform::Platform::parse(PLATFORM).unwrap(),
            // Provenance is new, so the record changes and the pins are checked.
            Ok(PlatformInfo {
                url: Some(url("main")),
                size: Some(8),
                provenance: Some(crate::lockfile::ProvenanceType::GithubAttestations),
                additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                    url: url("extra"),
                    size: Some(8),
                    provenance: Some(crate::lockfile::ProvenanceType::GithubAttestations),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            options.clone(),
            BTreeMap::new(),
            LockResolutionStatus::Optional,
        );
        let mut update = LockfileUpdate::merging(&lockfile);
        assert!(
            apply_lock_result(&mut lockfile, &mut update, &request, resolution)
                .await
                .unwrap()
        );
        for mock in mocks {
            mock.assert_async().await;
        }
        let written = lockfile
            .platform_info("fixture", "1.0", &options, PLATFORM)
            .unwrap();
        assert_eq!(written.checksum.as_deref(), Some(ARTIFACT_SHA256));
        assert_eq!(
            written.additional_artifacts[0].checksum.as_deref(),
            Some(ARTIFACT_SHA256)
        );
    }

    /// An entry of a conda tool whose packages come from `channel` on PLATFORM,
    /// with zlib among its dependencies.
    fn conda_entry(lockfile: &mut Lockfile, short: &str, version: &str) {
        lockfile.set_platform_info(
            short,
            version,
            Some(&format!("conda:{short}")),
            &BTreeMap::new(),
            PLATFORM,
            PlatformInfo {
                url: Some(format!(
                    "https://conda.example/linux-64/{short}-{version}-h0_0.conda"
                )),
                checksum: Some(format!("sha256:{short}")),
                conda_deps: Some(vec!["zlib-1.3-h0_0".into()]),
                ..Default::default()
            },
        );
    }

    fn zlib(channel: &str) -> CondaPackageInfo {
        CondaPackageInfo {
            url: format!("https://conda.example/{channel}/linux-64/zlib-1.3-h0_0.conda"),
            checksum: Some(format!("sha256:{channel}")),
            computed: false,
        }
    }

    /// `short`@`version` resolved again, with zlib from `channel`.
    fn conda_resolution(short: &str, version: &str, channel: &str) -> LockResolutionResult {
        (
            short.to_string(),
            version.to_string(),
            format!("conda:{short}"),
            crate::platform::Platform::parse(PLATFORM).unwrap(),
            Ok(PlatformInfo {
                url: Some(format!(
                    "https://conda.example/linux-64/{short}-{version}-h0_0.conda"
                )),
                checksum: Some(format!("sha256:{short}")),
                conda_deps: Some(vec!["zlib-1.3-h0_0".into()]),
                ..Default::default()
            }),
            BTreeMap::new(),
            BTreeMap::from([("zlib-1.3-h0_0".to_string(), zlib(channel))]),
            LockResolutionStatus::Optional,
        )
    }

    /// A `mise lock` merge used to write conda package records over the one
    /// another entry needs. Once every result is applied, a record replaced
    /// under an entry the merge keeps is a conflict, as it is when the
    /// lockfile is generated.
    #[tokio::test]
    async fn a_merge_does_not_replace_a_conda_record_an_entry_it_keeps_needs() {
        let request = request("conda:fixture", None);
        let mut lockfile = Lockfile::default();
        conda_entry(&mut lockfile, "other", "2.0");
        lockfile.set_conda_package(PLATFORM, "zlib-1.3-h0_0", zlib("conda-forge"));
        let mut update = LockfileUpdate::merging(&lockfile);
        let resolution = conda_resolution("fixture", "1.0", "bioconda");
        apply_lock_result(&mut lockfile, &mut update, &request, resolution)
            .await
            .unwrap();
        let error = update.finish(&lockfile).unwrap_err();
        assert!(error.is::<CondaPackageConflict>(), "{error:#}");
        assert!(leaves_lockfile_unwritten(&error));
        let message = format!("{error:#}");
        assert!(message.contains("fixture@1.0 and other@2.0"), "{message}");
    }

    /// Another version of a tool the merge wrote can stay in the lockfile: a
    /// configured version whose refresh failed, or an older one auto-lock
    /// keeps. A record replaced under it is a conflict too. It used to be
    /// skipped as a version the merge would prune. Once it is pruned, the
    /// record is written.
    #[tokio::test]
    async fn a_merge_does_not_replace_a_conda_record_another_version_it_keeps_needs() {
        let request = request("conda:fixture", None);
        let mut read = Lockfile::default();
        conda_entry(&mut read, "fixture", "1.0");
        conda_entry(&mut read, "fixture", "2.0");
        read.set_conda_package(PLATFORM, "zlib-1.3-h0_0", zlib("conda-forge"));
        let mut lockfile = read.clone();
        let mut update = LockfileUpdate::merging(&lockfile);
        let resolution = conda_resolution("fixture", "2.0", "bioconda");
        apply_lock_result(&mut lockfile, &mut update, &request, resolution)
            .await
            .unwrap();
        let error = update.finish(&lockfile).unwrap_err();
        assert!(error.is::<CondaPackageConflict>(), "{error:#}");
        let message = format!("{error:#}");
        assert!(message.contains("fixture@2.0 and fixture@1.0"), "{message}");

        lockfile.retain_tool_versions("fixture", &BTreeSet::from(["2.0".to_string()]));
        update.finish(&lockfile).unwrap();
    }

    /// Two entries share a pinned record. One resolves it at the same URL with
    /// another checksum, the other with none, so it keeps the pin it read.
    /// They conflict in either order. Written second, the one with no
    /// checksum used to take the first one's checksum from the record just
    /// written, which then looked unchanged and was neither checked nor
    /// reported.
    #[tokio::test]
    async fn a_conda_pin_kept_for_a_package_with_no_checksum_does_not_depend_on_order() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/channel/linux-64/zlib-1.3-h0_0.conda")
            .with_body("artifact")
            .create_async()
            .await;
        let channel = format!("{}/channel", server.url());
        let url = format!("{channel}/linux-64/zlib-1.3-h0_0.conda");
        let zlib = |checksum: Option<&str>| CondaPackageInfo {
            url: url.clone(),
            checksum: checksum.map(str::to_string),
            computed: false,
        };
        let mut read = Lockfile::default();
        conda_entry(&mut read, "fixture", "1.0");
        conda_entry(&mut read, "other", "2.0");
        read.set_conda_package(PLATFORM, "zlib-1.3-h0_0", zlib(Some(ARTIFACT_SHA256)));
        for order in [["fixture", "other"], ["other", "fixture"]] {
            let mut lockfile = read.clone();
            let mut update = LockfileUpdate::merging(&lockfile);
            let mut result = Ok(());
            for short in order {
                let (version, checksum) = match short {
                    "fixture" => ("1.0", Some(OTHER_SHA256)),
                    _ => ("2.0", None),
                };
                let request = request(&format!("conda:{short}"), Some(&channel));
                let mut resolution = conda_resolution(short, version, "unused");
                resolution.6 = BTreeMap::from([("zlib-1.3-h0_0".to_string(), zlib(checksum))]);
                if let Err(error) =
                    apply_lock_result(&mut lockfile, &mut update, &request, resolution).await
                {
                    result = Err(error);
                    break;
                }
            }
            let error = result.and_then(|()| update.finish(&lockfile)).unwrap_err();
            assert!(error.is::<CondaPackageConflict>(), "{order:?}: {error:#}");
        }
    }

    /// Two tools that share a dependency and both move it to another channel
    /// agree on its record: the merge writes it in either order. It used to
    /// fail on the first, against the other tool's entry not yet written.
    /// One written with another record still conflicts, in either order.
    #[tokio::test]
    async fn a_merge_writes_a_conda_record_its_entries_agree_on() {
        let mut read = Lockfile::default();
        conda_entry(&mut read, "fixture", "1.0");
        conda_entry(&mut read, "other", "2.0");
        read.set_conda_package(PLATFORM, "zlib-1.3-h0_0", zlib("conda-forge"));
        for (other_channel, agree) in [("bioconda", true), ("conda-forge", false)] {
            for order in [["fixture", "other"], ["other", "fixture"]] {
                let mut lockfile = read.clone();
                let mut update = LockfileUpdate::merging(&lockfile);
                let mut result = Ok(());
                for short in order {
                    let (version, channel) = match short {
                        "fixture" => ("1.0", "bioconda"),
                        _ => ("2.0", other_channel),
                    };
                    let request = request(&format!("conda:{short}"), None);
                    let resolution = conda_resolution(short, version, channel);
                    if let Err(error) =
                        apply_lock_result(&mut lockfile, &mut update, &request, resolution).await
                    {
                        result = Err(error);
                        break;
                    }
                }
                let result = result.and_then(|()| update.finish(&lockfile));
                if agree {
                    result.unwrap();
                    assert_eq!(
                        lockfile.get_conda_package(PLATFORM, "zlib-1.3-h0_0"),
                        Some(&zlib("bioconda"))
                    );
                } else {
                    let error = result.unwrap_err();
                    assert!(error.is::<CondaPackageConflict>(), "{order:?}: {error:#}");
                }
            }
        }
    }
}
