//! Sub-UID and sub-GID ranges, the `subuids` and `subgids` of a
//! `[bootstrap.users]` entry. `/etc/subuid` and `/etc/subgid` list the ranges
//! each user may map into a user namespace with `newuidmap` and `newgidmap`,
//! as rootless Podman does. mise reads the files to plan and changes them only
//! through `usermod`, which locks them and rewrites them atomically.

use std::fmt;
use std::io::ErrorKind;
use std::path::Path;

use jdx_err::{Result, WrapErr, bail};
use serde::{Deserialize, Serialize};

pub use mise_config::accounts::SubordinateIdRange;

/// The highest ID a range may reach: `(uid_t)-1` means "no ID".
const MAX_ID: u64 = u32::MAX as u64 - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Uid,
    Gid,
}

impl Kind {
    pub fn path(self) -> &'static Path {
        Path::new(match self {
            Self::Uid => "/etc/subuid",
            Self::Gid => "/etc/subgid",
        })
    }

    /// The `[bootstrap.users]` key that declares this kind of range.
    pub fn key(self) -> &'static str {
        match self {
            Self::Uid => "subuids",
            Self::Gid => "subgids",
        }
    }

    /// The login.defs key for the size of the range `useradd` gives a new
    /// user, which `useradd -K KEY=0` turns off.
    pub fn useradd_count_key(self) -> &'static str {
        match self {
            Self::Uid => "SUB_UID_COUNT",
            Self::Gid => "SUB_GID_COUNT",
        }
    }

    /// The login.defs keys for the first and last ID of default ranges.
    fn login_defs_bounds(self) -> (&'static str, &'static str) {
        match self {
            Self::Uid => ("SUB_UID_MIN", "SUB_UID_MAX"),
            Self::Gid => ("SUB_GID_MIN", "SUB_GID_MAX"),
        }
    }

    fn del_flag(self) -> &'static str {
        match self {
            Self::Uid => "--del-subuids",
            Self::Gid => "--del-subgids",
        }
    }

    fn add_flag(self) -> &'static str {
        match self {
            Self::Uid => "--add-subuids",
            Self::Gid => "--add-subgids",
        }
    }
}

/// A range as the files store it. Wider than the config's `u32`s, since other
/// tools may have written any number there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdRange {
    pub start: u64,
    /// Never 0: `parse` skips empty ranges and `validate` refuses them.
    pub count: u64,
}

impl IdRange {
    pub fn last(self) -> u64 {
        self.start + self.count - 1
    }

    pub fn overlaps(self, other: IdRange) -> bool {
        self.start <= other.last() && other.start <= self.last()
    }
}

impl fmt::Display for IdRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.start, self.last())
    }
}

/// Check a declared range and widen it to the files' type.
pub fn validate(user: &str, kind: Kind, range: SubordinateIdRange) -> Result<IdRange> {
    if range.count == 0 {
        bail!(
            "bootstrap user '{user}' {} count must be at least 1",
            kind.key()
        );
    }
    let range = IdRange {
        start: range.start.into(),
        count: range.count.into(),
    };
    if range.last() > MAX_ID {
        bail!(
            "bootstrap user '{user}' {} range {range} ends past {MAX_ID}",
            kind.key()
        );
    }
    Ok(range)
}

/// One line of `/etc/subuid` or `/etc/subgid`: a user name or numeric UID,
/// then the range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub owner: String,
    pub range: IdRange,
}

/// Parse the file's `owner:start:count` lines. Like shadow-utils, skip blank
/// lines, comments, and lines it cannot read; also skip empty ranges, which
/// grant nothing.
pub fn parse(contents: &str) -> Vec<Entry> {
    contents
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let mut fields = line.split(':');
            let owner = fields.next()?;
            let start = fields.next()?.trim().parse::<u64>().ok()?;
            let count = fields.next()?.trim().parse::<u64>().ok()?;
            if fields.next().is_some() || owner.is_empty() || count == 0 {
                return None;
            }
            start.checked_add(count - 1)?;
            Some(Entry {
                owner: owner.to_string(),
                range: IdRange { start, count },
            })
        })
        .collect()
}

