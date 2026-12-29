//! What `mise lock --dry-run` reports: the difference between a lockfile as
//! read and the same lockfile after this run resolved into it.

use std::collections::BTreeMap;

use console::style;
use mise_util::redactions::redact_output;

use super::{LockTool, platform_tasks};
use crate::backend::platform_target::PlatformTarget;
use crate::lockfile::{Lockfile, LockfileTool, PlatformInfo, ProvenanceType};
use crate::platform::Platform;

/// The change to one stored entry on one platform: `(version, options,
/// platform key, change)`. The key is empty for a change to an entry that
/// records no platforms, as most package manager backends write.
type Change = (String, BTreeMap<String, String>, String, EntryChange);

/// What resolving would do to one tool version's entry on one platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EntryChange {
    /// The lockfile has no entry for the tool.
    NewEntry,
    /// The tool is locked at other versions, which this one replaces.
    VersionChange { from: Vec<String> },
    /// The version is locked, but with other options.
    OptionsChange,
    /// The version is locked, but not for this platform.
    NewPlatform,
    /// The platform entry gains, changes or loses these fields.
    Updated(Vec<String>),
    /// The platform entry would be dropped.
    Removed,
    /// Resolution leaves the entry as it is.
    Unchanged,
    /// Nothing was resolved for this platform, and nothing is locked for it.
    Unresolved,
}

impl EntryChange {
    fn changes(&self) -> bool {
        !matches!(self, Self::Unchanged | Self::Unresolved)
    }
}

impl std::fmt::Display for EntryChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NewEntry => write!(f, "new entry"),
            Self::VersionChange { from } => write!(f, "version change from {}", from.join(", ")),
            Self::OptionsChange => write!(f, "options changed"),
            Self::NewPlatform => write!(f, "new platform"),
            Self::Updated(fields) => write!(f, "{}", fields.join(", ")),
            Self::Removed => write!(f, "entry removed"),
            Self::Unchanged => write!(f, "unchanged"),
            Self::Unresolved => write!(f, "nothing resolved"),
        }
    }
}

/// One line of the dry-run report.
#[derive(Debug)]
pub(super) struct EntryLine {
    short: String,
    version: String,
    platform: String,
    change: EntryChange,
}

/// The change to each platform entry locking `tools` on `platforms` makes,
/// comparing `before` (the lockfile as read) with `after` (the lockfile
/// once resolved). Each stored entry is reported once, including entries
/// the run drops; versions in `stale_versions` are left to the prune
/// message.
pub(super) fn entry_changes(
    before: &Lockfile,
    after: &Lockfile,
    tools: &[LockTool],
    platforms: &[Platform],
    stale_versions: &BTreeMap<String, Vec<String>>,
) -> Vec<EntryLine> {
    let mut lines = Vec::new();
    let mut shorts: Vec<&str> = Vec::new();
    for (ba, _) in tools {
        if !shorts.contains(&ba.short.as_str()) {
            shorts.push(&ba.short);
        }
    }
    let tasks = platform_tasks(tools, platforms);
    for short in shorts {
        let tools: Vec<&LockTool> = tools.iter().filter(|(ba, _)| ba.short == short).collect();
        // The versions this run locks for the tool, which do not replace each other.
        let locked_here: Vec<&str> = tools.iter().map(|(_, tv)| tv.version.as_str()).collect();
        let keys = platform_keys(&tools, platforms);
        let stale: &[String] = stale_versions.get(short).map_or(&[], Vec::as_slice);
        let attempted: Vec<Attempt> = tasks
            .iter()
            .filter(|(ba, _, _)| ba.short == short)
            .map(|(ba, tv, platform)| {
                let options = crate::backend::get(ba).and_then(|backend| {
                    backend
                        .lockfile_options(&tv.request, &PlatformTarget::new(platform.clone()))
                        .ok()
                });
                (tv.version.clone(), options, platform.to_key())
            })
            .collect();
        let changes = short_changes(before, after, short, &locked_here, &keys, stale, attempted);
        lines.extend(
            changes
                .into_iter()
                .map(|(version, _, platform, change)| EntryLine {
                    short: short.to_string(),
                    version,
                    platform,
                    change,
                }),
        );
    }
    lines
}

