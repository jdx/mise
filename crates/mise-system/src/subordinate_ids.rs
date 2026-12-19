//! Sub-UID and sub-GID ranges, the `subuids` and `subgids` of a
//! `[bootstrap.users]` entry. `/etc/subuid` and `/etc/subgid` list the ranges
//! each user may map into a user namespace with `newuidmap` and `newgidmap`,
//! as rootless Podman does. mise reads the files to plan and changes them only
//! through `usermod`, which locks them and rewrites them atomically.

use std::fmt;
use std::io::ErrorKind;
use std::path::Path;

use eyre::{Result, WrapErr, bail};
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
    /// The first line of another owner whose range overlaps the declared one.
    pub conflict: Option<Entry>,
    /// Whether this run frees `conflict` before this user's step, by removing
    /// its owner or moving it to another range. Planning sets it; the file
    /// cannot tell.
    pub conflict_released: bool,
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
            conflict: entries
                .iter()
                .find(|entry| !is_own(entry) && entry.range.overlaps(desired))
                .cloned(),
            conflict_released: false,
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
        if let Some(entry) = &self.inspection.conflict
            && !self.inspection.conflict_released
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
        let entry = self.inspection.conflict.as_ref()?;
        self.inspection.conflict_released.then(|| {
            format!(
                "{} {} takes over {}'s range {} in {}, which this run releases first",
                self.kind.key(),
                self.desired,
                entry.owner,
                entry.range,
                self.kind.path().display()
            )
        })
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
    desired: &[(Kind, IdRange)],
    run_usermod: &dyn Fn(&[String]) -> Result<()>,
) -> Result<()> {
    if desired.is_empty() {
        return Ok(());
    }
    let uid = mise_util::unix_accounts::user_by_name(user)?
        .map(|user| user.uid.as_raw())
        .ok_or_else(|| eyre::eyre!("user {user} does not exist"))?;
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
        inspections.push(declared);
    }
    let changes = inspections
        .iter()
        .map(|declared| (declared.kind, &declared.inspection, declared.desired))
        .collect::<Vec<_>>();
    for args in usermod_calls(user, &changes) {
        run_usermod(&args)?;
    }
    // Warn here rather than after the whole plan, so a later action that
    // fails cannot swallow it: the next run sees the range in place and has
    // nothing left to say.
    if inspections
        .iter()
        .any(|declared| !declared.converged() && !declared.inspection.own.is_empty())
    {
        warn!(
            "user {user}'s sub-UIDs or sub-GIDs changed; rootless container storage made under the old ranges needs `podman system migrate` as {user}, and images or containers may need `podman system reset`"
        );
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
        assert_eq!(inspection.conflict, None);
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
            inspection.conflict,
            Some(Entry {
                owner: "bob".to_string(),
                range: range(3097151, 1)
            })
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
        assert_eq!(touching.conflict, None);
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
        assert_eq!(stale.inspection.conflict, None);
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