/// The entries of `kind`'s file; none when it does not exist.
pub fn read(kind: Kind) -> Result<Vec<Entry>> {
    match std::fs::read_to_string(kind.path()) {
        Ok(contents) => Ok(parse(&contents)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(vec![]),
        Err(error) => {
            Err(error).wrap_err_with(|| format!("failed to read {}", kind.path().display()))
        }
    }
}

/// What a file holds for one user, measured against the range declared for it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inspection {
    /// The user's ranges, in file order: lines that name the user or one of
    /// its UIDs.
    pub own: Vec<IdRange>,
    /// The lines among those that name a UID rather than the user. newuidmap
    /// honors them, but `usermod` edits only lines that name the user.
    pub numeric: Vec<Entry>,
    /// Every line of another owner whose range overlaps the declared one.
    pub conflicts: Vec<Entry>,
    /// Whether this run frees every one of `conflicts` before this user's
    /// step, by removing their owners or moving them to other ranges.
    /// Planning sets it; the file cannot tell.
    pub conflicts_released: bool,
}

impl Inspection {
    /// `uids` are the numbers whose lines count as the user's: its current
    /// UID and the one it declares, which can differ before a renumbering or
    /// for a user still to be created.
    pub fn new(entries: &[Entry], user: &str, uids: &[u32], desired: IdRange) -> Self {
        let uids = uids.iter().map(u32::to_string).collect::<Vec<_>>();
        let is_numeric = |entry: &Entry| uids.contains(&entry.owner);
        let is_own = |entry: &Entry| entry.owner == user || is_numeric(entry);
        Self {
            own: entries
                .iter()
                .filter(|entry| is_own(entry))
                .map(|entry| entry.range)
                .collect(),
            numeric: entries
                .iter()
                .filter(|entry| is_numeric(entry))
                .cloned()
                .collect(),
            conflicts: entries
                .iter()
                .filter(|entry| !is_own(entry) && entry.range.overlaps(desired))
                .cloned()
                .collect(),
            conflicts_released: false,
        }
    }

    /// Whether the declared range is the user's only one. A second range is
    /// drift too: the kernel refuses a namespace ID map that spans two
    /// ranges, so a user with several cannot use them as one.
    pub fn converged(&self, desired: IdRange) -> bool {
        self.own == [desired]
    }

