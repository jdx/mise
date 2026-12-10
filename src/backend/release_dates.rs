//! Release dates of installed versions, for `version_order = "published_at"`.
//!
//! Under that order the version numbers do not say which installed version is
//! newest, and choosing among installed versions must work offline. So each
//! installation keeps the publication date of its release, written when a
//! listing that has it is read and when the version is installed.

use std::path::Path;

use jiff::Timestamp;

use crate::args::BackendArg;
use crate::backend::VersionInfo;
use crate::file;
use crate::toolset::install_state;

const MARKER: &str = ".mise.published-at";

/// Stamps every installed version of `ba` that `versions` has a date for.
pub(super) fn record_installed(ba: &BackendArg, versions: &[VersionInfo]) {
    let installed = install_state::list_versions_for(ba);
    if installed.is_empty() {
        return;
    }
    let installs_path = installs_path(ba);
    for info in versions {
        if installed.contains(&info.version) {
            record(&installs_path.join(&info.version), info);
        }
    }
}

/// Stamps one installation. Failure is not an error: a shared install dir may
/// not be writable, and an unstamped version only loses to stamped ones.
pub(super) fn record(install_path: &Path, info: &VersionInfo) {
    let Some(date) = info.created_at_timestamp() else {
        return;
    };
    if !install_path.is_dir() || read(install_path) == Some(date) {
        return;
    }
    if let Err(err) = file::write(install_path.join(MARKER), date.to_string()) {
        debug!(
            "failed to record the release date in {}: {err:#}",
            install_path.display()
        );
    }
}

fn read(install_path: &Path) -> Option<Timestamp> {
    std::fs::read_to_string(install_path.join(MARKER))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Orders installed `versions` oldest to newest by release date. Versions
/// without one keep their order and sort first, as in a remote listing.
pub(crate) fn sort_installed(installs_dir: &Path, versions: &mut [String]) {
    versions.sort_by_cached_key(|v| read(&installs_dir.join(v)));
}

/// The directory holding the installs of `ba`, which for a tool installed only
/// in a system or shared dir is that dir.
pub(super) fn installs_path(ba: &BackendArg) -> std::path::PathBuf {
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
        sort_installed(dir.path(), &mut versions);
        assert_eq!(
            versions,
            ["0.177.0", "0.176.0-alpha.39", "0.175.0-alpha.28.1"]
        );
    }
}
