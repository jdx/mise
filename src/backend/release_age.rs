//! Release dates for the release-age cutoff (`minimum_release_age`, `--before`):
//! dates read on demand during a run, and which cached listings a cutoff can reuse.

use std::fmt::Debug;
use std::sync::{LazyLock, Mutex};

use jiff::{SignedDuration, Timestamp};

use super::{Backend, VersionCacheManager, backend_type::BackendType, version_info::VersionInfo};
use crate::args::BackendArg;
use crate::config::{Settings, SettingsExt};
use crate::duration::parse_into_timestamp;
use crate::install_before::{
    is_default_cutoff, release_age_list_window, resolve_before_date_for_tool,
};
use crate::toolset::ToolVersionOptions;
use indexmap::IndexMap;

/// Whether a remote-version list gives every version a release date in a form
/// that parses. A release-age cutoff admits a version without one, so only
/// such a list shows what the cutoff would hide.
pub(super) fn dates_every_version(versions: &[VersionInfo]) -> bool {
    !versions.is_empty()
        && versions.iter().all(|v| {
            v.created_at
                .as_deref()
                .is_some_and(|created_at| parse_into_timestamp(created_at).is_ok())
        })
}

/// Load a cached remote-version list that is past `fetch_remote_versions_cache`
/// but within the tool's release-age window (`release_age_list_window`), so a
/// command that only needs a matching version does not fetch it again. Only a
/// list that dates every version qualifies: the cutoff keeps a release newer
/// than such a list out of reach for the window anyway, while an undated
/// release would be picked as soon as it is listed.
///
/// Both option sets count, and the shorter window wins: the configured
/// options shape the list, and the request's may shorten the cutoff. A list
/// already in memory, adopted for an earlier request with a longer window, is
/// dropped when it is too old for this one.
pub(super) fn adopt_cached_remote_versions_within_release_age(
    ba: &BackendArg,
    cache: &mut VersionCacheManager,
    opts: [&ToolVersionOptions; 2],
) {
    let window = opts
        .iter()
        .map(|opts| release_age_list_window(ba, opts.minimum_release_age()))
        .min()
        .flatten();
    let Some(allowed) = window.or_else(|| Settings::get().fetch_remote_versions_cache()) else {
        return;
    };
    cache.forget_memory_older_than(allowed);
    let Some(window) = window else {
        return;
    };
    if cache.has_fresh_value() {
        return;
    }
    if cache.adopt_file_if_fresh_for(Some(window), |_, versions| dates_every_version(versions)) {
        debug!(
            "Using the cached version list for {ba}, within its {}m release-age window",
            window.as_secs() / 60
        );
    }
}

pub(super) fn effective_latest_before_date<B: Backend + ?Sized>(
    backend: &B,
    opts: &ToolVersionOptions,
    before_date: Option<Timestamp>,
) -> jdx_err::Result<Option<Timestamp>> {
    if before_date.is_some() {
        return Ok(before_date);
    }

    resolve_before_date_for_tool(backend.ba(), None, opts.minimum_release_age())
}

pub(super) fn latest_stable_candidate_allowed_by_before_date(
    version: &str,
    info: Option<&VersionInfo>,
    before: Timestamp,
) -> bool {
    let Some(info) = info else {
        if before > crate::duration::process_now() {
            debug!(
                "Latest stable version {version} is missing from remote version metadata, but the cutoff is in the future"
            );
            return true;
        }
        debug!(
            "Latest stable version {version} is missing from remote version metadata; falling back to full version list"
        );
        return false;
    };
    let Some(created_at) = info.created_at.as_deref() else {
        // The same rule as `VersionInfo::filter_by_date`: a version the backend
        // cannot date is allowed, so a plugin's own stable choice is kept
        // rather than replaced by whatever the full list ends with.
        debug!("Latest stable version {version} has no release date metadata, allowing it");
        return true;
    };
    match parse_into_timestamp(created_at) {
        Ok(created) => created < before,
        Err(err) => {
            debug!(
                "Failed to parse release date for latest stable version {version}: {created_at}: {err:#}"
            );
            false
        }
    }
}