    /// The user's ranges for a plan, such as `100000-165535`.
    pub fn describe(&self) -> String {
        if self.own.is_empty() {
            return "none".to_string();
        }
        self.own
            .iter()
            .map(IdRange::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// A user's declared range of one kind and what its file holds now.
#[derive(Clone, Debug)]
pub struct Declared {
    pub kind: Kind,
    pub desired: IdRange,
    pub inspection: Inspection,
}

impl Declared {
    pub fn converged(&self) -> bool {
        self.inspection.converged(self.desired)
    }

    /// Why mise must not apply this range, for a plan's `current`: another
    /// owner's line overlaps it, or a line that names one of the user's UIDs
    /// by number would have to go, which `usermod` cannot do. `renumbering`
    /// says the user's UID is about to change, which would orphan such a
    /// line even when the range is right.
    pub fn blocker(&self, renumbering: bool) -> Option<String> {
        let path = self.kind.path().display();
        if let Some(entry) = self.inspection.conflicts.first()
            && !self.inspection.conflicts_released
        {
            return Some(format!(
                "{} {} overlaps {}'s range {} in {path}",
                self.kind.key(),
                self.desired,
                describe_owner(&entry.owner),
                entry.range,
            ));
        }
        let entry = self.inspection.numeric.first()?;
        if self.converged() && !renumbering {
            return None;
        }
        Some(format!(
            "{path} lists range {} for UID {} by number, which usermod cannot remove; delete that line by hand",
            entry.range, entry.owner
        ))
    }
}

impl Declared {
    /// For a plan: the range this user takes over from an owner that this
    /// run removes or moves first.
    pub fn handover(&self) -> Option<String> {
        if self.inspection.conflicts.is_empty() || !self.inspection.conflicts_released {
            return None;
        }
        let ranges = self
            .inspection
            .conflicts
            .iter()
            .map(|entry| format!("{}'s range {}", entry.owner, entry.range))
            .collect::<Vec<_>>()
            .join(" and ");
        Some(format!(
            "{} {} takes over {ranges} in {}, which this run releases first",
            self.kind.key(),
            self.desired,
            self.kind.path().display()
        ))
    }
}

fn describe_owner(owner: &str) -> String {
    if owner.parse::<u32>().is_ok() {
        format!("UID {owner}")
    } else {
        owner.to_string()
    }
}

/// The `usermod` arguments that leave `desired` as the user's only range of
/// each kind: one call that deletes the user's other ranges, then one that
/// adds the declared ones. Two calls, so deleting never undoes the add.
///
/// A declared range the user already has stays in place while the others go,
/// so its containers keep working throughout. When another of the user's
/// ranges overlaps it, deleting that one would cut into the declared range
/// too, so every range goes and the declared one is added back.
pub fn usermod_calls(user: &str, changes: &[(Kind, &Inspection, IdRange)]) -> Vec<Vec<String>> {
    let mut delete = vec![];
    let mut add = vec![];
    for (kind, inspection, desired) in changes {
        if inspection.converged(*desired) {
            continue;
        }
        let keep = inspection
            .own
            .iter()
            .filter(|range| *range == desired)
            .count()
            == 1
            && inspection
                .own
                .iter()
                .all(|range| range == desired || !range.overlaps(*desired));
        for range in &inspection.own {
            if !(keep && range == desired) {
                delete.extend([kind.del_flag().to_string(), range.to_string()]);
            }
        }
        if !keep {
            add.extend([kind.add_flag().to_string(), desired.to_string()]);
        }
    }
    [delete, add]
        .into_iter()
        .filter(|args| !args.is_empty())
        .map(|mut args| {
            args.push(user.to_string());
            args
        })
        .collect()
}

/// Run as root by the account helper: make `desired` each kind's only range
/// for `user`. It reads the files again rather than trusting the plan, since
/// `useradd` may just have given a new user a default range, and refuses a
/// range that another owner holds now.
pub fn apply(
    user: &str,
    planned_uid: Option<u32>,
    desired: &[(Kind, IdRange)],
    run_usermod: &dyn Fn(&[String]) -> Result<()>,
) -> Result<()> {
    if desired.is_empty() {
        return Ok(());
    }
    let uid = mise_util::unix_accounts::user_by_name(user)?
        .map(|user| user.uid.as_raw())
        .ok_or_else(|| jdx_err::err!("user {user} does not exist"))?;
    // The account may have been removed and created again since the plan
    // looked at it; its ranges are not the ones the plan was about.
    if let Some(planned) = planned_uid
        && planned != uid
    {
        bail!(
            "refusing to change user {user}'s sub-IDs: it has UID {uid}, not {planned} as planned; run `mise bootstrap` again"
        );
    }
    let mut inspections = vec![];
    for (kind, range) in desired {
        // usermod refuses -v and -V when the file is missing.
        create_if_missing(kind.path())?;
        let inspection = Inspection::new(&read(*kind)?, user, &[uid], *range);
        let declared = Declared {
            kind: *kind,
            desired: *range,
            inspection,
        };
        if let Some(blocker) = declared.blocker(false) {
            bail!("refusing to change user {user}'s sub-IDs: {blocker}");
        }
        // A free range can still be in use: a container of its former owner
        // keeps the mapping it started with.
        if let Some(ProcessUse { pid, id, .. }) =
            process_using(*kind, *range, &declared.inspection.own)?
        {
            bail!(
                "refusing to give user {user} {} {range}: process {pid} uses {} {id}, which is in that range; stop it first",
                kind.key(),
                match kind {
                    Kind::Uid => "UID",
                    Kind::Gid => "GID",
                }
            );
        }
        inspections.push(declared);
    }
    let changes = inspections
        .iter()
        .map(|declared| (declared.kind, &declared.inspection, declared.desired))
        .collect::<Vec<_>>();
    // Warn as soon as the first call has changed an existing range, rather
    // than after the whole plan, so nothing that fails later can swallow it:
    // the next run sees the user's old range gone and has nothing to say.
    let replaces = inspections
        .iter()
        .any(|declared| !declared.converged() && !declared.inspection.own.is_empty());
    let mut warned = false;
    for args in usermod_calls(user, &changes) {
        run_usermod(&args)?;
        if replaces && !warned {
            warned = true;
            warn!(
                "user {user}'s sub-UIDs or sub-GIDs changed; rootless container storage made under the old ranges needs `podman system migrate` as {user}, and images or containers may need `podman system reset`"
            );
        }
    }
    for (kind, range) in desired {
        let declared = Declared {
            kind: *kind,
            desired: *range,
            inspection: Inspection::new(&read(*kind)?, user, &[uid], *range),
        };
        if !declared.converged() {
            bail!(
                "{} lists {} for user {user} after usermod, not only {range}",
                kind.path().display(),
                declared.inspection.describe()
            );
        }
        if let Some(blocker) = declared.blocker(false) {
            bail!("after usermod, user {user}'s {blocker}");
        }
    }
    Ok(())
}

/// A running process that uses an ID of `kind` in `range` but outside `own`,
/// the ranges the user already has, as `(pid, id)`. A process uses an ID that
/// it runs with, that is one of its supplementary groups, or that its user
/// namespace maps, as the pause process of rootless Podman keeps doing while
/// itself running as its owner. Run as root, which sees every process and its
/// IDs as the host knows them.
fn process_using(kind: Kind, range: IdRange, own: &[IdRange]) -> Result<Option<ProcessUse>> {
    let entries = match std::fs::read_dir("/proc") {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).wrap_err("reading /proc"),
    };
    let host_namespace = std::fs::read_link("/proc/self/ns/user").ok();
    for entry in entries {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        // A process can exit between the listing and the reads.
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let mut used = status_ids(kind, &status)
            .into_iter()
            .map(|id| IdRange {
                start: id,
                count: 1,
            })
            .collect::<Vec<_>>();
        // The host namespace maps every ID to itself.
        let namespace = std::fs::read_link(entry.path().join("ns/user")).ok();
        if namespace.is_some() && namespace != host_namespace {
            let map = match kind {
                Kind::Uid => "uid_map",
                Kind::Gid => "gid_map",
            };
            if let Ok(map) = std::fs::read_to_string(entry.path().join(map)) {
                used.extend(mapped_ranges(&map));
            }
        }
        if let Some(process_use) = used
            .into_iter()
            .find_map(|used| first_unowned(used, range, own).map(|id| ProcessUse { pid, id, used }))
        {
            return Ok(Some(process_use));
        }
    }
    Ok(None)
}

/// A process that uses an ID: its pid, the first such ID in the range asked
/// about, and the whole run of IDs it uses there (one ID, or a namespace map
/// line).
struct ProcessUse {
    pid: u32,
    id: u64,
    used: IdRange,
}

/// The IDs of `kind` that `/proc/PID/status` lists: real, effective, saved,
/// and filesystem, and for GIDs the supplementary groups too.
fn status_ids(kind: Kind, status: &str) -> Vec<u64> {
    let keys: &[&str] = match kind {
        Kind::Uid => &["Uid:"],
        Kind::Gid => &["Gid:", "Groups:"],
    };
    status
        .lines()
        .filter_map(|line| keys.iter().find_map(|key| line.strip_prefix(key)))
        .flat_map(|ids| ids.split_whitespace().filter_map(|id| id.parse().ok()))
        .collect()
}

/// The host ranges in the text of `/proc/PID/uid_map` or `gid_map`: each line
/// is the first ID inside the namespace, the first outside it, and a count.
fn mapped_ranges(map: &str) -> Vec<IdRange> {
    map.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().skip(1);
            let start = fields.next()?.parse().ok()?;
            let count = fields.next()?.parse().ok()?;
            (count > 0).then_some(IdRange { start, count })
        })
        .collect()
}