/// One entry this run tried to resolve: `(version, lockfile options, platform
/// key)`, with no options when the backend could not say which apply.
type Attempt = (String, Option<BTreeMap<String, String>>, String);

/// The changes to `short`'s entries (see [`tool_changes`]), plus an
/// `Unresolved` change for each of `attempted` that neither lockfile has an
/// entry for.
fn short_changes(
    before: &Lockfile,
    after: &Lockfile,
    short: &str,
    locked_here: &[&str],
    keys: &[String],
    stale: &[String],
    attempted: Vec<Attempt>,
) -> Vec<Change> {
    let mut changes = tool_changes(before, after, short, locked_here, keys, stale);
    add_unresolved(&mut changes, attempted);
    changes
}

/// Add an `Unresolved` change for each attempt no change covers. An attempt
/// whose options are unknown is covered by any entry of its version and
/// platform, rather than by an entry without options.
fn add_unresolved(changes: &mut Vec<Change>, attempted: impl IntoIterator<Item = Attempt>) {
    for (version, options, key) in attempted {
        let covered = changes.iter().any(|(v, o, k, _)| {
            *v == version
                && (*k == key || k.is_empty())
                && options.as_ref().is_none_or(|options| o == options)
        });
        if !covered {
            changes.push((
                version,
                options.unwrap_or_default(),
                key,
                EntryChange::Unresolved,
            ));
        }
    }
}

