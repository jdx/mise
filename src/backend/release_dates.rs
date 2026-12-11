//! Release dates of installed versions, for `version_order = "published_at"`.
//!
//! Under that order the version numbers do not say which installed version is
//! newest, and choosing among installed versions must work offline. So each
//! installation keeps the publication date of its release, written when a
//! listing that has it is read and when the version is installed.

use std::path::{Path, PathBuf};

use jiff::Timestamp;

use crate::args::BackendArg;
use crate::backend::VersionInfo;
use crate::toolset::install_state;
use crate::{dirs, env, file};

/// Holds the date and, on a second line, [`STABLE`] or [`PRERELEASE`] when the
/// source says which the release is.
const MARKER: &str = ".mise.published-at";
const STABLE: &str = "stable";
const PRERELEASE: &str = "prerelease";

/// Stamps every installed version of `ba` that `versions` has a date for.
pub(super) fn record_installed(ba: &BackendArg, versions: &[VersionInfo]) {
    let installed = install_state::list_versions_for(ba);
    if installed.is_empty() {
        return;
    }
    for info in versions {
        if installed.contains(&info.version) {
            record(&version_dir(ba, &info.version), info);
        }
    }
}

/// Stamps one installation. Failure is not an error: a shared install dir may
/// not be writable, and an unstamped version only loses to stamped ones.
pub(super) fn record(install_path: &Path, info: &VersionInfo) {
    let Some(date) = info.created_at_timestamp() else {
        return;
    };
    if !install_path.is_dir() {
        return;
    }
    // A listing that does not know keeps what an earlier one said.
    let prerelease = info.prerelease.or_else(|| marked_prerelease(install_path));
    if read(install_path) == Some(date) && marked_prerelease(install_path) == prerelease {
        return;
    }
    let contents = match prerelease {
        Some(false) => format!("{date}\n{STABLE}"),
        Some(true) => format!("{date}\n{PRERELEASE}"),
        None => date.to_string(),
    };
    if let Err(err) = file::write_atomic(install_path.join(MARKER), contents) {
        debug!(
            "failed to record the release date in {}: {err:#}",
            install_path.display()
        );
        return;
    }
    // Which version is `latest` may have changed, so shells have to look again.
    if let Err(err) = file::touch_dir(&dirs::DATA) {
        trace!("error touching data directory: {err:?}");
    }
}

fn read(install_path: &Path) -> Option<Timestamp> {
    std::fs::read_to_string(install_path.join(MARKER))
        .ok()?
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()
}

/// What the source said about the release installed at `install_path`:
/// `Some(false)` for stable and `Some(true)` for a pre-release, whatever its
/// version looks like.
pub(crate) fn marked_prerelease(install_path: &Path) -> Option<bool> {
    let contents = std::fs::read_to_string(install_path.join(MARKER)).ok()?;
    match contents.lines().nth(1)? {
        STABLE => Some(false),
        PRERELEASE => Some(true),
        _ => None,
    }
}

/// [`marked_prerelease`] for `version` of `ba`, wherever it is installed.
pub(super) fn version_marked_prerelease(ba: &BackendArg, version: &str) -> Option<bool> {
    marked_prerelease(&version_dir(ba, version))
}

/// Whether any installed version of `ba` has a stored release date.
pub(super) fn any_recorded(ba: &BackendArg) -> bool {
    install_state::list_versions_for(ba)
        .iter()
        .any(|v| read(&version_dir(ba, v)).is_some())
}

/// Orders installed `versions` of `ba` oldest to newest by release date,
/// wherever each is installed. Versions without one keep their order and sort
/// first, as in a remote listing.
pub(super) fn sort_installed(ba: &BackendArg, versions: &mut [String]) {
    versions.sort_by_cached_key(|v| read(&version_dir(ba, v)));
}

/// [`sort_installed`] for the versions in one installs directory.
pub(crate) fn sort_in_dir(installs_dir: &Path, versions: &mut [String]) {
    versions.sort_by_cached_key(|v| read(&installs_dir.join(v)));
}

/// Where `version` of `ba` is installed: the identity-layout installation it
/// names, else the user's directory, else a system or shared one.
fn version_dir(ba: &BackendArg, version: &str) -> PathBuf {
    if let Some(dir) = crate::install_layout::resolver::physical_dir(ba, version) {
        return dir;
    }
    let primary = installs_path(ba).join(version);
    if primary.is_dir() {
        return primary;
    }
    env::shared_install_dirs()
        .into_iter()
        .map(|dir| dir.join(ba.tool_dir_name()).join(version))
        .find(|dir| dir.is_dir())
        .unwrap_or(primary)
}

/// The directory holding the installs of `ba`, which for a tool installed only
/// in a system or shared dir is that dir.
pub(super) fn installs_path(ba: &BackendArg) -> PathBuf {
    install_state::get_tool(&ba.short)
        .and_then(|tool| tool.installs_path)
        .unwrap_or_else(|| ba.installs_path().to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(version: &str, created_at: Option<&str>) -> VersionInfo {
        VersionInfo {
            version: version.to_string(),
            created_at: created_at.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn installed_versions_sort_by_release_date_with_undated_first() {
        let dir = tempfile::tempdir().unwrap();
        for (version, created_at) in [
            ("0.175.0-alpha.28.1", Some("2026-12-08T23:48:00Z")),
            ("0.176.0-alpha.39", Some("2026-12-08T04:11:00Z")),
            ("0.177.0", None),
        ] {
            let path = dir.path().join(version);
            std::fs::create_dir(&path).unwrap();
            record(&path, &info(version, created_at));
        }
        let mut versions = ["0.175.0-alpha.28.1", "0.176.0-alpha.39", "0.177.0"].map(String::from);
        sort_in_dir(dir.path(), &mut versions);
        assert_eq!(
            versions,
            ["0.177.0", "0.176.0-alpha.39", "0.175.0-alpha.28.1"]
        );
    }
}