/// The first ID of `used` that is in `range` and in none of `own`.
fn first_unowned(used: IdRange, range: IdRange, own: &[IdRange]) -> Option<u64> {
    if !used.overlaps(range) {
        return None;
    }
    let (start, last) = (used.start.max(range.start), used.last().min(range.last()));
    // The first free ID is the start or right after one of the own ranges.
    std::iter::once(start)
        .chain(own.iter().filter_map(|own| own.last().checked_add(1)))
        .filter(|id| (start..=last).contains(id))
        .find(|id| {
            !own.iter().any(|own| {
                own.overlaps(IdRange {
                    start: *id,
                    count: 1,
                })
            })
        })
}

/// A number that `/etc/login.defs` sets for `key`, or `default`. The last
/// setting wins, as in shadow-utils.
fn login_defs_value(login_defs: &str, key: &str, default: u64) -> u64 {
    login_defs
        .lines()
        .rev()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            // shadow-utils drops double quotes around a value.
            (fields.next()? == key).then(|| parse_c_number(fields.next()?.trim_matches('"')))?
        })
        .unwrap_or(default)
}

/// A number written as `strtol` with base 0 reads it, as shadow-utils reads
/// login.defs: `0x` for hexadecimal, a leading `0` for octal.
fn parse_c_number(value: &str) -> Option<u64> {
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).ok()
    } else if value.len() > 1
        && let Some(octal) = value.strip_prefix('0')
    {
        u64::from_str_radix(octal, 8).ok()
    } else {
        value.parse().ok()
    }
}