/// Release dates read one version at a time during this run, keyed by resolved
/// backend and version.
///
/// The key is `BackendArg::full()`, not the short name: a registry entry can
/// offer several backends under one short name, and a date read for one of
/// them says nothing about the same version of another.
///
/// `Backend::fetch_version_created_at` goes to the network, and two separate
/// things need each answer: the walk that applies a release-age cutoff, and the
/// error message that explains which versions the cutoff hid. Without a shared
/// record the message re-reads the cached listing, where those versions are
/// still undated, and falls back to a bare "no versions found" — dropping the
/// remedy that tells the user which version to pin or how to lower the cutoff.
///
/// Only an answer is kept, never the absence of one. "No date" is what a
/// backend reports for an offline run, a source that could not be reached and
/// metadata it could not parse, and holding onto that would keep a version
/// unchecked for the rest of the process. A release date that was read, on the
/// other hand, describes a release that already happened and cannot change.
pub(super) type OnDemandReleaseDates = IndexMap<(String, String), String>;
static ON_DEMAND_RELEASE_DATES: LazyLock<Mutex<OnDemandReleaseDates>> =
    LazyLock::new(Default::default);

/// How many dates to keep. Reaching this needs a cutoff deep enough to walk
/// past a listing's dated versions, repeated across hundreds of tools, so a CLI
/// run never comes close; the bound is here so a long-lived process (a daemon,
/// an embedded use) cannot grow this without end.
const ON_DEMAND_RELEASE_DATE_LIMIT: usize = 1024;

/// `published`, unless it is later than the listed date by more than the
/// backend's publish delay. A file that new was uploaded again, by a mirror or a
/// later repair, and says nothing about when the version was released.
pub(super) fn plausible_publish_time(
    delay: Option<SignedDuration>,
    listed: Option<&VersionInfo>,
    published: String,
) -> String {
    if let (Some(delay), Some(listed)) = (delay, listed)
        && let (Some(listed_at), Some(listed_date)) =
            (listed.created_at_timestamp(), &listed.created_at)
        && parse_into_timestamp(&published)
            .is_ok_and(|published_at| published_at.duration_since(listed_at) > delay)
    {
        return listed_date.clone();
    }
    published
}

/// Lower bounds from a [`PartialReleaseDate`] that held a version back. Kept apart from the
/// exact dates: one holds the version back under a cutoff it is after, and says nothing under a
/// later one.
static RELEASE_DATE_FLOORS: LazyLock<Mutex<OnDemandReleaseDates>> = LazyLock::new(Default::default);

pub(super) fn released_after(created_at: &str, before: Timestamp) -> bool {
    VersionInfo {
        created_at: Some(created_at.to_string()),
        ..Default::default()
    }
    .hidden_by_date(before)
}

/// Gives a listed version the date the cutoff went by: the one read on demand, or else a lower
/// bound, which only ever moves a version the listing allows past `before`.
pub(super) fn apply_release_date(
    v: &mut VersionInfo,
    exact: Option<String>,
    floor: Option<String>,
    before: Timestamp,
) {
    if exact.is_some() {
        v.created_at = exact;
    } else if !v.hidden_by_date(before)
        && let Some(at_least) = floor.filter(|at_least| released_after(at_least, before))
    {
        v.created_at = Some(at_least);
    }
}

pub(super) fn remember_on_demand_release_date(
    backend: &str,
    version: &str,
    created_at: Option<&str>,
) {
    remember_release_date(&ON_DEMAND_RELEASE_DATES, backend, version, created_at);
}

pub(super) fn remember_release_date_floor(backend: &str, version: &str, at_least: Option<&str>) {
    remember_release_date(&RELEASE_DATE_FLOORS, backend, version, at_least);
}

fn remember_release_date(
    dates: &Mutex<OnDemandReleaseDates>,
    backend: &str,
    version: &str,
    created_at: Option<&str>,
) {
    let Some(created_at) = created_at else {
        return;
    };
    if let Ok(mut dates) = dates.lock() {
        evict_oldest_release_dates(&mut dates, ON_DEMAND_RELEASE_DATE_LIMIT);
        dates.insert(
            (backend.to_string(), version.to_string()),
            created_at.to_string(),
        );
    }
}

/// Make room for one more date by dropping the oldest.
///
/// The oldest rather than the whole map: another resolution may still be
/// relying on a date it stored to say which versions its cutoff hid. Losing one
/// costs a repeated lookup, nothing more.
pub(super) fn evict_oldest_release_dates<V>(
    dates: &mut IndexMap<(String, String), V>,
    limit: usize,
) {
    while dates.len() >= limit {
        dates.shift_remove_index(0);
    }
}