/// The platform keys an entry of `tools` can be stored under on
/// `platforms`, whether or not a tool's `os` option still allows them, so
/// that entries the run drops are seen too.
fn platform_keys(tools: &[&LockTool], platforms: &[Platform]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for (ba, tv) in tools {
        let backend = crate::backend::get(ba);
        for platform in platforms {
            let variants = backend
                .as_ref()
                .map(|backend| backend.platform_variants_for(tv, platform))
                .unwrap_or_default();
            for key in
                std::iter::once(platform.to_key()).chain(variants.iter().map(Platform::to_key))
            {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
    }
    keys
}

/// The change to each of `short`'s entries on each of `keys` (the
/// platforms this run targets), one per stored option variant and only where
/// either lockfile has the platform. Platforms the lockfile stores outside
/// `keys` are reported only when they change, as when generation drops them.
/// Versions in `stale` are left to the prune message.
fn tool_changes(
    before: &Lockfile,
    after: &Lockfile,
    short: &str,
    locked_here: &[&str],
    keys: &[String],
    stale: &[String],
) -> Vec<Change> {
    let same =
        |a: &LockfileTool, b: &LockfileTool| a.version == b.version && a.options == b.options;
    // Rows with the same version and options are reported, and counted, once.
    let entries = |lockfile| {
        let mut entries: Vec<&LockfileTool> = Vec::new();
        for entry in Lockfile::tools_for(lockfile, short).into_iter().flatten() {
            if !entries.iter().any(|seen| same(seen, entry)) {
                entries.push(entry);
            }
        }
        entries
    };
    let before_entries = entries(before);
    let after_entries = entries(after);
    let mut all_keys: Vec<String> = keys.to_vec();
    for entry in before_entries.iter().chain(&after_entries) {
        for key in entry.platforms.keys() {
            if !all_keys.contains(key) {
                all_keys.push(key.clone());
            }
        }
    }
    let mut changes = Vec::new();
    for after_entry in &after_entries {
        if stale.contains(&after_entry.version) {
            continue;
        }
        let before_entry = before_entries.iter().find(|entry| same(entry, after_entry));
        // The versions this entry would replace.
        let replaced = || {
            let mut from: Vec<String> = Vec::new();
            for entry in &before_entries {
                if !locked_here.contains(&entry.version.as_str()) && !from.contains(&entry.version)
                {
                    from.push(entry.version.clone());
                }
            }
            if from.is_empty() {
                EntryChange::NewEntry
            } else {
                EntryChange::VersionChange { from }
            }
        };
        if before_entry.is_none() && after_entry.platforms.is_empty() {
            let same_version = |entry: &LockfileTool| entry.version == after_entry.version;
            let change = if before_entries.iter().any(|entry| same_version(entry)) {
                EntryChange::OptionsChange
            } else {
                replaced()
            };
            changes.push((
                after_entry.version.clone(),
                after_entry.options.clone(),
                String::new(),
                change,
            ));
        }
        for key in &all_keys {
            let old = before_entry.and_then(|entry| entry.platforms.get(key));
            let new = after_entry.platforms.get(key);
            let change = match (before_entry, old, new) {
                (_, None, None) => continue,
                (None, _, Some(_)) => replaced(),
                (_, Some(_), None) => EntryChange::Removed,
                (_, None, Some(_)) => EntryChange::NewPlatform,
                (_, Some(old), Some(new)) if same_entry(old, new) => EntryChange::Unchanged,
                (_, Some(old), Some(new)) => EntryChange::Updated(changed_fields(old, new)),
            };
            if change == EntryChange::Unchanged && !keys.contains(key) {
                continue;
            }
            changes.push((
                after_entry.version.clone(),
                after_entry.options.clone(),
                key.clone(),
                change,
            ));
        }
    }
    // Entries the run drops, other than stale versions the prune message names.
    for (i, before_entry) in before_entries.iter().enumerate() {
        if stale.contains(&before_entry.version)
            || after_entries.iter().any(|entry| same(entry, before_entry))
        {
            continue;
        }
        // An entry without platforms has no platform line to be removed on.
        // Each `options changed` line accounts for one such entry of its
        // version; any other is removed.
        let options_changed = || {
            let gave_way = |old: &&&LockfileTool| {
                old.version == before_entry.version
                    && old.platforms.is_empty()
                    && !after_entries.iter().any(|entry| same(old, entry))
            };
            let changed = |entry: &&&LockfileTool| {
                entry.version == before_entry.version
                    && entry.platforms.is_empty()
                    && !before_entries.iter().any(|old| same(old, entry))
            };
            before_entries[..i].iter().filter(gave_way).count()
                < after_entries.iter().filter(changed).count()
        };
        if before_entry.platforms.is_empty() && !options_changed() {
            changes.push((
                before_entry.version.clone(),
                before_entry.options.clone(),
                String::new(),
                EntryChange::Removed,
            ));
        }
        for key in all_keys
            .iter()
            .filter(|key| before_entry.platforms.contains_key(*key))
        {
            changes.push((
                before_entry.version.clone(),
                before_entry.options.clone(),
                key.clone(),
                EntryChange::Removed,
            ));
        }
    }
    changes
}

/// Whether `old` and `new` would be written the same. Unlike
/// `ProvenanceType`'s equality, this compares the SLSA provenance URL too.
fn same_entry(old: &PlatformInfo, new: &PlatformInfo) -> bool {
    old.same_persisted_data(new) && slsa_url(old) == slsa_url(new)
}

fn slsa_url(info: &PlatformInfo) -> Option<&str> {
    match &info.provenance {
        Some(ProvenanceType::Slsa { url }) => url.as_deref(),
        _ => None,
    }
}

/// How `info`'s provenance is written: its type, and the URL for SLSA.
fn provenance(info: &PlatformInfo) -> Option<String> {
    info.provenance
        .as_ref()
        .map(|provenance| match slsa_url(info) {
            Some(url) => format!("{provenance} {url}"),
            None => provenance.to_string(),
        })
}

/// Describe how `new` differs from `old`, field by field.
fn changed_fields(old: &PlatformInfo, new: &PlatformInfo) -> Vec<String> {
    fn field(fields: &mut Vec<String>, name: &str, old: Option<String>, new: Option<String>) {
        match (old, new) {
            (None, Some(_)) => fields.push(format!("{name} filled")),
            (Some(_), None) => fields.push(format!("{name} removed")),
            (Some(old), Some(new)) if old != new => fields.push(format!("{name} changed")),
            _ => {}
        }
    }
    let mut fields = Vec::new();
    field(
        &mut fields,
        "checksum",
        old.checksum.clone(),
        new.checksum.clone(),
    );
    field(&mut fields, "url", old.url.clone(), new.url.clone());
    field(&mut fields, "provenance", provenance(old), provenance(new));
    let artifacts = |info: &PlatformInfo| {
        info.additional_artifacts
            .iter()
            .map(|artifact| (artifact.url.clone(), artifact.checksum.clone()))
            .collect::<Vec<_>>()
    };
    if artifacts(old) != artifacts(new) {
        fields.push("additional artifacts changed".to_string());
    }
    if fields.is_empty() {
        fields.push("metadata changed".to_string());
    }
    fields
}

pub(super) fn show(lines: &[EntryLine]) -> jdx_err::Result<()> {
    let changed = lines.iter().filter(|line| line.change.changes()).count();
    if changed == 0 {
        miseprintln!("{} Dry run - already up to date:", style("→").yellow());
    } else {
        miseprintln!("{} Dry run - would update:", style("→").yellow());
    }
    for line in lines {
        let icon = match &line.change {
            EntryChange::NewEntry
            | EntryChange::VersionChange { .. }
            | EntryChange::NewPlatform => style("+").green(),
            EntryChange::OptionsChange | EntryChange::Updated(_) => style("~").yellow(),
            EntryChange::Removed => style("-").red(),
            EntryChange::Unchanged | EntryChange::Unresolved => style("=").dim(),
        };
        let platform = if line.platform.is_empty() {
            String::new()
        } else {
            format!(" for {}", style(&line.platform).blue())
        };
        miseprintln!(
            "  {icon} {}@{}{platform} ({})",
            style(redact_output(&line.short)).bold(),
            line.version,
            line.change
        );
    }
    let kind = if lines.iter().any(|line| line.platform.is_empty()) {
        "entries"
    } else {
        "platform entries"
    };
    miseprintln!(
        "{} {changed} of {} {kind} would change",
        style("→").yellow(),
        lines.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(url: Option<&str>, checksum: Option<&str>) -> PlatformInfo {
        PlatformInfo {
            url: url.map(str::to_string),
            checksum: checksum.map(str::to_string),
            ..Default::default()
        }
    }

    /// `(version, options, platform, entry)`; no entry stores the version alone.
    type Entry<'a> = (
        &'a str,
        &'a [(&'a str, &'a str)],
        &'a str,
        Option<PlatformInfo>,
    );

    fn lockfile(entries: &[Entry<'_>]) -> Lockfile {
        let mut lockfile = Lockfile::default();
        for (version, options, platform, info) in entries {
            let options: BTreeMap<String, String> = options
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            lockfile.set_platform_info(
                "tool",
                version,
                Some("aqua:example/tool"),
                &options,
                platform,
                info.clone().unwrap_or_default(),
            );
        }
        lockfile
    }

    fn linux(version: &str, info: PlatformInfo) -> Lockfile {
        lockfile(&[(version, &[], "linux-x64", Some(info))])
    }

    fn changes(
        before: &Lockfile,
        after: &Lockfile,
        locked_here: &[&str],
        keys: &[&str],
        stale: &[&str],
    ) -> Vec<(String, String, EntryChange)> {
        let keys: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
        let stale: Vec<String> = stale.iter().map(|v| v.to_string()).collect();
        tool_changes(before, after, "tool", locked_here, &keys, &stale)
            .into_iter()
            .map(|(version, _, platform, change)| (version, platform, change))
            .collect()
    }

    fn change(before: &Lockfile, after: &Lockfile, version: &str) -> Vec<EntryChange> {
        changes(before, after, &[version], &["linux-x64"], &[])
            .into_iter()
            .map(|(_, _, change)| change)
            .collect()
    }

    fn flavor(name: &str) -> BTreeMap<String, String> {
        BTreeMap::from([("flavor".to_string(), name.to_string())])
    }

    fn line(version: &str, platform: &str, change: EntryChange) -> (String, String, EntryChange) {
        (version.to_string(), platform.to_string(), change)
    }

    #[test]
    fn a_tool_missing_from_the_lockfile_is_a_new_entry() {
        let before = Lockfile::default();
        let after = linux("1.0.0", info(Some("u"), Some("c")));
        assert_eq!(change(&before, &after, "1.0.0"), [EntryChange::NewEntry]);
    }

    #[test]
    fn a_replaced_version_is_a_version_change() {
        let before = linux("1.0.0", info(Some("u"), Some("c")));
        let after = linux("1.1.0", info(Some("v"), Some("d")));
        assert_eq!(
            changes(&before, &after, &["1.1.0"], &["linux-x64"], &["1.0.0"]),
            [line(
                "1.1.0",
                "linux-x64",
                EntryChange::VersionChange {
                    from: vec!["1.0.0".into()]
                }
            )]
        );
    }

    #[test]
    fn a_filled_checksum_is_reported() {
        let before = linux("1.0.0", info(Some("u"), None));
        let after = linux("1.0.0", info(Some("u"), Some("c")));
        assert_eq!(
            change(&before, &after, "1.0.0"),
            [EntryChange::Updated(vec!["checksum filled".into()])]
        );
    }

    #[test]
    fn a_version_only_entry_gains_a_platform() {
        let before = linux("1.0.0", PlatformInfo::default());
        let after = linux("1.0.0", info(Some("u"), Some("c")));
        assert_eq!(change(&before, &after, "1.0.0"), [EntryChange::NewPlatform]);
    }

    #[test]
    fn a_complete_entry_is_unchanged() {
        let before = linux("1.0.0", info(Some("u"), Some("c")));
        let after = before.clone();
        assert_eq!(change(&before, &after, "1.0.0"), [EntryChange::Unchanged]);
    }

    #[test]
    fn each_option_variant_is_reported_once() {
        let before = Lockfile::default();
        let after = lockfile(&[
            (
                "1.0.0",
                &[("flavor", "a")],
                "linux-x64",
                Some(info(Some("a"), Some("c"))),
            ),
            (
                "1.0.0",
                &[("flavor", "b")],
                "linux-x64",
                Some(info(Some("b"), Some("d"))),
            ),
        ]);
        assert_eq!(
            changes(&before, &after, &["1.0.0", "1.0.0"], &["linux-x64"], &[]),
            [
                line("1.0.0", "linux-x64", EntryChange::NewEntry),
                line("1.0.0", "linux-x64", EntryChange::NewEntry),
            ]
        );
    }

    #[test]
    fn a_new_entry_counts_only_the_platforms_it_resolved() {
        let before = Lockfile::default();
        let after = linux("1.0.0", info(Some("u"), Some("c")));
        assert_eq!(
            changes(
                &before,
                &after,
                &["1.0.0"],
                &["linux-x64", "macos-arm64"],
                &[]
            ),
            [line("1.0.0", "linux-x64", EntryChange::NewEntry)]
        );
    }

    #[test]
    fn a_dropped_platform_is_removed() {
        let before = lockfile(&[
            ("1.0.0", &[], "linux-x64", Some(info(Some("u"), Some("c")))),
            (
                "1.0.0",
                &[],
                "macos-arm64",
                Some(info(Some("v"), Some("d"))),
            ),
        ]);
        let after = lockfile(&[(
            "1.0.0",
            &[],
            "macos-arm64",
            Some(info(Some("v"), Some("d"))),
        )]);
        assert_eq!(
            changes(
                &before,
                &after,
                &["1.0.0"],
                &["linux-x64", "macos-arm64"],
                &[]
            ),
            [
                line("1.0.0", "linux-x64", EntryChange::Removed),
                line("1.0.0", "macos-arm64", EntryChange::Unchanged),
            ]
        );
    }

    #[test]
    fn a_dropped_entry_is_removed_unless_the_prune_message_names_it() {
        let before = linux("1.0.0", info(Some("u"), Some("c")));
        let after = Lockfile::default();
        assert_eq!(
            changes(&before, &after, &["1.0.0"], &["linux-x64"], &[]),
            [line("1.0.0", "linux-x64", EntryChange::Removed)]
        );
        assert_eq!(
            changes(&before, &after, &["1.1.0"], &["linux-x64"], &["1.0.0"]),
            []
        );
    }

    #[test]
    fn a_stale_version_left_in_the_resolved_copy_is_not_reported() {
        let both = lockfile(&[
            ("1.0.0", &[], "linux-x64", Some(info(Some("u"), Some("c")))),
            ("1.1.0", &[], "linux-x64", Some(info(Some("v"), Some("d")))),
        ]);
        assert_eq!(
            changes(&both, &both, &["1.1.0"], &["linux-x64"], &["1.0.0"]),
            [line("1.1.0", "linux-x64", EntryChange::Unchanged)]
        );
    }

    #[test]
    fn an_untargeted_platform_is_reported_only_when_it_changes() {
        let before = lockfile(&[
            ("1.0.0", &[], "linux-x64", Some(info(Some("u"), Some("c")))),
            (
                "1.0.0",
                &[],
                "macos-arm64",
                Some(info(Some("v"), Some("d"))),
            ),
        ]);
        // Kept as it was: only the targeted platform is listed.
        assert_eq!(
            changes(&before, &before, &["1.0.0"], &["linux-x64"], &[]),
            [line("1.0.0", "linux-x64", EntryChange::Unchanged)]
        );
        // Dropped by generation: the stored platform is reported as removed.
        let after = linux("1.0.0", info(Some("u"), Some("c")));
        assert_eq!(
            changes(&before, &after, &["1.0.0"], &["linux-x64"], &[]),
            [
                line("1.0.0", "linux-x64", EntryChange::Unchanged),
                line("1.0.0", "macos-arm64", EntryChange::Removed),
            ]
        );
    }

    #[test]
    fn each_unresolved_option_variant_is_reported() {
        let mut changes = vec![(
            "1.0.0".to_string(),
            flavor("a"),
            "linux-x64".to_string(),
            EntryChange::NewEntry,
        )];
        add_unresolved(
            &mut changes,
            [
                (
                    "1.0.0".to_string(),
                    Some(flavor("a")),
                    "linux-x64".to_string(),
                ),
                (
                    "1.0.0".to_string(),
                    Some(flavor("b")),
                    "linux-x64".to_string(),
                ),
            ],
        );
        let reported: Vec<_> = changes
            .iter()
            .map(|(_, options, _, change)| (options["flavor"].as_str(), change.clone()))
            .collect();
        assert_eq!(
            reported,
            [("a", EntryChange::NewEntry), ("b", EntryChange::Unresolved)]
        );
    }

    #[test]
    fn two_requests_sharing_a_version_get_one_line_each() {
        let attempted = || {
            vec![
                (
                    "1.0.0".to_string(),
                    Some(flavor("a")),
                    "linux-x64".to_string(),
                ),
                (
                    "1.0.0".to_string(),
                    Some(flavor("b")),
                    "linux-x64".to_string(),
                ),
            ]
        };
        let keys = ["linux-x64".to_string()];
        let reported = |after: &Lockfile| -> Vec<(String, EntryChange)> {
            short_changes(
                &Lockfile::default(),
                after,
                "tool",
                &["1.0.0", "1.0.0"],
                &keys,
                &[],
                attempted(),
            )
            .into_iter()
            .map(|(_, options, _, change)| (options["flavor"].clone(), change))
            .collect()
        };
        let a: Entry<'_> = (
            "1.0.0",
            &[("flavor", "a")],
            "linux-x64",
            Some(info(Some("a"), Some("c"))),
        );
        let b: Entry<'_> = (
            "1.0.0",
            &[("flavor", "b")],
            "linux-x64",
            Some(info(Some("b"), Some("d"))),
        );
        let both = lockfile(&[a.clone(), b]);
        assert_eq!(
            reported(&both),
            [
                ("a".to_string(), EntryChange::NewEntry),
                ("b".to_string(), EntryChange::NewEntry),
            ]
        );
        let only_a = lockfile(&[a]);
        assert_eq!(
            reported(&only_a),
            [
                ("a".to_string(), EntryChange::NewEntry),
                ("b".to_string(), EntryChange::Unresolved),
            ]
        );
    }

    #[test]
    fn an_attempt_with_unknown_options_is_covered_by_its_version() {
        let mut changes = vec![(
            "1.0.0".to_string(),
            flavor("a"),
            "linux-x64".to_string(),
            EntryChange::Unchanged,
        )];
        add_unresolved(
            &mut changes,
            [("1.0.0".to_string(), None, "linux-x64".to_string())],
        );
        assert_eq!(changes.len(), 1);
        add_unresolved(
            &mut changes,
            [("1.0.0".to_string(), None, "macos-arm64".to_string())],
        );
        assert_eq!(changes[1].3, EntryChange::Unresolved);
    }

    #[test]
    fn an_entry_without_platforms_reports_its_own_change() {
        let version_only = |version: &str, options: &str| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mise.lock");
            let toml = format!("[[tools.tool]]\nversion = \"{version}\"\n{options}");
            std::fs::write(&path, toml).unwrap();
            Lockfile::read(&path).unwrap()
        };
        let flavored = "[tools.tool.options]\nflavor = \"a\"\n";
        let before = version_only("1.0.0", "");
        assert_eq!(
            change(&before, &version_only("1.0.0", flavored), "1.0.0"),
            [EntryChange::OptionsChange]
        );
        // A stale version is left to the prune message; any other is removed.
        let after = version_only("1.1.0", "");
        let replaced = EntryChange::VersionChange {
            from: vec!["1.0.0".into()],
        };
        assert_eq!(
            changes(&before, &after, &["1.1.0"], &["linux-x64"], &["1.0.0"]),
            [line("1.1.0", "", replaced.clone())]
        );
        assert_eq!(
            changes(&before, &after, &["1.1.0"], &["linux-x64"], &[]),
            [
                line("1.1.0", "", replaced),
                line("1.0.0", "", EntryChange::Removed),
            ]
        );
        assert_eq!(
            change(&before, &Lockfile::default(), "1.0.0"),
            [EntryChange::Removed]
        );
        // A new entry with platforms is not reported as `options changed`.
        let with_platform = lockfile(&[(
            "1.0.0",
            &[("flavor", "a")],
            "linux-x64",
            Some(info(Some("u"), Some("c"))),
        )]);
        assert_eq!(
            change(&before, &with_platform, "1.0.0"),
            [EntryChange::NewEntry, EntryChange::Removed]
        );
        // A repeated row is the same entry, not a second one to account for.
        let row = "[[tools.tool]]\nversion = \"1.0.0\"\n";
        let repeated = version_only("1.0.0", row);
        assert_eq!(
            change(&repeated, &version_only("1.0.0", flavored), "1.0.0"),
            [EntryChange::OptionsChange]
        );
        // One `options changed` line accounts for only one of two entries.
        let two = version_only(
            "1.0.0",
            "[[tools.tool]]\nversion = \"1.0.0\"\n[tools.tool.options]\nflavor = \"b\"\n",
        );
        assert_eq!(
            change(&two, &version_only("1.0.0", flavored), "1.0.0"),
            [EntryChange::OptionsChange, EntryChange::Removed]
        );
        assert_eq!(change(&before, &before, "1.0.0"), []);
    }

    #[test]
    fn a_changed_slsa_url_is_reported() {
        let slsa = |url: &str| PlatformInfo {
            provenance: Some(ProvenanceType::Slsa {
                url: Some(url.to_string()),
            }),
            ..info(Some("u"), Some("c"))
        };
        let before = linux("1.0.0", slsa("https://example.com/a.intoto.jsonl"));
        let after = linux("1.0.0", slsa("https://example.com/b.intoto.jsonl"));
        assert_eq!(
            change(&before, &after, "1.0.0"),
            [EntryChange::Updated(vec!["provenance changed".into()])]
        );
    }
}