/// Whether `useradd` gives a user with `uid` default ranges at all: only
/// when it is between `UID_MIN` and `UID_MAX`, as for a user that is not a
/// system user and has no UID outside the usual range.
pub fn uid_gets_defaults(uid: u32, login_defs: &str) -> bool {
    let uid = u64::from(uid);
    (login_defs_value(login_defs, "UID_MIN", 1000)..=login_defs_value(login_defs, "UID_MAX", 60000))
        .contains(&uid)
}

/// `useradd`'s defaults for new ranges: the first and last ID it may hand
/// out and how many IDs each new user gets, from `/etc/login.defs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Defaults {
    pub min: u64,
    pub max: u64,
    pub count: u64,
}

impl Defaults {
    pub fn parse(kind: Kind, login_defs: &str) -> Self {
        let (min_key, max_key) = kind.login_defs_bounds();
        let value = |key: &str, default: u64| login_defs_value(login_defs, key, default);
        Self {
            min: value(min_key, 100000),
            max: value(max_key, 600100000),
            count: value(kind.useradd_count_key(), 65536),
        }
    }

    /// The first range of `count` IDs between `min` and `max` that neither a
    /// line of the file, one of `entries`, nor one of `reserved` holds, found
    /// as `useradd` finds a new user's range.
    pub fn free_range(self, entries: &[Entry], reserved: &[IdRange]) -> Option<IdRange> {
        if self.count == 0 {
            return None;
        }
        let mut ranges = entries
            .iter()
            .map(|entry| entry.range)
            .chain(reserved.iter().copied())
            .collect::<Vec<_>>();
        ranges.sort_by_key(|range| range.start);
        let mut start = self.min;
        for range in ranges {
            if range.last() < start {
                continue;
            }
            if range.start >= start.checked_add(self.count)? {
                break;
            }
            start = range.last().checked_add(1)?;
        }
        let range = IdRange {
            start,
            count: self.count,
        };
        (range.last() <= self.max).then_some(range)
    }
}