/// [`Backend::fetch_version_created_at`] could read only part of what dates a version: it is no
/// older than `at_least`, and may be newer. A cutoff before `at_least` holds the version back;
/// any other cutoff is left unchecked.
#[derive(Debug, thiserror::Error)]
#[error("released at {at_least} or later: {reason}")]
pub(crate) struct PartialReleaseDate {
    pub(crate) at_least: String,
    pub(crate) reason: String,
}

/// Versions a release-age cutoff let through because no date could be found,
/// keyed by the tool's short name and version, with the cutoff that went
/// unchecked.
///
/// The short name rather than the full backend: a registry entry that routes by
/// version (`nub` on GitHub from 0.9.5, on npm below it) lists a version through
/// one backend and installs it through another, but both carry the short name.
///
/// Resolution only records them. Resolution also runs for `mise env`, `mise ls`
/// and `mise outdated`, which a shell prompt can trigger on every command, so
/// the warning waits until the version is about to be installed
/// ([`warn_if_release_date_unchecked`]).
/// The value is the cutoff and, when the date lookup failed rather than came
/// back empty, why.
type UndatedReleases = IndexMap<(String, String), (Timestamp, Option<String>)>;
static UNDATED_RELEASES: LazyLock<Mutex<UndatedReleases>> = LazyLock::new(Default::default);

pub(super) fn note_undated_release(
    tool: &str,
    version: &str,
    before: Timestamp,
    lookup_error: Option<String>,
) {
    if let Ok(mut undated) = UNDATED_RELEASES.lock() {
        evict_oldest_release_dates(&mut undated, ON_DEMAND_RELEASE_DATE_LIMIT);
        undated.insert(
            (tool.to_string(), version.to_string()),
            (before, lookup_error),
        );
    }
}

pub(super) fn clear_undated_release(tool: &str, version: &str) {
    if let Ok(mut undated) = UNDATED_RELEASES.lock() {
        undated.shift_remove(&(tool.to_string(), version.to_string()));
    }
}

/// What went unchecked for `version`, if resolution picked it without a
/// release date: the cutoff, and the lookup error if one was raised.
pub(super) fn unchecked_release(tool: &str, version: &str) -> Option<(Timestamp, Option<String>)> {
    UNDATED_RELEASES
        .lock()
        .ok()?
        .get(&(tool.to_string(), version.to_string()))
        .cloned()
}

/// The cutoff that went unchecked for `version`, if resolution picked it
/// without a release date.
#[cfg(test)]
pub(super) fn unchecked_release_cutoff(tool: &str, version: &str) -> Option<Timestamp> {
    unchecked_release(tool, version).map(|(before, _)| before)
}

/// Warn that `version` is about to be installed although the release-age cutoff
/// could not check it, because its backend returned no release date for it.
/// Silent for a version resolution did not pick under a cutoff. `nix:` tools never have a
/// date, so they share one warning, and only a cutoff that the user asked for is worth it.
/// `minimum_release_age` is the tool's option.
pub(crate) fn warn_if_release_date_unchecked(
    ba: &BackendArg,
    minimum_release_age: Option<&str>,
    version: &str,
) {
    let backend = ba.full();
    match unchecked_release(&ba.short, version) {
        Some((before, Some(err))) => warn_once!(
            "{backend}@{version}: could not read its release date to check the {before} cutoff, allowing it: {err} (exclude it with minimum_release_age_excludes to silence this)"
        ),
        Some((before, None))
            if ba.backend_type() == BackendType::Nix
                && is_default_cutoff(ba, minimum_release_age, before) => {}
        Some((_, None)) if ba.backend_type() == BackendType::Nix => warn_once!(
            "nixpkgs has no release dates, so minimum_release_age cannot be checked for nix: tools and they are allowed (add \"nix:*\" to minimum_release_age_excludes to silence this)"
        ),
        Some((before, None)) => warn_once!(
            "{backend}@{version} has no release date, so the {before} cutoff cannot be checked and it is allowed (exclude it with minimum_release_age_excludes to silence this)"
        ),
        None => {}
    }
}

pub(super) fn on_demand_release_date(backend: &str, version: &str) -> Option<String> {
    cached_release_date(&ON_DEMAND_RELEASE_DATES, backend, version)
}

pub(super) fn release_date_floor(backend: &str, version: &str) -> Option<String> {
    cached_release_date(&RELEASE_DATE_FLOORS, backend, version)
}

fn cached_release_date(
    dates: &Mutex<OnDemandReleaseDates>,
    backend: &str,
    version: &str,
) -> Option<String> {
    dates
        .lock()
        .ok()?
        .get(&(backend.to_string(), version.to_string()))
        .cloned()
}