/// Run as root after every other account change in a plan that declares
/// sub-IDs, even when one of them failed: give a user this plan's `useradd`
/// created the default range `useradd` would have given it for each kind in
/// `kinds`. mise turned those defaults off for the `useradd` itself, so they
/// could not take a range that another user in the plan declares, and it
/// keeps them off every range in `reserved` too, which a failed run may not
/// have written yet. Like `useradd`, it skips a kind whose file is missing or
/// whose login.defs count is 0.
pub fn apply_defaults(
    user: &str,
    kinds: &[Kind],
    reserved: &[(Kind, IdRange)],
    run_usermod: &dyn Fn(&[String]) -> Result<()>,
) -> Result<()> {
    let login_defs = std::fs::read_to_string("/etc/login.defs").unwrap_or_default();
    // Only a `useradd` that wrote the account queues this step, so a missing
    // account is an error rather than nothing to do.
    let Some(account) = mise_util::unix_accounts::user_by_name(user)? else {
        bail!("user {user} does not exist after useradd created it");
    };
    if !uid_gets_defaults(account.uid.as_raw(), &login_defs) {
        return Ok(());
    }
    let mut args = vec![];
    for kind in kinds {
        if !kind.path().exists() {
            continue;
        }
        let defaults = Defaults::parse(*kind, &login_defs);
        if defaults.count == 0 {
            continue;
        }
        let entries = read(*kind)?;
        if entries.iter().any(|entry| entry.owner == user) {
            continue;
        }
        let mut reserved = reserved
            .iter()
            .filter(|(reserved, _)| reserved == kind)
            .map(|(_, range)| *range)
            .collect::<Vec<_>>();
        // Like a declared range, a default is never one a running process
        // still uses, as one its former owner moved off in an earlier run
        // may be: skip past what it uses to the next gap.
        let range = loop {
            let range = defaults.free_range(&entries, &reserved).ok_or_else(|| {
                let (min, max) = kind.login_defs_bounds();
                jdx_err::err!(
                    "no free range of {} IDs left between {min} and {max} in {} for new user {user}; declare `{}` for it, since mise does not give an existing user a default range later",
                    defaults.count,
                    kind.path().display(),
                    kind.key()
                )
            })?;
            match process_using(*kind, range, &[])? {
                Some(process_use) => reserved.push(process_use.used),
                None => break range,
            }
        };
        args.extend([kind.add_flag().to_string(), range.to_string()]);
    }
    if args.is_empty() {
        return Ok(());
    }
    args.push(user.to_string());
    run_usermod(&args)
}

fn create_if_missing(path: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error).wrap_err_with(|| format!("failed to create {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(start: u64, count: u64) -> IdRange {
        IdRange { start, count }
    }

    #[test]
    fn parses_lines_like_shadow_utils() {
        let entries = parse(
            "# comment\n\nalice:100000:65536\n1001:165536:65536\nbad\nbob:x:1\nempty:1:0\nextra:1:2:3\n",
        );
        assert_eq!(
            entries,
            vec![
                Entry {
                    owner: "alice".to_string(),
                    range: range(100000, 65536)
                },
                Entry {
                    owner: "1001".to_string(),
                    range: range(165536, 65536)
                },
            ]
        );
    }

    #[test]
    fn validates_declared_ranges() {
        let declared =
            |start, count| validate("e2e", Kind::Uid, SubordinateIdRange { start, count });
        assert_eq!(declared(1000000, 2097152).unwrap(), range(1000000, 2097152));
        assert_eq!(
            declared(1000000, 2097152).unwrap().to_string(),
            "1000000-3097151"
        );
        assert!(declared(1, 0).is_err());
        assert!(declared(u32::MAX - 1, 1).is_ok());
        assert!(declared(u32::MAX - 1, 2).is_err());
        assert!(declared(u32::MAX, 1).is_err());
    }

    #[test]
    fn inspection_finds_own_ranges_by_name_or_uid() {
        let entries = parse("e2e:100000:65536\nalice:200000:65536\n1001:300000:10\n");
        let desired = range(1000000, 2097152);
        let inspection = Inspection::new(&entries, "e2e", &[1001], desired);
        assert_eq!(
            inspection.own,
            vec![range(100000, 65536), range(300000, 10)]
        );
        assert_eq!(inspection.conflicts, []);
        assert!(!inspection.converged(desired));
        assert_eq!(inspection.describe(), "100000-165535,300000-300009");
    }

    #[test]
    fn only_the_declared_range_alone_is_converged() {
        let desired = range(1000000, 2097152);
        let alone = Inspection::new(&parse("e2e:1000000:2097152\n"), "e2e", &[], desired);
        assert!(alone.converged(desired));
        let with_another = Inspection::new(
            &parse("e2e:100000:65536\ne2e:1000000:2097152\n"),
            "e2e",
            &[],
            desired,
        );
        assert!(!with_another.converged(desired));
        let none = Inspection::new(&[], "e2e", &[], desired);
        assert!(!none.converged(desired));
        assert_eq!(none.describe(), "none");
    }

    #[test]
    fn another_owners_overlapping_range_is_a_conflict() {
        let entries = parse("alice:100000:65536\nbob:3097151:1\n");
        let inspection = Inspection::new(&entries, "e2e", &[], range(1000000, 2097152));
        assert_eq!(
            inspection.conflicts,
            [Entry {
                owner: "bob".to_string(),
                range: range(3097151, 1)
            }]
        );
        let declared = Declared {
            kind: Kind::Gid,
            desired: range(1000000, 2097152),
            inspection,
        };
        assert_eq!(
            declared.blocker(false).unwrap(),
            "subgids 1000000-3097151 overlaps bob's range 3097151-3097151 in /etc/subgid"
        );
        // Ranges that only touch do not overlap.
        let touching = Inspection::new(
            &parse("alice:999999:1\nbob:3097152:10\n"),
            "e2e",
            &[],
            range(1000000, 2097152),
        );
        assert_eq!(touching.conflicts, []);
    }

    #[test]
    fn defaults_follow_login_defs() {
        let defs = "# comment\nSUB_UID_MIN 200000\nSUB_UID_COUNT\t1000\nSUB_GID_MAX 5\n";
        assert_eq!(
            Defaults::parse(Kind::Uid, defs),
            Defaults {
                min: 200000,
                max: 600100000,
                count: 1000
            }
        );
        assert_eq!(
            Defaults::parse(Kind::Gid, defs),
            Defaults {
                min: 100000,
                max: 5,
                count: 65536
            }
        );
    }

    #[test]
    fn login_defs_numbers_read_like_strtol() {
        assert_eq!(parse_c_number("65536"), Some(65536));
        assert_eq!(parse_c_number("0"), Some(0));
        assert_eq!(parse_c_number("0x0"), Some(0));
        assert_eq!(parse_c_number("0x10000"), Some(65536));
        assert_eq!(parse_c_number("010"), Some(8));
        assert_eq!(parse_c_number("09"), None);
        let defaults = Defaults::parse(Kind::Uid, "SUB_UID_COUNT 0x0\n");
        assert_eq!(defaults.count, 0);
        let defaults = Defaults::parse(Kind::Uid, "SUB_UID_COUNT \"0\"\n");
        assert_eq!(defaults.count, 0);
    }

    #[test]
    fn only_uids_in_the_usual_range_get_defaults() {
        assert!(uid_gets_defaults(1000, ""));
        assert!(uid_gets_defaults(60000, ""));
        assert!(!uid_gets_defaults(999, ""));
        assert!(!uid_gets_defaults(70000, ""));
        assert!(uid_gets_defaults(70000, "UID_MAX 80000\n"));
    }

    #[test]
    fn default_ranges_take_the_first_gap_that_fits() {
        let defaults = Defaults {
            min: 100000,
            max: 600100000,
            count: 65536,
        };
        assert_eq!(defaults.free_range(&[], &[]), Some(range(100000, 65536)));
        // A gap too small is skipped, ranges below min do not matter, and
        // file order does not either.
        let entries = parse("b:200000:65536\na:100000:65536\nlow:1:10\n");
        assert_eq!(
            defaults.free_range(&entries, &[]),
            Some(range(265536, 65536))
        );
        let entries = parse("a:100000:65536\nb:231072:65536\n");
        assert_eq!(
            defaults.free_range(&entries, &[]),
            Some(range(165536, 65536))
        );
        // A range the plan declares but has not written is taken too.
        assert_eq!(
            defaults.free_range(&entries, &[range(165536, 10)]),
            Some(range(296608, 65536))
        );
        // Nothing fits below max.
        let full = Defaults {
            max: 165535,
            ..defaults
        };
        assert_eq!(full.free_range(&parse("a:100000:10\n"), &[]), None);
        assert_eq!(
            Defaults {
                count: 0,
                ..defaults
            }
            .free_range(&[], &[]),
            None
        );
    }

    #[test]
    fn numeric_lines_block_changes_usermod_cannot_make() {
        let desired = range(1000000, 2097152);
        let declared = |file: &str| Declared {
            kind: Kind::Uid,
            desired,
            inspection: Inspection::new(&parse(file), "e2e", &[1500, 1600], desired),
        };
        // A numeric line for the declared UID is the user's, not another
        // owner's; it blocks a change but not a range that is already right.
        let stale = declared("1600:1000000:65536\n");
        assert_eq!(stale.inspection.conflicts, []);
        assert_eq!(
            stale.blocker(false).unwrap(),
            "/etc/subuid lists range 1000000-1065535 for UID 1600 by number, which usermod cannot remove; delete that line by hand"
        );
        let right = declared("1500:1000000:2097152\n");
        assert!(right.converged());
        assert_eq!(right.blocker(false), None);
        // Renumbering would leave the line behind for the old UID.
        assert!(right.blocker(true).is_some());
        // Another UID's line is another owner, named as a UID.
        let other = declared("1700:1000000:10\n");
        assert_eq!(
            other.blocker(false).unwrap(),
            "subuids 1000000-3097151 overlaps UID 1700's range 1000000-1000009 in /etc/subuid"
        );
    }

    #[test]
    fn reads_a_process_ids_from_its_status() {
        let status = "Name:\tcatatonit\nUid:\t1000000\t1000001\t1000000\t1000002\nGid:\t1000005\t1000005\t1000005\t1000005\nGroups:\t\n";
        assert_eq!(
            status_ids(Kind::Uid, status),
            [1000000, 1000001, 1000000, 1000002]
        );
        assert_eq!(status_ids(Kind::Gid, status), [1000005; 4]);
        let status = "Gid:\t1000\t1000\t1000\t1000\nGroups:\t27 1000006 \n";
        assert_eq!(
            status_ids(Kind::Gid, status),
            [1000, 1000, 1000, 1000, 27, 1000006]
        );
        assert_eq!(status_ids(Kind::Uid, "Name:\tx\n"), Vec::<u64>::new());
    }

    #[test]
    fn reads_host_ranges_from_a_namespace_map() {
        assert_eq!(
            mapped_ranges("         0       1000          1\n         1    1000000      65536\n"),
            [range(1000, 1), range(1000000, 65536)]
        );
        assert_eq!(mapped_ranges("0 0 0\nbad\n"), []);
    }

    #[test]
    fn finds_the_first_used_id_the_user_does_not_own() {
        let declared = range(1000, 100);
        assert_eq!(first_unowned(range(0, 10), declared, &[]), None);
        assert_eq!(first_unowned(range(990, 20), declared, &[]), Some(1000));
        // The user's own range in use is fine, but past its end is not.
        let own = [range(1000, 50)];
        assert_eq!(first_unowned(range(1000, 50), declared, &own), None);
        assert_eq!(first_unowned(range(1000, 60), declared, &own), Some(1050));
    }

    #[test]
    fn usermod_deletes_other_ranges_then_adds_the_declared_one() {
        let desired = range(1000000, 2097152);
        // An extra range goes; the declared one stays.
        let extra = Inspection::new(
            &parse("e2e:100000:65536\ne2e:1000000:2097152\n"),
            "e2e",
            &[],
            desired,
        );
        assert_eq!(
            usermod_calls("e2e", &[(Kind::Uid, &extra, desired)]),
            vec![vec!["--del-subuids", "100000-165535", "e2e"]]
        );
        // One that overlaps it takes the declared range with it, so both go
        // and the declared one is added back.
        let uids = Inspection::new(
            &parse("e2e:1000000:65536\ne2e:1000000:2097152\n"),
            "e2e",
            &[],
            desired,
        );
        let gids = Inspection::new(&parse("e2e:1000000:2097152\n"), "e2e", &[], desired);
        let fresh = Inspection::default();
        assert_eq!(
            usermod_calls(
                "e2e",
                &[(Kind::Uid, &uids, desired), (Kind::Gid, &gids, desired)]
            ),
            vec![
                vec![
                    "--del-subuids",
                    "1000000-1065535",
                    "--del-subuids",
                    "1000000-3097151",
                    "e2e"
                ],
                vec!["--add-subuids", "1000000-3097151", "e2e"],
            ]
        );
        assert_eq!(
            usermod_calls("e2e", &[(Kind::Gid, &fresh, desired)]),
            vec![vec!["--add-subgids", "1000000-3097151", "e2e"]]
        );
        assert!(usermod_calls("e2e", &[(Kind::Gid, &gids, desired)]).is_empty());
    }
}
