use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::process::Command;

use indexmap::IndexMap;
use jdx_err::{Result, WrapErr, bail, err};
use serde::{Deserialize, Serialize};

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourcePlan};
use crate::subordinate_ids::{self, IdRange};

pub use mise_bootstrap::AccountState;
pub use mise_config::accounts::{GroupTomlConfig, UserTomlConfig};

/// Whether this host can manage `[bootstrap.users]` and `[bootstrap.groups]`.
pub const SUPPORTED: bool = true;

/// The account database mise drives: shadow-utils on Linux, Directory Services
/// (`dscl`, `dseditgroup`) on macOS. Requests carry it so that planning and
/// command generation for either one can be tested on any host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Platform {
    Linux,
    Macos,
}

impl Platform {
    fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else {
            Self::Linux
        }
    }
}

/// Home directory of a macOS user that declares none, as for Apple's own
/// service accounts.
const MACOS_NO_HOME: &str = "/var/empty";
/// Held by the privileged helper while it checks and writes accounts.
const ACCOUNTS_LOCK: &str = "/var/run/mise-bootstrap-accounts.lock";

/// Where systemd-logind records the users that linger, one file per name.
const LINGER_DIR: &str = "/var/lib/systemd/linger";

#[derive(Clone, Debug)]
pub struct GroupRequest {
    pub name: String,
    pub state: AccountState,
    pub gid: Option<u32>,
    pub system: bool,
    platform: Platform,
    inspection: GroupInspection,
}

#[derive(Clone, Debug)]
pub struct UserRequest {
    pub name: String,
    pub state: AccountState,
    pub uid: Option<u32>,
    pub group: Option<String>,
    pub groups: Option<BTreeSet<String>>,
    pub exclusive_groups: bool,
    pub home: Option<PathBuf>,
    pub shell: Option<PathBuf>,
    pub comment: Option<String>,
    pub system: bool,
    pub create_home: bool,
    pub move_home: bool,
    pub remove_home: bool,
    pub hidden: Option<bool>,
    /// Declared `subuids` and `subgids`, with what `/etc/subuid` and
    /// `/etc/subgid` hold for the user now. Linux only.
    pub subordinate_ids: Vec<subordinate_ids::Declared>,
    /// Whether systemd keeps the user's manager running without a login
    /// session. Linux only.
    pub linger: Option<bool>,
    /// GID of `group`: its declared or current GID when bootstrap manages it,
    /// otherwise the existing group's. macOS stores the number on the user.
    primary_gid: Option<u32>,
    /// macOS: groups in `groups` that only a directory service such as LDAP
    /// provides, which mise cannot add the user to.
    nonlocal_groups: Vec<String>,
    platform: Platform,
    inspection: UserInspection,
}

#[derive(Clone, Debug, Default)]
pub struct AccountRequests {
    pub groups: Vec<GroupRequest>,
    pub users: Vec<UserRequest>,
}

impl AccountRequests {
    /// Leave these accounts as they are: their own entries, and any group
    /// declared absent that one of them is in now, since removing it would
    /// change that account's access too.
    pub fn leave_users(&mut self, users: &[String]) {
        if users.is_empty() {
            return;
        }
        self.users.retain(|user| !users.contains(&user.name));
        let memberships: Vec<Option<BTreeSet<String>>> =
            users.iter().map(|user| groups_of(user)).collect();
        self.groups.retain(|group| {
            group.state != AccountState::Absent
                || !memberships.iter().any(|groups| {
                    // when they cannot be listed, keep the group rather than
                    // guess
                    groups
                        .as_ref()
                        .is_none_or(|groups| groups.contains(&group.name))
                })
        });
    }
}

impl AccountRequests {
    /// Leave lingering on for now for the users that turn it off, and return
    /// them for [`HeldLinger::turn_off`]. Without lingering, systemd stops the
    /// manager of a user who is not logged in, and what comes after the
    /// accounts may still have to change or remove that user's units. A user
    /// mise refuses to change stays as it is, so that applying still fails.
    pub fn hold_linger_off(&mut self) -> HeldLinger {
        let mut held = HeldLinger::default();
        for user in &mut self.users {
            if let UserInspection::Present { uid, linger, .. } = &user.inspection
                && user.linger == Some(false)
                && *linger != Lingering::Off
                && user.plan().action != ResourceAction::Unknown
            {
                held.users.push(LingerOff {
                    name: user.name.clone(),
                    uid: user.uid.unwrap_or(*uid),
                });
                user.linger = None;
            }
        }
        held
    }
}

/// The groups `user` is in now, as the system resolves them (`id -Gn`, which
/// asks the name service, and on macOS the membership API, rather than
/// reading member lists); empty for a user that does not exist, `None` when
/// they cannot be listed.
fn groups_of(user: &str) -> Option<BTreeSet<String>> {
    match nix::unistd::User::from_name(user) {
        Ok(Some(_)) => {}
        Ok(None) => return Some(BTreeSet::new()),
        Err(_) => return None,
    }
    let output = Command::new("id").args(["-Gn", "--", user]).output().ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .map(str::to_string)
            .collect()
    })
}

/// The users whose lingering is turned off at the end of the run.
#[derive(Debug, Default)]
pub struct HeldLinger {
    users: Vec<LingerOff>,
}

#[derive(Debug, PartialEq, Eq)]
struct LingerOff {
    name: String,
    /// What the user has once the accounts are applied.
    uid: u32,
}

#[derive(Clone, Debug)]
enum GroupInspection {
    Missing,
    Present {
        gid: u32,
        desired_gid_owner: Option<String>,
    },
    IdCollision {
        gid: u32,
        name: String,
    },
    /// macOS: the group resolves through the directory search policy, such
    /// as LDAP, but the local node, the only one mise edits, has no record.
    NotLocal,
}

/// Whether systemd keeps a user's manager running without a login session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lingering {
    Off,
    On,
    /// Lingering is on, but the user manager stopped or failed. systemd
    /// starts it again only at boot or when the user logs in.
    Stopped,
}

impl Lingering {
    fn converged(self, desired: bool) -> bool {
        self == if desired { Self::On } else { Self::Off }
    }
}

impl std::fmt::Display for Lingering {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Off => "false",
            Self::On => "true",
            Self::Stopped => "true, but the user manager is not running",
        })
    }
}

/// Single-valued attributes of a user that an update may write; None is left
/// as it is.
struct UserAttributes {
    home: Option<PathBuf>,
    shell: Option<PathBuf>,
    comment: Option<String>,
    hidden: Option<bool>,
}

#[derive(Clone, Debug)]
enum UserInspection {
    Missing,
    Present {
        uid: u32,
        desired_uid_owner: Option<String>,
        primary_group: String,
        groups: BTreeSet<String>,
        home: PathBuf,
        shell: PathBuf,
        comment: String,
        hidden: bool,
        linger: Lingering,
    },
    IdCollision {
        uid: u32,
        name: String,
    },
    /// macOS: the user resolves through the directory search policy, such as
    /// LDAP, but the local node, the only one mise edits, has no record of it.
    NotLocal,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AccountAction {
    CreateGroup {
        name: String,
        gid: Option<u32>,
        system: bool,
    },
    UpdateGroup {
        name: String,
        gid: u32,
    },
    RemoveGroup {
        name: String,
    },
    CreateUser {
        name: String,
        uid: Option<u32>,
        group: String,
        groups: Vec<String>,
        home: Option<PathBuf>,
        shell: Option<PathBuf>,
        comment: Option<String>,
        system: bool,
        create_home: bool,
        primary_gid: Option<u32>,
        hidden: Option<bool>,
        #[serde(default)]
        subordinate_ids: Vec<(subordinate_ids::Kind, IdRange)>,
        /// The plan declares sub-IDs, so `useradd` gives this user no
        /// default ranges and mise gives them after every other change.
        #[serde(default)]
        defer_default_subordinate_ids: bool,
        #[serde(default)]
        linger: Option<bool>,
    },
    UpdateUser {
        name: String,
        uid: Option<u32>,
        group: String,
        groups: Option<Vec<String>>,
        exclusive_groups: bool,
        home: Option<PathBuf>,
        shell: Option<PathBuf>,
        comment: Option<String>,
        move_home: bool,
        primary_gid: Option<u32>,
        /// The user already has `group` as its primary group, so the macOS
        /// helper checks the group but does not write it again.
        #[serde(default)]
        keep_primary_group: bool,
        hidden: Option<bool>,
        #[serde(default)]
        subordinate_ids: Vec<(subordinate_ids::Kind, IdRange)>,
        /// The UID the user has once this update has run, as planned. The
        /// sub-ID step refuses a user with another, such as one removed and
        /// created again since the plan.
        #[serde(default)]
        planned_uid: Option<u32>,
        /// The UID the plan saw. A plan that sets sub-IDs checks it before
        /// the update, so a renumbering cannot turn a same-named account
        /// made since into the planned one.
        #[serde(default)]
        inspected_uid: Option<u32>,
        /// Set only when it differs from what the plan saw.
        #[serde(default)]
        linger: Option<bool>,
    },
    RemoveUser {
        name: String,
        remove_home: bool,
        /// The plan declares the group of the same name present, so it must
        /// outlive the user.
        #[serde(default)]
        keep_group: bool,
    },
    /// Turn lingering off for the account that has `uid`, and change nothing
    /// else. Linux only.
    DisableLinger {
        name: String,
        uid: u32,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AccountPlan {
    platform: Platform,
    actions: Vec<AccountAction>,
}

/// One step of an account action, run by the privileged helper.
#[derive(Clone, Debug, PartialEq, Eq)]
enum AccountStep {
    Run {
        program: &'static str,
        args: Vec<String>,
    },
    /// Remove a group with `groupdel`, unless it is already gone: `userdel`
    /// can remove the group named after its user, too. Linux only.
    RemoveGroup { name: String },
    /// Remove a user with `userdel` and these arguments, and put the group of
    /// the same name back if that removed it, too. Linux only.
    RemoveUserKeepGroup { name: String, args: Vec<String> },
    /// Refuse to go on unless `user` has `uid`. Linux only.
    CheckUid { user: String, uid: u32 },
    /// Create a macOS home directory owned by the new user. `useradd` does
    /// this itself on Linux.
    CreateHome { path: PathBuf, uid: u32, gid: u32 },
    /// Turn lingering on or off through `loginctl`. Linux only.
    Linger { user: String, enable: bool },
    /// Leave each declared range as the user's only one in `/etc/subuid` or
    /// `/etc/subgid`, through `usermod`. Linux only.
    SubordinateIds {
        user: String,
        /// The UID the user must have, when the plan knows it.
        uid: Option<u32>,
        ranges: Vec<(subordinate_ids::Kind, IdRange)>,
    },
    /// Give a new user the default range `useradd` would have, for each of
    /// `kinds`. Runs after every other step of the plan. Linux only.
    DefaultSubordinateIds {
        user: String,
        kinds: Vec<subordinate_ids::Kind>,
        /// Every range the plan declares, which a default must not take
        /// even when a failure left it unwritten.
        reserved: Vec<(subordinate_ids::Kind, IdRange)>,
    },
}

/// What the macOS helper reads from Directory Services before it removes an
/// account. A trait so command generation can be tested without `dscl`.
trait MacosDirectory {
    /// Users whose primary group is `group`.
    fn primary_group_users(&self, group: &str) -> Result<Vec<String>>;
    /// Groups that list `user` in their GroupMembership.
    fn memberships(&self, user: &str) -> Result<Vec<String>>;
    /// Whether the local node has a record at `path`, such as `/Users/name`.
    fn record_exists(&self, path: &str) -> Result<bool>;
    /// The PrimaryGroupID of a group in the local node, or None when the
    /// local node has no such group.
    fn group_gid(&self, group: &str) -> Result<Option<u32>>;
    /// Records under `kind` (`/Users` or `/Groups`) whose `attribute` is `id`.
    fn id_holders(&self, kind: &str, attribute: &str, id: u32) -> Result<Vec<String>>;
}

/// Checks the helper makes right before it writes, so that a change made
/// since planning, or a group outside the local node, fails before the first
/// `dscl` write rather than partway through.
fn check_new_record(directory: &dyn MacosDirectory, path: &str) -> Result<()> {
    if directory.record_exists(path)? {
        bail!("{path} was created after mise planned this run; run mise bootstrap again");
    }
    Ok(())
}

/// `dscl` lets two records share an ID, so check right before creating one
/// that no record took its ID since planning.
fn check_free_id(
    directory: &dyn MacosDirectory,
    kind: &str,
    attribute: &str,
    id: u32,
    name: &str,
) -> Result<()> {
    let holders = directory.id_holders(kind, attribute, id)?;
    if !holders.is_empty() {
        bail!(
            "{attribute} {id} for {kind}/{name} now belongs to {}, so it was not created; run mise bootstrap again",
            holders.join(", ")
        );
    }
    Ok(())
}

fn check_primary_gid(
    directory: &dyn MacosDirectory,
    user: &str,
    group: &str,
    gid: u32,
) -> Result<()> {
    match directory.group_gid(group)? {
        Some(current) if current == gid => Ok(()),
        Some(current) => bail!(
            "group '{group}' has gid {current}, not the planned {gid}, so user '{user}' was not changed; run mise bootstrap again"
        ),
        None => bail!("group '{group}' for user '{user}' is not in the local directory node"),
    }
}

fn check_local_groups<'a>(
    directory: &dyn MacosDirectory,
    user: &str,
    groups: impl IntoIterator<Item = &'a String>,
) -> Result<()> {
    for group in groups {
        if directory.group_gid(group)?.is_none() {
            bail!(
                "cannot add user '{user}' to group '{group}': it is not in the local directory node, which is the only one mise edits"
            );
        }
    }
    Ok(())
}

pub fn requests_from_config(config: &Config) -> Result<AccountRequests> {
    let mut groups = IndexMap::new();
    let mut users = IndexMap::new();
    for cf in config.config_files().values() {
        if let Some(bootstrap) = cf.bootstrap_config() {
            for (name, group) in bootstrap.groups {
                groups.entry(name).or_insert(group);
            }
            for (name, user) in bootstrap.users {
                users.entry(name).or_insert(user);
            }
        }
    }
    if groups.is_empty() && users.is_empty() {
        return Ok(AccountRequests::default());
    }
    let platform = Platform::current();
    let groups = groups
        .into_iter()
        .map(|(name, config)| GroupRequest::from_toml(platform, name, config))
        .collect::<Result<Vec<_>>>()?;
    let mut users = users
        .into_iter()
        .map(|(name, config)| UserRequest::from_toml(platform, name, config))
        .collect::<Result<Vec<_>>>()?;
    validate_requests(&groups, &users)?;
    resolve_primary_gids(&groups, &mut users)?;
    mark_released_subordinate_ids(&mut users);
    Ok(AccountRequests { groups, users })
}

/// Note sub-ID conflicts with another declared user that this run frees
/// first: an existing user it removes (`userdel` drops the user's ranges and
/// refuses while the user has processes), or one it moves to a range of the
/// same kind that no longer overlaps. A mover counts only once nothing stops
/// its own change, so this repeats until nothing changes; two users that
/// swap ranges never release each other and stay `unknown`.
fn mark_released_subordinate_ids(users: &mut [UserRequest]) {
    loop {
        let mut changed = false;
        for i in 0..users.len() {
            for j in 0..users[i].subordinate_ids.len() {
                let declared = &users[i].subordinate_ids[j];
                if declared.inspection.conflicts_released
                    || declared.inspection.conflicts.is_empty()
                {
                    continue;
                }
                // Every overlapping line has to go, not only the first.
                let kind = declared.kind;
                if declared.inspection.conflicts.iter().all(|entry| {
                    users
                        .iter()
                        .any(|owner| owner.name == entry.owner && owner.releases(kind, entry.range))
                }) {
                    users[i].subordinate_ids[j].inspection.conflicts_released = true;
                    changed = true;
                }
            }
        }
        if !changed {
            return;
        }
    }
}

fn resolve_primary_gids(groups: &[GroupRequest], users: &mut [UserRequest]) -> Result<()> {
    for user in users.iter_mut() {
        let Some(group) = &user.group else {
            continue;
        };
        user.primary_gid = match groups.iter().find(|request| &request.name == group) {
            Some(request) => request.gid.or(request.current_gid()),
            // macOS stores the GID on the user, and mise writes only to the
            // local node, so a group found only through LDAP does not count.
            None if user.platform == Platform::Macos && !is_local_group(group)? => None,
            None => mise_util::unix_accounts::group_by_name(group)?.map(|group| group.gid.as_raw()),
        };
        if user.platform == Platform::Macos
            && let Some(wanted) = &user.groups
        {
            let mut nonlocal = vec![];
            for group in wanted {
                let local = match groups.iter().find(|request| &request.name == group) {
                    Some(request) => !matches!(request.inspection, GroupInspection::NotLocal),
                    None => is_local_group(group)?,
                };
                if !local {
                    nonlocal.push(group.clone());
                }
            }
            user.nonlocal_groups = nonlocal;
        }
    }
    Ok(())
}

/// Whether the local node has the group. Only macOS reads this; elsewhere
/// every group counts as local.
fn is_local_group(name: &str) -> Result<bool> {
    if !cfg!(target_os = "macos") {
        return Ok(true);
    }
    DsclDirectory.record_exists(&format!("/Groups/{name}"))
}

pub fn prepare_requests_from_config(config: &Config) -> Result<AccountRequests> {
    requests_from_config(config)
}

impl GroupRequest {
    fn from_toml(platform: Platform, name: String, config: GroupTomlConfig) -> Result<Self> {
        validate_name("group", &name)?;
        if config.state == AccountState::Absent && (config.gid.is_some() || config.system) {
            bail!("absent bootstrap group '{name}' must not set gid or system");
        }
        if platform == Platform::Macos && config.system {
            bail!(
                "bootstrap group '{name}' sets system, which mise does not support on macOS; pin the ID with gid instead"
            );
        }
        let inspection = match mise_util::unix_accounts::group_by_name(&name)? {
            Some(_) if platform == Platform::Macos && !is_local_group(&name)? => {
                GroupInspection::NotLocal
            }
            Some(group) => {
                let gid = group.gid.as_raw();
                let desired_gid_owner = match config.gid.filter(|desired| *desired != gid) {
                    Some(desired) => {
                        mise_util::unix_accounts::group_by_gid(nix::unistd::Gid::from_raw(desired))?
                            .map(|group| group.name)
                    }
                    None => None,
                };
                GroupInspection::Present {
                    gid,
                    desired_gid_owner,
                }
            }
            None => match config.gid {
                Some(gid) => {
                    match mise_util::unix_accounts::group_by_gid(nix::unistd::Gid::from_raw(gid))? {
                        Some(group) => GroupInspection::IdCollision {
                            gid,
                            name: group.name,
                        },
                        None => GroupInspection::Missing,
                    }
                }
                None => GroupInspection::Missing,
            },
        };
        if platform == Platform::Macos
            && config.state == AccountState::Present
            && config.gid.is_none()
            && matches!(inspection, GroupInspection::Missing)
        {
            bail!(
                "bootstrap group '{name}' needs gid to be created on macOS, where mise does not choose IDs"
            );
        }
        Ok(Self {
            name,
            state: config.state,
            gid: config.gid,
            system: config.system,
            platform,
            inspection,
        })
    }

    fn current_gid(&self) -> Option<u32> {
        match &self.inspection {
            GroupInspection::Present { gid, .. } => Some(*gid),
            GroupInspection::Missing
            | GroupInspection::IdCollision { .. }
            | GroupInspection::NotLocal => None,
        }
    }

    pub(crate) fn plan(&self) -> ResourcePlan {
        let id = ResourceId::new("group", &self.name);
        let desired = match (self.state, self.gid) {
            (AccountState::Absent, _) => "absent".to_string(),
            (AccountState::Present, Some(gid)) => format!("present gid {gid}"),
            (AccountState::Present, None) => "present".to_string(),
        };
        match (&self.inspection, self.state) {
            (GroupInspection::NotLocal, _) => ResourcePlan::new(
                id,
                "present outside the local directory node, which mise does not edit",
                desired,
                ResourceAction::Unknown,
            ),
            (GroupInspection::Missing, AccountState::Absent) => {
                ResourcePlan::new(id, "absent", desired, ResourceAction::Noop)
            }
            (GroupInspection::Missing, AccountState::Present) => {
                ResourcePlan::new(id, "absent", desired, ResourceAction::Create)
            }
            (GroupInspection::Present { gid, .. }, AccountState::Absent) if *gid == 0 => {
                ResourcePlan::new(id, "present gid 0", desired, ResourceAction::Unknown)
            }
            (GroupInspection::Present { gid, .. }, AccountState::Absent) => ResourcePlan::new(
                id,
                format!("present gid {gid}"),
                desired,
                ResourceAction::Remove,
            ),
            (
                GroupInspection::Present {
                    gid,
                    desired_gid_owner: Some(owner),
                },
                AccountState::Present,
            ) => ResourcePlan::new(
                id,
                format!("present gid {gid}; desired gid belongs to {owner}"),
                desired,
                ResourceAction::Unknown,
            ),
            (
                GroupInspection::Present {
                    gid,
                    desired_gid_owner: None,
                },
                AccountState::Present,
            ) => ResourcePlan::new(
                id,
                format!("present gid {gid}"),
                desired,
                if self.gid.is_none_or(|desired| desired == *gid) {
                    ResourceAction::Noop
                } else if *gid == 0 || self.platform == Platform::Macos {
                    // macOS stores a user's primary GID on the user, so
                    // renumbering a group would strand its members.
                    ResourceAction::Unknown
                } else {
                    ResourceAction::Update
                },
            ),
            (GroupInspection::IdCollision { gid, name }, AccountState::Present) => {
                ResourcePlan::new(
                    id,
                    format!("absent; gid {gid} belongs to {name}"),
                    desired,
                    ResourceAction::Unknown,
                )
            }
            (GroupInspection::IdCollision { .. }, AccountState::Absent) => {
                ResourcePlan::new(id, "absent", desired, ResourceAction::Noop)
            }
        }
    }

    fn action(&self) -> Result<Option<AccountAction>> {
        match self.plan().action {
            ResourceAction::Noop => Ok(None),
            ResourceAction::Unknown => bail!(
                "refusing unsafe change to bootstrap group '{}'; inspect `mise bootstrap plan`",
                self.name
            ),
            ResourceAction::Create => Ok(Some(AccountAction::CreateGroup {
                name: self.name.clone(),
                gid: self.gid,
                system: self.system,
            })),
            ResourceAction::Update => Ok(Some(AccountAction::UpdateGroup {
                name: self.name.clone(),
                gid: self.gid.expect("group update requires a desired gid"),
            })),
            ResourceAction::Remove => Ok(Some(AccountAction::RemoveGroup {
                name: self.name.clone(),
            })),
            ResourceAction::Run => unreachable!("accounts are never `run` resources"),
        }
    }
}

impl UserRequest {
    /// A user that `[bootstrap.users]` declares absent, for tests elsewhere in
    /// the crate.
    #[cfg(test)]
    pub(crate) fn absent(name: &str) -> Self {
        Self {
            name: name.to_string(),
            state: AccountState::Absent,
            uid: None,
            group: None,
            groups: None,
            exclusive_groups: false,
            home: None,
            shell: None,
            comment: None,
            system: false,
            create_home: false,
            move_home: false,
            remove_home: false,
            hidden: None,
            subordinate_ids: vec![],
            linger: None,
            primary_gid: None,
            nonlocal_groups: vec![],
            platform: Platform::current(),
            inspection: UserInspection::Missing,
        }
    }

    fn from_toml(platform: Platform, name: String, config: UserTomlConfig) -> Result<Self> {
        validate_name("user", &name)?;
        if config.state == AccountState::Present && config.group.is_none() {
            bail!("present bootstrap user '{name}' requires a primary group");
        }
        if config.state == AccountState::Present && config.remove_home {
            bail!("present bootstrap user '{name}' must not set remove_home");
        }
        if config.state == AccountState::Absent
            && (config.uid.is_some()
                || config.group.is_some()
                || config.groups.is_some()
                || config.exclusive_groups
                || config.home.is_some()
                || config.shell.is_some()
                || config.comment.is_some()
                || config.system
                || config.create_home.is_some()
                || config.move_home
                || config.hidden.is_some()
                || config.subuids.is_some()
                || config.subgids.is_some()
                || config.linger.is_some())
        {
            bail!("absent bootstrap user '{name}' may only set state and remove_home");
        }
        if config.exclusive_groups && config.groups.is_none() {
            bail!("bootstrap user '{name}' sets exclusive_groups without groups");
        }
        if config.move_home && config.home.is_none() {
            bail!("bootstrap user '{name}' sets move_home without home");
        }
        validate_user_for_platform(platform, &name, &config)?;
        if let Some(group) = &config.group {
            validate_group_reference(group)?;
        }
        if let Some(path) = &config.home {
            validate_account_path(&name, "home", path)?;
        }
        if let Some(path) = &config.shell {
            validate_account_path(&name, "shell", path)?;
        }
        if config
            .comment
            .as_ref()
            .is_some_and(|comment| comment.contains([':', '\n', '\r']))
        {
            bail!("bootstrap user '{name}' comment must not contain ':', CR, or LF");
        }
        let mut groups = config
            .groups
            .map(|groups| {
                groups
                    .into_iter()
                    .map(|group| {
                        validate_group_reference(&group)?;
                        Ok(group)
                    })
                    .collect::<Result<BTreeSet<_>>>()
            })
            .transpose()?;
        if let (Some(groups), Some(primary_group)) = (&mut groups, &config.group) {
            groups.remove(primary_group);
        }
        let inspection = inspect_user(&name, config.uid)?;
        if platform == Platform::Macos
            && config.state == AccountState::Present
            && config.uid.is_none()
            && matches!(inspection, UserInspection::Missing)
        {
            bail!(
                "bootstrap user '{name}' needs uid to be created on macOS, where mise does not choose IDs"
            );
        }
        let create_home = config.create_home.unwrap_or(match platform {
            Platform::Linux => !config.system,
            Platform::Macos => config.home.is_some(),
        });
        // Lines that name the current or the declared UID count as the
        // user's; they differ before a renumbering.
        let mut uids = vec![];
        if let UserInspection::Present { uid, .. } = &inspection {
            uids.push(*uid);
        }
        uids.extend(config.uid.filter(|uid| !uids.contains(uid)));
        let mut declared_ids = vec![];
        for (kind, range) in [
            (subordinate_ids::Kind::Uid, config.subuids),
            (subordinate_ids::Kind::Gid, config.subgids),
        ] {
            let Some(range) = range else {
                continue;
            };
            let desired = subordinate_ids::validate(&name, kind, range)?;
            declared_ids.push(subordinate_ids::Declared {
                kind,
                desired,
                inspection: subordinate_ids::Inspection::new(
                    &subordinate_ids::read(kind)?,
                    &name,
                    &uids,
                    desired,
                ),
            });
        }
        Ok(Self {
            name,
            state: config.state,
            uid: config.uid,
            group: config.group,
            groups,
            exclusive_groups: config.exclusive_groups,
            home: config.home,
            shell: config.shell,
            comment: config.comment,
            system: config.system,
            create_home,
            move_home: config.move_home,
            remove_home: config.remove_home,
            hidden: config.hidden,
            subordinate_ids: declared_ids,
            linger: config.linger,
            primary_gid: None,
            nonlocal_groups: vec![],
            platform,
            inspection,
        })
    }

    pub(crate) fn plan(&self) -> ResourcePlan {
        let mut plan = self.plan_fields();
        // The helper writes only to the local node: it needs the primary
        // group's GID from there and adds users only to local groups. A create
        // or update that names another group would fail there; say so now.
        let mut nonlocal: Vec<&String> = vec![];
        if self.platform == Platform::Macos
            && self.primary_gid.is_none()
            && let Some(group) = &self.group
        {
            nonlocal.push(group);
        }
        nonlocal.extend(&self.nonlocal_groups);
        if !nonlocal.is_empty()
            && matches!(plan.action, ResourceAction::Create | ResourceAction::Update)
        {
            let names = nonlocal
                .iter()
                .map(|group| format!("group '{group}'"))
                .collect::<Vec<_>>()
                .join(", ");
            let verb = if nonlocal.len() == 1 { "is" } else { "are" };
            plan.current = format!(
                "{}; {names} {verb} not in the local directory node",
                plan.current
            );
            plan.action = ResourceAction::Unknown;
        }
        plan
    }

    fn plan_fields(&self) -> ResourcePlan {
        let id = ResourceId::new("user", &self.name);
        let desired = self.desired();
        match (&self.inspection, self.state) {
            (UserInspection::Missing, AccountState::Absent) => {
                ResourcePlan::new(id, "absent", desired, ResourceAction::Noop)
            }
            (UserInspection::Missing, AccountState::Present) => {
                match self.subordinate_id_conflicts() {
                    Some(conflicts) => ResourcePlan::new(
                        id,
                        format!("absent; {conflicts}"),
                        desired,
                        ResourceAction::Unknown,
                    ),
                    None => ResourcePlan::new(
                        id,
                        format!("absent{}", self.subordinate_id_handovers()),
                        desired,
                        ResourceAction::Create,
                    ),
                }
            }
            (UserInspection::Present { uid, .. }, AccountState::Absent)
                if *uid == 0 || *uid == invoking_uid() =>
            {
                ResourcePlan::new(
                    id,
                    format!("present uid {uid}"),
                    desired,
                    ResourceAction::Unknown,
                )
            }
            (UserInspection::Present { uid, .. }, AccountState::Absent) => ResourcePlan::new(
                id,
                format!("present uid {uid}"),
                desired,
                ResourceAction::Remove,
            ),
            (
                UserInspection::Present {
                    uid,
                    desired_uid_owner,
                    primary_group,
                    groups,
                    home,
                    shell,
                    comment,
                    hidden,
                    linger,
                },
                AccountState::Present,
            ) => {
                if let Some(owner) = desired_uid_owner {
                    return ResourcePlan::new(
                        id,
                        format!("present uid {uid}; desired uid belongs to {owner}"),
                        desired,
                        ResourceAction::Unknown,
                    );
                }
                let groups_match = self.groups.as_ref().is_none_or(|desired| {
                    if self.exclusive_groups {
                        desired == groups
                    } else {
                        desired.is_subset(groups)
                    }
                });
                let matches = self.uid.is_none_or(|desired| desired == *uid)
                    && self.group.as_ref() == Some(primary_group)
                    && groups_match
                    && self.home.as_ref().is_none_or(|desired| desired == home)
                    && self.shell.as_ref().is_none_or(|desired| desired == shell)
                    && self
                        .comment
                        .as_ref()
                        .is_none_or(|desired| desired == comment)
                    && self.hidden.is_none_or(|desired| desired == *hidden)
                    && self.linger.is_none_or(|desired| linger.converged(desired))
                    && self
                        .subordinate_ids
                        .iter()
                        .all(subordinate_ids::Declared::converged);
                // macOS has no usermod to re-own a user's files under a new
                // UID, so mise never renumbers an existing macOS user.
                let renumber_on_macos = self.platform == Platform::Macos
                    && self.uid.is_some_and(|desired| desired != *uid);
                let action = if matches {
                    ResourceAction::Noop
                } else if *uid == 0 || renumber_on_macos {
                    ResourceAction::Unknown
                } else {
                    ResourceAction::Update
                };
                let mut current = describe_user(*uid, primary_group, groups, home, shell, comment);
                if self.platform == Platform::Macos {
                    current.push_str(&format!("; hidden {hidden}"));
                }
                if self.linger.is_some() {
                    current.push_str(&format!("; linger {linger}"));
                }
                for declared in &self.subordinate_ids {
                    current.push_str(&format!(
                        "; {} {}",
                        declared.kind.key(),
                        declared.inspection.describe()
                    ));
                }
                if let Some(conflicts) = self.subordinate_id_conflicts() {
                    current.push_str(&format!("; {conflicts}"));
                    return ResourcePlan::new(id, current, desired, ResourceAction::Unknown);
                }
                current.push_str(&self.subordinate_id_handovers());
                if action == ResourceAction::Update && self.replaces_subordinate_ids() {
                    current.push_str(&format!(
                        "; changing its sub-IDs needs `podman system migrate` as {}",
                        self.name
                    ));
                }
                ResourcePlan::new(id, current, desired, action)
            }
            (UserInspection::IdCollision { uid, name }, AccountState::Present) => {
                ResourcePlan::new(
                    id,
                    format!("absent; uid {uid} belongs to {name}"),
                    desired,
                    ResourceAction::Unknown,
                )
            }
            (UserInspection::IdCollision { .. }, AccountState::Absent) => {
                ResourcePlan::new(id, "absent", desired, ResourceAction::Noop)
            }
            (UserInspection::NotLocal, _) => ResourcePlan::new(
                id,
                "present outside the local directory node, which mise does not edit",
                desired,
                ResourceAction::Unknown,
            ),
        }
    }

    /// Why declared sub-ID ranges cannot be applied, joined for a plan.
    fn subordinate_id_conflicts(&self) -> Option<String> {
        let renumbering = self.renumbering();
        let conflicts = self
            .subordinate_ids
            .iter()
            .filter_map(|declared| declared.blocker(renumbering))
            .collect::<Vec<_>>();
        (!conflicts.is_empty()).then(|| conflicts.join("; "))
    }

    /// Ranges this user takes over from users this run frees first, as plan
    /// text that starts with "; ".
    fn subordinate_id_handovers(&self) -> String {
        self.subordinate_ids
            .iter()
            .filter_map(subordinate_ids::Declared::handover)
            .map(|handover| format!("; {handover}"))
            .collect()
    }

    /// Whether applying this user drops its line holding `range` of `kind`.
    fn releases(&self, kind: subordinate_ids::Kind, range: IdRange) -> bool {
        match self.state {
            AccountState::Absent => self.plan().action == ResourceAction::Remove,
            AccountState::Present => {
                self.subordinate_ids
                    .iter()
                    .any(|declared| declared.kind == kind && !declared.desired.overlaps(range))
                    && self.plan().action != ResourceAction::Unknown
            }
        }
    }

    /// The users that must release a range before this one's step.
    fn released_by(&self) -> impl Iterator<Item = &str> {
        self.subordinate_ids
            .iter()
            .filter(|declared| declared.inspection.conflicts_released)
            .flat_map(|declared| &declared.inspection.conflicts)
            .map(|entry| entry.owner.as_str())
    }

    /// Whether an update changes the UID of an existing user.
    fn renumbering(&self) -> bool {
        match &self.inspection {
            UserInspection::Present { uid, .. } => self.uid.is_some_and(|desired| desired != *uid),
            _ => false,
        }
    }

    /// Whether applying replaces sub-ID ranges an existing user already has.
    /// Rootless container storage made under the old ranges keeps them until
    /// `podman system migrate`, which mise leaves to the user.
    fn replaces_subordinate_ids(&self) -> bool {
        matches!(self.inspection, UserInspection::Present { .. })
            && self
                .subordinate_ids
                .iter()
                .any(|declared| !declared.converged() && !declared.inspection.own.is_empty())
    }

    fn declared_subordinate_ids(&self) -> Vec<(subordinate_ids::Kind, IdRange)> {
        self.subordinate_ids
            .iter()
            .map(|declared| (declared.kind, declared.desired))
            .collect()
    }

    pub(crate) fn current_primary_group(&self) -> Option<&str> {
        match &self.inspection {
            UserInspection::Present { primary_group, .. } => Some(primary_group),
            UserInspection::Missing
            | UserInspection::IdCollision { .. }
            | UserInspection::NotLocal => None,
        }
    }

    fn desired(&self) -> String {
        if self.state == AccountState::Absent {
            return if self.remove_home {
                "absent; remove home".to_string()
            } else {
                "absent; preserve home".to_string()
            };
        }
        let mut parts = vec!["present".to_string()];
        if let Some(uid) = self.uid {
            parts.push(format!("uid {uid}"));
        }
        if let Some(group) = &self.group {
            parts.push(format!("group {group}"));
        }
        if let Some(groups) = &self.groups {
            parts.push(format!(
                "{} groups {}",
                if self.exclusive_groups {
                    "exact"
                } else {
                    "additional"
                },
                groups.iter().cloned().collect::<Vec<_>>().join(",")
            ));
        }
        if let Some(home) = &self.home {
            parts.push(format!("home {}", home.display()));
        }
        if let Some(shell) = &self.shell {
            parts.push(format!("shell {}", shell.display()));
        }
        if let Some(comment) = &self.comment {
            parts.push(format!("comment {comment}"));
        }
        if let Some(hidden) = self.hidden {
            parts.push(format!("hidden {hidden}"));
        }
        if let Some(linger) = self.linger {
            parts.push(format!("linger {linger}"));
        }
        for declared in &self.subordinate_ids {
            parts.push(format!("{} {}", declared.kind.key(), declared.desired));
        }
        parts.join("; ")
    }

    fn action(&self) -> Result<Option<AccountAction>> {
        match self.plan().action {
            ResourceAction::Noop => Ok(None),
            ResourceAction::Unknown => bail!(
                "refusing unsafe change to bootstrap user '{}'; inspect `mise bootstrap plan`",
                self.name
            ),
            ResourceAction::Create => Ok(Some(AccountAction::CreateUser {
                name: self.name.clone(),
                uid: self.uid,
                group: self
                    .group
                    .clone()
                    .expect("present user has a primary group"),
                groups: self
                    .groups
                    .as_ref()
                    .map(|groups| groups.iter().cloned().collect())
                    .unwrap_or_default(),
                home: self.home.clone(),
                shell: self.shell.clone(),
                comment: self.comment.clone(),
                system: self.system,
                create_home: self.create_home,
                primary_gid: self.primary_gid,
                hidden: self.hidden,
                subordinate_ids: self.declared_subordinate_ids(),
                defer_default_subordinate_ids: false,
                linger: self.linger,
            })),
            ResourceAction::Update => {
                let changed = self.changed_attributes();
                Ok(Some(AccountAction::UpdateUser {
                    name: self.name.clone(),
                    uid: self.update_uid(),
                    group: self
                        .group
                        .clone()
                        .expect("present user has a primary group"),
                    groups: self.update_groups(),
                    exclusive_groups: self.exclusive_groups,
                    home: changed.home,
                    shell: changed.shell,
                    comment: changed.comment,
                    move_home: self.move_home,
                    primary_gid: self.primary_gid,
                    keep_primary_group: matches!(
                        &self.inspection,
                        UserInspection::Present { primary_group, .. }
                            if self.group.as_ref() == Some(primary_group)
                    ),
                    hidden: changed.hidden,
                    subordinate_ids: self.declared_subordinate_ids(),
                    planned_uid: match &self.inspection {
                        UserInspection::Present { uid, .. } => self.uid.or(Some(*uid)),
                        _ => self.uid,
                    },
                    inspected_uid: match &self.inspection {
                        UserInspection::Present { uid, .. } => Some(*uid),
                        _ => None,
                    },
                    linger: self.linger.filter(|desired| match &self.inspection {
                        UserInspection::Present { linger, .. } => !linger.converged(*desired),
                        _ => true,
                    }),
                }))
            }
            ResourceAction::Remove => Ok(Some(AccountAction::RemoveUser {
                name: self.name.clone(),
                remove_home: self.remove_home,
                // `apply` sets this, since it depends on the declared groups.
                keep_group: false,
            })),
            ResourceAction::Run => unreachable!("accounts are never `run` resources"),
        }
    }

    /// The attributes an update writes. On macOS, only those that differ from
    /// the inspected user: each is a `dscl` write of its own, and macOS refuses
    /// one to NFSHomeDirectory from a LaunchDaemon even when the value stays the
    /// same, which would keep the others from ever being written. Linux passes
    /// every declared one to `usermod`, which skips those already set.
    fn changed_attributes(&self) -> UserAttributes {
        let mut changed = UserAttributes {
            home: self.home.clone(),
            shell: self.shell.clone(),
            comment: self.comment.clone(),
            hidden: self.hidden,
        };
        if self.platform == Platform::Macos
            && let UserInspection::Present {
                home,
                shell,
                comment,
                hidden,
                ..
            } = &self.inspection
        {
            changed.home.take_if(|desired| desired == home);
            changed.shell.take_if(|desired| desired == shell);
            changed.comment.take_if(|desired| desired == comment);
            changed.hidden.take_if(|desired| desired == hidden);
        }
        changed
    }

    /// Supplementary groups for an update: every declared group. Linux passes
    /// them to `usermod`; on macOS the helper adds only the ones the user is
    /// missing when it runs, since memberships may change after planning.
    fn update_groups(&self) -> Option<Vec<String>> {
        Some(self.groups.as_ref()?.iter().cloned().collect())
    }

    /// The UID an update carries: the declared one, which on Linux renumbers
    /// the user. On macOS, which never renumbers, it is the user's current UID
    /// when none is declared, so the helper can check right before writing
    /// that the name still belongs to the account mise planned for.
    fn update_uid(&self) -> Option<u32> {
        match (&self.inspection, self.platform) {
            (UserInspection::Present { uid, .. }, Platform::Macos) => self.uid.or(Some(*uid)),
            _ => self.uid,
        }
    }
}

fn validate_user_for_platform(
    platform: Platform,
    name: &str,
    config: &UserTomlConfig,
) -> Result<()> {
    match platform {
        Platform::Linux => {
            if config.hidden.is_some() {
                bail!("bootstrap user '{name}' sets hidden, which only applies on macOS");
            }
        }
        Platform::Macos => {
            for (set, field) in [
                (config.system, "system"),
                (config.exclusive_groups, "exclusive_groups"),
                (config.move_home, "move_home"),
                (config.remove_home, "remove_home"),
            ] {
                if set {
                    bail!(
                        "bootstrap user '{name}' sets {field}, which mise does not support on macOS"
                    );
                }
            }
            if config.create_home == Some(true) && config.home.is_none() {
                bail!("bootstrap user '{name}' sets create_home without home");
            }
            for (set, field) in [
                (config.subuids.is_some(), "subuids"),
                (config.subgids.is_some(), "subgids"),
            ] {
                if set {
                    bail!(
                        "bootstrap user '{name}' sets {field}, which only applies on Linux: macOS has no /etc/subuid or /etc/subgid"
                    );
                }
            }
            if config.linger.is_some() {
                bail!(
                    "bootstrap user '{name}' sets linger, which only applies on Linux: macOS has no systemd"
                );
            }
        }
    }
    Ok(())
}

fn validate_requests(groups: &[GroupRequest], users: &[UserRequest]) -> Result<()> {
    // Each request checks its ID against the account database on its own,
    // so two new accounts could otherwise both claim the same free ID.
    let mut gids = IndexMap::new();
    for group in groups
        .iter()
        .filter(|group| group.state == AccountState::Present)
    {
        if let Some(gid) = group.gid
            && let Some(other) = gids.insert(gid, group.name.as_str())
        {
            bail!(
                "bootstrap groups '{other}' and '{}' both declare gid {gid}",
                group.name
            );
        }
    }
    let mut uids = IndexMap::new();
    for user in users
        .iter()
        .filter(|user| user.state == AccountState::Present)
    {
        if let Some(uid) = user.uid
            && let Some(other) = uids.insert(uid, user.name.as_str())
        {
            bail!(
                "bootstrap users '{other}' and '{}' both declare uid {uid}",
                user.name
            );
        }
    }
    let present = users
        .iter()
        .filter(|user| user.state == AccountState::Present)
        .collect::<Vec<_>>();
    for (i, user) in present.iter().enumerate() {
        for other in &present[i + 1..] {
            for mine in &user.subordinate_ids {
                if let Some(theirs) = other.subordinate_ids.iter().find(|theirs| {
                    theirs.kind == mine.kind && theirs.desired.overlaps(mine.desired)
                }) {
                    bail!(
                        "bootstrap users '{}' and '{}' declare overlapping {}: {} and {}",
                        user.name,
                        other.name,
                        mine.kind.key(),
                        mine.desired,
                        theirs.desired
                    );
                }
            }
        }
    }
    let managed_groups = groups
        .iter()
        .map(|group| (group.name.as_str(), group.state))
        .collect::<IndexMap<_, _>>();
    for user in users
        .iter()
        .filter(|user| user.state == AccountState::Present)
    {
        for group in user
            .group
            .iter()
            .chain(user.groups.iter().flat_map(|groups| groups.iter()))
        {
            match managed_groups.get(group.as_str()) {
                Some(AccountState::Absent) => bail!(
                    "bootstrap user '{}' requires group '{group}', but that group is absent",
                    user.name
                ),
                Some(AccountState::Present) => {}
                None if mise_util::unix_accounts::group_by_name(group)?.is_none() => bail!(
                    "bootstrap user '{}' requires undeclared group '{group}'",
                    user.name
                ),
                None => {}
            }
        }
    }
    Ok(())
}

fn inspect_user(name: &str, desired_uid: Option<u32>) -> Result<UserInspection> {
    let Some(user) = mise_util::unix_accounts::user_by_name(name)? else {
        return match desired_uid {
            Some(uid) => {
                match mise_util::unix_accounts::user_by_uid(nix::unistd::Uid::from_raw(uid))? {
                    Some(user) => Ok(UserInspection::IdCollision {
                        uid,
                        name: user.name,
                    }),
                    None => Ok(UserInspection::Missing),
                }
            }
            None => Ok(UserInspection::Missing),
        };
    };
    let primary_group = mise_util::unix_accounts::group_by_gid(user.gid)?
        .map(|group| group.name)
        .unwrap_or_else(|| format!("#{}", user.gid.as_raw()));
    let mut groups = supplementary_groups(name, user.gid)?;
    // macOS groups can also list a member whose primary group they are.
    groups.remove(&primary_group);
    let Some(hidden) = inspect_hidden(name)? else {
        return Ok(UserInspection::NotLocal);
    };
    let uid = user.uid.as_raw();
    let desired_uid_owner = match desired_uid.filter(|desired| *desired != uid) {
        Some(desired) => {
            mise_util::unix_accounts::user_by_uid(nix::unistd::Uid::from_raw(desired))?
                .map(|user| user.name)
        }
        None => None,
    };
    Ok(UserInspection::Present {
        uid,
        desired_uid_owner,
        primary_group,
        groups,
        home: user.dir,
        shell: user.shell,
        comment: user.gecos.to_string_lossy().into_owned(),
        hidden,
        linger: lingering(uid, lingers_in(Path::new(LINGER_DIR), name), || {
            user_manager_stopped(uid)
        }),
    })
}

/// How a user lingers. mise changes nothing about UID 0, so a manager it would
/// have to start is no reason to refuse a root that already lingers.
fn lingering(uid: u32, lingers: bool, manager_stopped: impl FnOnce() -> bool) -> Lingering {
    if !lingers {
        Lingering::Off
    } else if uid != 0 && manager_stopped() {
        Lingering::Stopped
    } else {
        Lingering::On
    }
}

/// Whether systemd-logind, which keeps an empty file per lingering user in
/// `dir`, lists the user. `loginctl show-user` has no answer for one that is
/// not logged in, and needs logind to be running.
fn lingers_in(dir: &Path, name: &str) -> bool {
    dir.join(name).exists()
}

/// Whether `systemctl is-active` names a state in which the manager takes no
/// units: one on its way up or down is not ready either, and starting it waits
/// until it is.
fn is_stopped_state(state: &[u8]) -> bool {
    matches!(
        state,
        b"inactive" | b"failed" | b"activating" | b"deactivating"
    )
}

/// Whether systemd says that the manager of `uid` is not running. Any user may
/// ask. Without an answer, as where systemd does not run, it is not known to
/// have stopped.
fn user_manager_stopped(uid: u32) -> bool {
    let Some(systemctl) = account_program("systemctl") else {
        return false;
    };
    Command::new(systemctl)
        .args(["is-active", &format!("user@{uid}.service")])
        .output()
        .is_ok_and(|output| is_stopped_state(output.stdout.trim_ascii()))
}

#[cfg(target_os = "linux")]
fn supplementary_groups(name: &str, primary_gid: nix::unistd::Gid) -> Result<BTreeSet<String>> {
    let c_name = CString::new(name).wrap_err("bootstrap username contains a NUL byte")?;
    let mut groups = BTreeSet::new();
    for gid in nix::unistd::getgrouplist(&c_name, primary_gid)? {
        if gid == primary_gid {
            continue;
        }
        groups.insert(
            mise_util::unix_accounts::group_by_gid(gid)?
                .map(|group| group.name)
                .unwrap_or_else(|| format!("#{}", gid.as_raw())),
        );
    }
    Ok(groups)
}

/// The groups that list the user in their GroupMembership. macOS also counts
/// implicit memberships such as `everyone` and `localaccounts`, which nobody
/// can add or remove, so mise compares only the explicit ones.
#[cfg(target_os = "macos")]
fn supplementary_groups(name: &str, _primary_gid: nix::unistd::Gid) -> Result<BTreeSet<String>> {
    Ok(DsclDirectory.memberships(name)?.into_iter().collect())
}

/// Whether the user is hidden, or None on macOS when the local node has no
/// record of a user that resolves elsewhere.
fn inspect_hidden(name: &str) -> Result<Option<bool>> {
    if !cfg!(target_os = "macos") {
        return Ok(Some(false));
    }
    let Some(output) = dscl_read_record(&format!("/Users/{name}"), "IsHidden")? else {
        return Ok(None);
    };
    Ok(Some(parse_dscl_attribute(&output, "IsHidden").is_some_and(
        |value| matches!(value.to_ascii_lowercase().as_str(), "1" | "yes" | "true"),
    )))
}

fn invoking_uid() -> u32 {
    invoking_uid_from(
        nix::unistd::geteuid().as_raw(),
        mise_util::env::var("SUDO_UID").ok().as_deref(),
    )
}

fn invoking_uid_from(euid: u32, sudo_uid: Option<&str>) -> u32 {
    if euid == 0
        && let Some(uid) = sudo_uid.and_then(|uid| uid.parse::<u32>().ok())
        && uid != 0
    {
        return uid;
    }
    euid
}

fn describe_user(
    uid: u32,
    primary_group: &str,
    groups: &BTreeSet<String>,
    home: &std::path::Path,
    shell: &std::path::Path,
    comment: &str,
) -> String {
    format!(
        "present uid {uid}; group {primary_group}; groups {}; home {}; shell {}; comment {comment}",
        groups.iter().cloned().collect::<Vec<_>>().join(","),
        home.display(),
        shell.display()
    )
}

fn validate_name(kind: &str, name: &str) -> Result<()> {
    if !is_valid_name(name, false) {
        bail!(
            "invalid bootstrap {kind} name '{name}': use at most 32 ASCII letters, digits, '_' or '-', with an optional trailing '$'"
        );
    }
    Ok(())
}

/// A group a user names in `group` or `groups`. It may also be an existing
/// group that mise does not create, so dots are allowed, as in macOS groups
/// such as `com.apple.access_ssh`.
fn validate_group_reference(name: &str) -> Result<()> {
    if !is_valid_name(name, true) {
        bail!(
            "invalid bootstrap group name '{name}': use at most 32 ASCII letters, digits, '_', '-' or '.', with an optional trailing '$'"
        );
    }
    Ok(())
}

fn is_valid_name(name: &str, allow_dot: bool) -> bool {
    let base = name.strip_suffix('$').unwrap_or(name);
    let mut characters = base.chars();
    !name.is_empty()
        && name.len() <= 32
        && characters
            .next()
            .is_some_and(|character| character == '_' || character.is_ascii_alphabetic())
        && characters.all(|character| {
            character == '_'
                || character == '-'
                || (allow_dot && character == '.')
                || character.is_ascii_digit()
                || character.is_ascii_alphabetic()
        })
}

fn validate_account_path(name: &str, field: &str, path: &std::path::Path) -> Result<()> {
    if !path.is_absolute() {
        bail!("bootstrap user '{name}' {field} must be an absolute path");
    }
    // A `..` makes the path name a different directory than it appears to,
    // and the home's parent would then be the home itself.
    if path
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        bail!("bootstrap user '{name}' {field} must not contain '..'");
    }
    if path
        .to_string_lossy()
        .chars()
        .any(|character| character == ':' || character == '\n' || character == '\r')
    {
        bail!("bootstrap user '{name}' {field} must not contain ':', CR, or LF");
    }
    Ok(())
}

/// The order users are applied in: as declared, except that users removed to
/// free a sub-ID range for another go first, and a user that releases a
/// range goes before the user that takes it over. Other removals come last.
/// New users' default sub-ID ranges wait until the end of the plan (see
/// `defer_default_subordinate_ids`), so the order cannot hand one a range
/// that another user declares.
fn user_order(users: &[UserRequest]) -> Vec<&UserRequest> {
    let mut remaining = users
        .iter()
        .filter(|user| user.state == AccountState::Present)
        .collect::<Vec<_>>();
    let mut order = vec![];
    while !remaining.is_empty() {
        // Releases never form a cycle, so some user always waits for none.
        let next = remaining
            .iter()
            .position(|user| {
                user.released_by()
                    .all(|owner| !remaining.iter().any(|other| other.name == owner))
            })
            .unwrap_or(0);
        order.push(remaining.remove(next));
    }
    order.extend(
        users
            .iter()
            .filter(|user| user.state == AccountState::Absent),
    );
    order
}

pub fn plans(requests: &AccountRequests) -> Vec<ResourcePlan> {
    requests
        .groups
        .iter()
        .map(GroupRequest::plan)
        .chain(requests.users.iter().map(UserRequest::plan))
        .collect()
}

pub fn apply(requests: &AccountRequests, dry_run: bool, yes: bool) -> Result<bool> {
    let mut actions = vec![];
    let mut unknown = vec![];
    for group in requests
        .groups
        .iter()
        .filter(|group| group.state == AccountState::Present)
    {
        collect_action(
            group.plan(),
            || group.action(),
            dry_run,
            &mut actions,
            &mut unknown,
        )?;
    }
    for user in user_order(&requests.users) {
        collect_action(
            user.plan(),
            || user.action(),
            dry_run,
            &mut actions,
            &mut unknown,
        )?;
    }
    for group in requests
        .groups
        .iter()
        .filter(|group| group.state == AccountState::Absent)
    {
        collect_action(
            group.plan(),
            || group.action(),
            dry_run,
            &mut actions,
            &mut unknown,
        )?;
    }
    keep_declared_groups(&mut actions, &requests.groups);
    // A plain `useradd` gives a new user default ranges from the free space,
    // which could take one that another user in this plan declares or frees.
    // So when the plan declares any, every new user gets its defaults last.
    if actions.iter().any(AccountAction::sets_subordinate_ids) {
        for action in &mut actions {
            if let AccountAction::CreateUser {
                defer_default_subordinate_ids,
                ..
            } = action
            {
                *defer_default_subordinate_ids = true;
            }
        }
    }
    if dry_run {
        let has_unknown = !unknown.is_empty();
        for action in &actions {
            miseprintln!("would {}", action.description());
        }
        for resource in unknown {
            warn!(
                "would not change {}: current {}, desired {} (manual action required)",
                resource.id, resource.current, resource.desired
            );
        }
        if actions.is_empty() && !has_unknown {
            info!("accounts: already converged");
        }
        return Ok(true);
    }
    if actions.is_empty() {
        info!("accounts: already converged");
        return Ok(true);
    }
    if mise_ui::prompt::should_ask(yes)
        && !mise_ui::prompt::confirm(format!("accounts: apply {} change(s)?", actions.len()))?
            .is_yes()
    {
        info!("accounts: skipped");
        return Ok(false);
    }
    run_privileged(actions)?;
    info!("accounts: applied changes");
    Ok(true)
}

/// Mark each removal of a user whose name is also that of a group declared
/// present, which `userdel` would otherwise remove along with the user.
fn keep_declared_groups(actions: &mut [AccountAction], groups: &[GroupRequest]) {
    for action in actions {
        if let AccountAction::RemoveUser {
            name, keep_group, ..
        } = action
        {
            *keep_group = groups
                .iter()
                .any(|group| group.state == AccountState::Present && group.name == *name);
        }
    }
}

impl HeldLinger {
    pub fn is_empty(&self) -> bool {
        self.users.is_empty()
    }

    /// Turn lingering off for the held users, except those removed since. They
    /// stay held until that is done, so that an error still names those left.
    pub fn turn_off(mut self, yes: bool) -> Result<()> {
        let mut actions = vec![];
        for LingerOff { name, uid } in &self.users {
            if mise_util::unix_accounts::user_by_name(name)?.is_some() {
                actions.push(AccountAction::DisableLinger {
                    name: name.clone(),
                    uid: *uid,
                });
            }
        }
        if actions.is_empty() {
            self.users.clear();
            return Ok(());
        }
        if mise_ui::prompt::should_ask(yes)
            && !mise_ui::prompt::confirm(format!(
                "accounts: turn lingering off for {} user(s)?",
                actions.len()
            ))?
            .is_yes()
        {
            info!("accounts: lingering left on");
            self.users.clear();
            return Ok(());
        }
        run_privileged(actions)?;
        self.users.clear();
        Ok(())
    }

    /// What to say about the held users that `linger_dir` still lists.
    fn still_on(&self, linger_dir: &Path) -> Option<String> {
        let names: Vec<_> = self
            .users
            .iter()
            .map(|user| user.name.as_str())
            .filter(|name| lingers_in(linger_dir, name))
            .collect();
        (!names.is_empty()).then(|| {
            format!(
                "accounts: lingering is still on for {}; a `mise bootstrap` that completes turns it off",
                names.join(", ")
            )
        })
    }
}

/// The run ended early, so say what it left undone.
impl Drop for HeldLinger {
    fn drop(&mut self) {
        if let Some(message) = self.still_on(Path::new(LINGER_DIR)) {
            warn!("{message}");
        }
    }
}

fn run_privileged(actions: Vec<AccountAction>) -> Result<()> {
    let input = serde_json::to_vec(&AccountPlan {
        platform: Platform::current(),
        actions,
    })?;
    let executable = std::env::current_exe()?.to_string_lossy().to_string();
    crate::sudo::run_with_input(
        &executable,
        &[
            "--no-config".to_string(),
            "--no-env".to_string(),
            "--no-hooks".to_string(),
            "bootstrap".to_string(),
            "__apply-account-plan".to_string(),
        ],
        &input,
    )
}

fn collect_action<F>(
    plan: ResourcePlan,
    action: F,
    dry_run: bool,
    actions: &mut Vec<AccountAction>,
    unknown: &mut Vec<ResourcePlan>,
) -> Result<()>
where
    F: FnOnce() -> Result<Option<AccountAction>>,
{
    if dry_run && plan.action == ResourceAction::Unknown {
        unknown.push(plan);
        return Ok(());
    }
    if let Some(action) = action()? {
        actions.push(action);
    }
    Ok(())
}

pub fn apply_privileged_plan_from_stdin() -> Result<()> {
    let plan: AccountPlan = serde_json::from_reader(std::io::stdin().lock())?;
    if plan.platform != Platform::current() {
        bail!("account plan is for {:?}, not this host", plan.platform);
    }
    // Hold a lock while checking and writing, so two runs of mise cannot both
    // see an ID as free and then both write it. On Linux, shadow-utils guards
    // UIDs and GIDs itself, but not a sub-ID range between mise's overlap
    // check and its usermod call.
    // Every Linux run takes it, since a plain `useradd` also writes a
    // default range.
    let _lock = mise_util::lock_file::LockFile::at(Path::new(ACCOUNTS_LOCK)).lock()?;
    let result = match plan.platform {
        Platform::Linux => apply_linux_plan(plan.actions),
        Platform::Macos => plan.actions.into_iter().try_for_each(|action| {
            let mut wrote_record = false;
            let mut new_home = None;
            let result = action
                .clone()
                .macos_steps(&DsclDirectory)
                .and_then(|steps| {
                    steps.into_iter().try_for_each(|step| {
                        let is_record = matches!(step, AccountStep::Run { .. });
                        let created = step.run_tracking_home()?;
                        wrote_record |= is_record;
                        new_home = new_home.take().or(created);
                        Ok(())
                    })
                });
            match result {
                Err(error) if wrote_record || new_home.is_some() => {
                    let problems = undo_failed_macos_create(&action, wrote_record, new_home);
                    if problems.is_empty() {
                        Err(error)
                    } else {
                        Err(error.wrap_err(format!(
                            "{}, and undoing it left work to do by hand: {}",
                            action.description(),
                            problems.join("; ")
                        )))
                    }
                }
                result => result,
            }
        }),
    };
    if plan.platform == Platform::Macos {
        // Later parts of this run, such as files owned by a new account, look
        // the account up by name; do not let a cached miss answer them.
        if let Err(error) = run_account_command("dscacheutil", &["-flushcache".to_string()]) {
            warn!("failed to flush the Directory Services cache: {error}");
        }
    }
    result
}

/// Run a Linux plan in passes. Every account command runs first, so a
/// new user exists before an old one whose range it takes is removed. The
/// sub-ID changes follow in plan order, which puts each user that releases a
/// range before the one taking it over. New users' default ranges come last,
/// and run even when something before them failed: the users created before
/// it have none, and a later run would not add them, since mise does not
/// manage ranges a user does not declare. Lingering is last of all, and only
/// when the rest succeeded, since it starts the user's units, which may run
/// containers that need the user's sub-IDs.
fn apply_linux_plan(actions: Vec<AccountAction>) -> Result<()> {
    let mut passes = linux_passes(actions);
    // Defaults also stay off every range held when the run began, which a
    // move or a removal in it may free: its former owner may still need to
    // migrate off it.
    if !passes.defaults.is_empty() {
        let held = [subordinate_ids::Kind::Uid, subordinate_ids::Kind::Gid]
            .into_iter()
            .map(|kind| {
                Ok(subordinate_ids::read(kind)?
                    .into_iter()
                    .map(move |entry| (kind, entry.range)))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        for (_, step) in &mut passes.defaults {
            if let AccountStep::DefaultSubordinateIds { reserved, .. } = step {
                reserved.extend(held.iter().copied());
            }
        }
    }
    // The `useradd` commands that created their user, judged by exit status
    // alone: looking the name up races with other tools that add accounts.
    let mut created = BTreeSet::new();
    let result = passes
        .commands
        .into_iter()
        .enumerate()
        .try_for_each(|(index, step)| {
            let result = step.run();
            if useradd_wrote_account(&result, account_command_exit_code) {
                created.insert(index);
            }
            result
        })
        .and_then(|()| passes.ranges.into_iter().try_for_each(AccountStep::run));
    let defaults = passes
        .defaults
        .into_iter()
        .filter(|(command, _)| created.contains(command))
        .map(|(_, step)| step.run())
        .fold(Ok(()), Result::and);
    match (result, defaults) {
        (Err(error), Err(defaults)) => Err(error.wrap_err(format!(
            "giving new users default sub-IDs also failed: {defaults}"
        ))),
        (result, defaults) => result.and(defaults),
    }?;
    passes.linger.into_iter().try_for_each(AccountStep::run)
}

/// A Linux plan's steps, each pass in plan order.
#[derive(Debug, Default)]
struct LinuxPasses {
    /// The account commands.
    commands: Vec<AccountStep>,
    /// The declared sub-ID changes.
    ranges: Vec<AccountStep>,
    /// New users' default sub-IDs, each with the index in `commands` of the
    /// `useradd` that creates the user, and with every declared range
    /// reserved.
    defaults: Vec<(usize, AccountStep)>,
    /// The lingering changes.
    linger: Vec<AccountStep>,
}

fn linux_passes(actions: Vec<AccountAction>) -> LinuxPasses {
    let mut passes = LinuxPasses::default();
    for action in actions {
        let command = passes.commands.len();
        for step in action.linux_steps() {
            match step {
                AccountStep::SubordinateIds { .. } => passes.ranges.push(step),
                AccountStep::DefaultSubordinateIds { .. } => passes.defaults.push((command, step)),
                AccountStep::Linger { .. } => passes.linger.push(step),
                _ => passes.commands.push(step),
            }
        }
    }
    let declared = passes
        .ranges
        .iter()
        .flat_map(|step| match step {
            AccountStep::SubordinateIds { ranges, .. } => ranges.clone(),
            _ => vec![],
        })
        .collect::<Vec<_>>();
    for (_, step) in &mut passes.defaults {
        if let AccountStep::DefaultSubordinateIds { reserved, .. } = step {
            reserved.clone_from(&declared);
        }
    }
    passes
}

impl AccountAction {
    fn sets_subordinate_ids(&self) -> bool {
        match self {
            Self::CreateUser {
                subordinate_ids, ..
            }
            | Self::UpdateUser {
                subordinate_ids, ..
            } => !subordinate_ids.is_empty(),
            _ => false,
        }
    }

    fn description(&self) -> String {
        match self {
            Self::CreateGroup { name, .. } => format!("create group {name}"),
            Self::UpdateGroup { name, .. } => format!("update group {name}"),
            Self::RemoveGroup { name } => format!("remove group {name}"),
            Self::CreateUser { name, .. } => format!("create user {name}"),
            Self::UpdateUser { name, .. } => format!("update user {name}"),
            Self::DisableLinger { name, .. } => format!("turn lingering off for user {name}"),
            Self::RemoveUser {
                name, remove_home, ..
            } => format!(
                "remove user {name}{}",
                if *remove_home { " and home" } else { "" }
            ),
        }
    }

    /// The shadow-utils commands for this action: the account command, then
    /// for a user with `subuids` or `subgids`, the step that sets them, which
    /// must follow `useradd` since that may give a new user default ranges,
    /// and last the lingering change.
    fn linux_steps(self) -> Vec<AccountStep> {
        if let Self::DisableLinger { name, uid } = self {
            return vec![
                AccountStep::CheckUid {
                    user: name.clone(),
                    uid,
                },
                AccountStep::Linger {
                    user: name,
                    enable: false,
                },
            ];
        }
        let linger = match &self {
            Self::CreateUser {
                name,
                linger: Some(enable),
                ..
            }
            | Self::UpdateUser {
                name,
                linger: Some(enable),
                ..
            } => Some(AccountStep::Linger {
                user: name.clone(),
                enable: *enable,
            }),
            _ => None,
        };
        let ranges = match &self {
            Self::CreateUser {
                name,
                subordinate_ids,
                uid,
                ..
            }
            | Self::UpdateUser {
                name,
                subordinate_ids,
                planned_uid: uid,
                ..
            } if !subordinate_ids.is_empty() => Some(AccountStep::SubordinateIds {
                user: name.clone(),
                uid: *uid,
                ranges: subordinate_ids.clone(),
            }),
            _ => None,
        };
        let defaults = match &self {
            Self::CreateUser {
                name,
                subordinate_ids,
                system: false,
                defer_default_subordinate_ids: true,
                ..
            } => {
                let kinds = [subordinate_ids::Kind::Uid, subordinate_ids::Kind::Gid]
                    .into_iter()
                    .filter(|kind| !subordinate_ids.iter().any(|(declared, _)| declared == kind))
                    .collect::<Vec<_>>();
                (!kinds.is_empty()).then(|| AccountStep::DefaultSubordinateIds {
                    user: name.clone(),
                    kinds,
                    reserved: vec![],
                })
            }
            _ => None,
        };
        let check = match &self {
            Self::UpdateUser {
                name,
                subordinate_ids,
                inspected_uid: Some(uid),
                ..
            } if !subordinate_ids.is_empty() => Some(AccountStep::CheckUid {
                user: name.clone(),
                uid: *uid,
            }),
            _ => None,
        };
        check
            .into_iter()
            .chain(std::iter::once(self.linux_step()))
            .chain(ranges)
            .chain(defaults)
            .chain(linger)
            .collect()
    }

    fn linux_step(self) -> AccountStep {
        let (program, args) = match self {
            Self::CreateGroup { name, gid, system } => {
                let mut args = vec![];
                if system {
                    args.push("--system".to_string());
                }
                if let Some(gid) = gid {
                    args.extend(["--gid".to_string(), gid.to_string()]);
                }
                args.push(name);
                ("groupadd", args)
            }
            Self::UpdateGroup { name, gid } => {
                ("groupmod", vec!["--gid".to_string(), gid.to_string(), name])
            }
            Self::RemoveGroup { name } => return AccountStep::RemoveGroup { name },
            Self::CreateUser {
                name,
                uid,
                group,
                groups,
                home,
                shell,
                comment,
                system,
                create_home,
                primary_gid: _,
                hidden: _,
                subordinate_ids,
                defer_default_subordinate_ids,
                linger: _,
            } => {
                let mut args = vec![];
                // Skip useradd's default range of each declared kind, or of
                // both when mise gives the defaults itself at the end; the
                // step after this one adds the declared range instead.
                for kind in [subordinate_ids::Kind::Uid, subordinate_ids::Kind::Gid] {
                    if defer_default_subordinate_ids
                        || subordinate_ids
                            .iter()
                            .any(|(declared, _)| *declared == kind)
                    {
                        args.extend(["-K".to_string(), format!("{}=0", kind.useradd_count_key())]);
                    }
                }
                if system {
                    args.push("--system".to_string());
                }
                if let Some(uid) = uid {
                    args.extend(["--uid".to_string(), uid.to_string()]);
                }
                args.extend(["--gid".to_string(), group]);
                if !groups.is_empty() {
                    args.extend(["--groups".to_string(), groups.join(",")]);
                }
                if let Some(home) = home {
                    args.extend([
                        "--home-dir".to_string(),
                        home.to_string_lossy().into_owned(),
                    ]);
                }
                if let Some(shell) = shell {
                    args.extend(["--shell".to_string(), shell.to_string_lossy().into_owned()]);
                }
                if let Some(comment) = comment {
                    args.extend(["--comment".to_string(), comment]);
                }
                args.push(if create_home {
                    "--create-home".to_string()
                } else {
                    "--no-create-home".to_string()
                });
                args.push(name);
                ("useradd", args)
            }
            Self::UpdateUser {
                name,
                uid,
                group,
                groups,
                exclusive_groups,
                home,
                shell,
                comment,
                move_home,
                primary_gid: _,
                keep_primary_group: _,
                hidden: _,
                subordinate_ids: _,
                planned_uid: _,
                inspected_uid: _,
                linger: _,
            } => {
                let mut args = vec![];
                if let Some(uid) = uid {
                    args.extend(["--uid".to_string(), uid.to_string()]);
                }
                args.extend(["--gid".to_string(), group]);
                if let Some(groups) = groups
                    && (exclusive_groups || !groups.is_empty())
                {
                    if !exclusive_groups {
                        args.push("--append".to_string());
                    }
                    args.extend(["--groups".to_string(), groups.join(",")]);
                }
                if let Some(home) = home {
                    args.extend(["--home".to_string(), home.to_string_lossy().into_owned()]);
                    if move_home {
                        args.push("--move-home".to_string());
                    }
                }
                if let Some(shell) = shell {
                    args.extend(["--shell".to_string(), shell.to_string_lossy().into_owned()]);
                }
                if let Some(comment) = comment {
                    args.extend(["--comment".to_string(), comment]);
                }
                args.push(name);
                ("usermod", args)
            }
            Self::DisableLinger { name, .. } => {
                ("loginctl", vec!["disable-linger".to_string(), name])
            }
            Self::RemoveUser {
                name,
                remove_home,
                keep_group,
            } => {
                let mut args = vec![];
                if remove_home {
                    args.push("--remove".to_string());
                }
                args.push(name.clone());
                if keep_group {
                    return AccountStep::RemoveUserKeepGroup { name, args };
                }
                ("userdel", args)
            }
        };
        AccountStep::Run { program, args }
    }

    /// The `dscl` and `dseditgroup` calls for this action. Planning refuses
    /// what macOS cannot do (renumbering, `system`, `exclusive_groups`,
    /// `move_home`, `remove_home`), so those never reach here.
    fn macos_steps(self, directory: &dyn MacosDirectory) -> Result<Vec<AccountStep>> {
        let mut steps = vec![];
        match self {
            Self::CreateGroup { name, gid, .. } => {
                let gid = gid.ok_or_else(|| err!("bootstrap group '{name}' needs gid on macOS"))?;
                let record = format!("/Groups/{name}");
                check_new_record(directory, &record)?;
                check_free_id(directory, "/Groups", "PrimaryGroupID", gid, &name)?;
                steps.push(dscl(&["-create", &record]));
                steps.push(dscl(&[
                    "-create",
                    &record,
                    "PrimaryGroupID",
                    &gid.to_string(),
                ]));
                steps.push(dscl(&["-create", &record, "Password", "*"]));
            }
            Self::UpdateGroup { name, .. } => {
                bail!("refusing to renumber bootstrap group '{name}' on macOS")
            }
            Self::RemoveGroup { name } => {
                let users = directory.primary_group_users(&name)?;
                if !users.is_empty() {
                    bail!(
                        "refusing to remove group '{name}': it is the primary group of {}",
                        users.join(", ")
                    );
                }
                steps.push(dscl(&["-delete", &format!("/Groups/{name}")]));
            }
            Self::CreateUser {
                name,
                uid,
                group,
                groups,
                home,
                shell,
                comment,
                create_home,
                primary_gid,
                hidden,
                system: _,
                // Planning refuses sub-IDs and lingering on macOS.
                subordinate_ids: _,
                defer_default_subordinate_ids: _,
                linger: _,
            } => {
                let uid = uid.ok_or_else(|| err!("bootstrap user '{name}' needs uid on macOS"))?;
                let gid = primary_gid
                    .ok_or_else(|| err!("cannot find the GID of group '{group}' for '{name}'"))?;
                let record = format!("/Users/{name}");
                check_new_record(directory, &record)?;
                check_free_id(directory, "/Users", "UniqueID", uid, &name)?;
                check_primary_gid(directory, &name, &group, gid)?;
                check_local_groups(directory, &name, &groups)?;
                let home_path = home.clone().unwrap_or_else(|| PathBuf::from(MACOS_NO_HOME));
                // The home comes first: the plan compares only the home path
                // of an existing user, so a home that failed after the record
                // was written would never be created on a later run.
                if create_home && let Some(path) = &home {
                    steps.push(AccountStep::CreateHome {
                        path: path.clone(),
                        uid,
                        gid,
                    });
                }
                steps.push(dscl(&["-create", &record]));
                steps.push(dscl(&["-create", &record, "UniqueID", &uid.to_string()]));
                steps.push(dscl(&[
                    "-create",
                    &record,
                    "PrimaryGroupID",
                    &gid.to_string(),
                ]));
                steps.push(dscl(&[
                    "-create",
                    &record,
                    "NFSHomeDirectory",
                    &home_path.to_string_lossy(),
                ]));
                if let Some(shell) = shell {
                    steps.push(dscl(&[
                        "-create",
                        &record,
                        "UserShell",
                        &shell.to_string_lossy(),
                    ]));
                }
                if let Some(comment) = comment {
                    steps.push(dscl(&["-create", &record, "RealName", &comment]));
                }
                // No password: nobody can log in as the account, as with
                // `useradd`, which leaves it locked.
                steps.push(dscl(&["-create", &record, "Password", "*"]));
                if let Some(hidden) = hidden {
                    steps.push(dscl(&[
                        "-create",
                        &record,
                        "IsHidden",
                        hidden_value(hidden),
                    ]));
                }
                for group in groups {
                    steps.push(dseditgroup("-a", &name, &group));
                }
            }
            Self::UpdateUser {
                name,
                group,
                groups,
                home,
                shell,
                comment,
                primary_gid,
                keep_primary_group,
                hidden,
                uid,
                exclusive_groups: _,
                move_home: _,
                subordinate_ids: _,
                planned_uid: _,
                inspected_uid: _,
                linger: _,
            } => {
                let gid = primary_gid
                    .ok_or_else(|| err!("cannot find the GID of group '{group}' for '{name}'"))?;
                let mut groups = groups.unwrap_or_default();
                let record = format!("/Users/{name}");
                // `dscl -create` writes an attribute by creating the record
                // if needed, so a user deleted since planning would come back
                // without a UniqueID.
                if !directory.record_exists(&record)? {
                    bail!(
                        "user '{name}' was removed after mise planned this run; run mise bootstrap again"
                    );
                }
                // A user deleted and created again since planning has the
                // same name but is another account.
                if let Some(uid) = uid
                    && !directory
                        .id_holders("/Users", "UniqueID", uid)?
                        .contains(&name)
                {
                    bail!(
                        "user '{name}' no longer has UniqueID {uid}, so it was not changed; run mise bootstrap again"
                    );
                }
                check_primary_gid(directory, &name, &group, gid)?;
                check_local_groups(directory, &name, &groups)?;
                // Add only the memberships the user lacks now, not when the
                // run was planned.
                let current = directory.memberships(&name)?;
                groups.retain(|group| !current.contains(group));
                if !keep_primary_group {
                    steps.push(dscl(&[
                        "-create",
                        &record,
                        "PrimaryGroupID",
                        &gid.to_string(),
                    ]));
                }
                if let Some(home) = home {
                    steps.push(dscl(&[
                        "-create",
                        &record,
                        "NFSHomeDirectory",
                        &home.to_string_lossy(),
                    ]));
                }
                if let Some(shell) = shell {
                    steps.push(dscl(&[
                        "-create",
                        &record,
                        "UserShell",
                        &shell.to_string_lossy(),
                    ]));
                }
                if let Some(comment) = comment {
                    steps.push(dscl(&["-create", &record, "RealName", &comment]));
                }
                if let Some(hidden) = hidden {
                    steps.push(dscl(&[
                        "-create",
                        &record,
                        "IsHidden",
                        hidden_value(hidden),
                    ]));
                }
                for group in groups {
                    steps.push(dseditgroup("-a", &name, &group));
                }
            }
            Self::DisableLinger { name, .. } => {
                bail!("bootstrap user '{name}' cannot have lingering on macOS")
            }
            Self::RemoveUser {
                name, remove_home, ..
            } => {
                if remove_home {
                    bail!(
                        "bootstrap user '{name}' sets remove_home, which mise does not support on macOS"
                    );
                }
                // dscl leaves a deleted user's name in every GroupMembership.
                for group in directory.memberships(&name)? {
                    steps.push(dseditgroup("-d", &name, &group));
                }
                steps.push(dscl(&["-delete", &format!("/Users/{name}")]));
            }
        }
        Ok(steps)
    }
}

/// Undo a macOS create that failed partway, and return what could not be
/// undone. `dscl` writes a record one attribute at a time: remove a
/// half-created one, and any group memberships it gained, so the next run
/// creates it again instead of seeing an account that exists. Each step is
/// best effort, so a failed membership edit never keeps the record.
/// Memberships are looked up now, after the failure, so the groups this
/// attempt added are among them. A home this attempt created is removed if it
/// is still empty, so a retry with another UID does not accept a home owned by
/// this one.
fn undo_failed_macos_create(
    action: &AccountAction,
    wrote_record: bool,
    new_home: Option<CreatedHome>,
) -> Vec<String> {
    let mut problems = vec![];
    if wrote_record {
        for step in action.macos_rollback(&DsclDirectory, &mut problems) {
            let what = step.command_line();
            if let Err(error) = step.run() {
                problems.push(format!("{what} failed: {error}"));
            }
        }
    }
    if let Some(home) = new_home
        && let Err(error) = home.remove()
    {
        problems.push(format!(
            "home {} was left in place: {error}",
            home.path.display()
        ));
    }
    for problem in &problems {
        warn!("{problem}");
    }
    problems
}

impl AccountAction {
    /// The steps that undo a macOS create that failed partway: for a user,
    /// leave the groups it was already added to, then delete the record. They
    /// skip the checks of a normal removal, since the record is this run's
    /// own, and the record is deleted even when the membership lookup fails;
    /// that failure goes into `problems`, which the caller reports.
    fn macos_rollback(
        &self,
        directory: &dyn MacosDirectory,
        problems: &mut Vec<String>,
    ) -> Vec<AccountStep> {
        match self {
            Self::CreateGroup { name, .. } => vec![dscl(&["-delete", &format!("/Groups/{name}")])],
            Self::CreateUser { name, .. } => {
                let memberships = directory.memberships(name).unwrap_or_else(|error| {
                    problems.push(format!(
                        "could not list the groups that name '{name}', so some may still list it: {error}"
                    ));
                    vec![]
                });
                memberships
                    .iter()
                    .map(|group| dseditgroup("-d", name, group))
                    .chain([dscl(&["-delete", &format!("/Users/{name}")])])
                    .collect()
            }
            _ => vec![],
        }
    }
}

fn dscl(args: &[&str]) -> AccountStep {
    AccountStep::Run {
        program: "dscl",
        args: std::iter::once(".")
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect(),
    }
}

fn dseditgroup(operation: &str, user: &str, group: &str) -> AccountStep {
    AccountStep::Run {
        program: "dseditgroup",
        args: [
            "-o", "edit", "-n", ".", operation, user, "-t", "user", group,
        ]
        .map(str::to_string)
        .to_vec(),
    }
}

fn hidden_value(hidden: bool) -> &'static str {
    if hidden { "1" } else { "0" }
}

impl AccountStep {
    fn command_line(&self) -> String {
        match self {
            Self::Run { program, args } => format!("{program} {}", args.join(" ")),
            Self::RemoveGroup { name } => format!("groupdel {name}"),
            Self::RemoveUserKeepGroup { args, .. } => format!("userdel {}", args.join(" ")),
            Self::CreateHome { path, .. } => format!("creating home {}", path.display()),
            Self::CheckUid { user, uid } => format!("checking that {user} has UID {uid}"),
            Self::Linger { user, enable } => format!(
                "{} lingering for {user}",
                if *enable { "enabling" } else { "disabling" }
            ),
            Self::DefaultSubordinateIds { user, kinds, .. } => format!(
                "giving {user} default {}",
                kinds
                    .iter()
                    .map(|kind| kind.key())
                    .collect::<Vec<_>>()
                    .join(" and ")
            ),
            Self::SubordinateIds { user, ranges, .. } => format!(
                "setting {} for {user}",
                ranges
                    .iter()
                    .map(|(kind, range)| format!("{} {range}", kind.key()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    fn run(self) -> Result<()> {
        self.run_tracking_home().map(|_| ())
    }

    /// Run the step, and for a home this step itself created, return it so a
    /// failed create can remove it again.
    fn run_tracking_home(self) -> Result<Option<CreatedHome>> {
        match self {
            Self::Run { program, args } => run_account_command(program, &args).map(|()| None),
            Self::RemoveGroup { name } => {
                // Look now and not when planning, since an earlier step may
                // have removed it. Any failure of `groupdel` is still an error.
                if mise_util::unix_accounts::group_by_name(&name)?.is_none() {
                    info!("group {name} is already gone");
                    return Ok(None);
                }
                run_account_command("groupdel", &[name]).map(|()| None)
            }
            Self::RemoveUserKeepGroup { name, args } => {
                remove_user_keep_group(&name, &args, group_gid, run_account_command).map(|()| None)
            }
            Self::CreateHome { path, uid, gid } => create_home(&path, uid, gid),
            Self::CheckUid { user, uid } => {
                let actual = mise_util::unix_accounts::user_by_name(&user)?
                    .map(|account| account.uid.as_raw());
                if actual != Some(uid) {
                    bail!(
                        "refusing to update user {user}: it has {}, not UID {uid} as planned; run `mise bootstrap` again",
                        actual.map_or("no account".to_string(), |actual| format!("UID {actual}"))
                    );
                }
                Ok(None)
            }
            Self::Linger { user, enable } => set_linger(&user, enable).map(|()| None),
            Self::SubordinateIds { user, uid, ranges } => {
                subordinate_ids::apply(&user, uid, &ranges, &|args| {
                    run_account_command("usermod", args)
                })
                .map(|()| None)
            }
            Self::DefaultSubordinateIds {
                user,
                kinds,
                reserved,
            } => subordinate_ids::apply_defaults(&user, &kinds, &reserved, &|args| {
                run_account_command("usermod", args)
            })
            .map(|()| None),
        }
    }
}

/// A home directory that `create_home` made, with the device and inode it got,
/// so that cleanup never removes a directory that replaced it.
#[derive(Debug)]
struct CreatedHome {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl CreatedHome {
    /// Remove the home if it is still the directory created here and empty.
    fn remove(&self) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(&self.path)?;
        if !metadata.is_dir() || metadata.dev() != self.dev || metadata.ino() != self.ino {
            bail!("it was replaced after mise created it");
        }
        std::fs::remove_dir(&self.path)?;
        Ok(())
    }
}

/// Create a new user's home directory, mode 0700 and owned by the user, like
/// `useradd --create-home`. An existing directory is left as it is; anything
/// else at the path is an error.
/// Returns the home only when this call created it: `create_dir` fails if
/// something appeared at the path after the existence check.
fn create_home(path: &Path, uid: u32, gid: u32) -> Result<Option<CreatedHome>> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if std::fs::symlink_metadata(path).is_ok() {
        // Follow a symlink, so a home moved to another volume is accepted,
        // while a dangling link or a file is not.
        if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
            bail!("home {} exists and is not a directory", path.display());
        }
        info!("home directory {} already exists", path.display());
        return Ok(None);
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        bail!("home {} has no parent directory", path.display());
    };
    std::fs::create_dir_all(parent)?;
    // Create the home inside an open handle on its parent and open it from
    // there without following a link, then set its mode and owner through
    // that handle. Swapping the home, or any directory above it, for a
    // symlink after this point cannot redirect those changes: they land only
    // on the directory created here.
    let parent_dir = nix::fcntl::open(
        parent,
        nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_DIRECTORY | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .wrap_err_with(|| format!("could not open {}", parent.display()))?;
    nix::sys::stat::mkdirat(
        &parent_dir,
        name,
        nix::sys::stat::Mode::from_bits_truncate(0o700),
    )
    .wrap_err_with(|| format!("could not create home {}", path.display()))?;
    let opened = nix::fcntl::openat(
        &parent_dir,
        name,
        nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_DIRECTORY
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .map_err(std::io::Error::from)
    .map(std::fs::File::from)
    .and_then(|directory| directory.metadata().map(|metadata| (directory, metadata)));
    let (directory, metadata) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            // Do not leave a root-owned directory that the next run would
            // accept as an existing home. Removing relative to the parent
            // handle touches only an empty directory, never a symlink.
            if let Err(cleanup) =
                nix::unistd::unlinkat(&parent_dir, name, nix::unistd::UnlinkatFlags::RemoveDir)
            {
                warn!("could not remove {}: {cleanup}", path.display());
            }
            return Err(err!("could not open new home {}: {error}", path.display()));
        }
    };
    let created = CreatedHome {
        path: path.to_path_buf(),
        dev: metadata.dev(),
        ino: metadata.ino(),
    };
    let finish = directory
        .set_permissions(std::fs::Permissions::from_mode(0o700))
        .and_then(|()| std::os::unix::fs::fchown(&directory, Some(uid), Some(gid)));
    if let Err(error) = finish {
        // Do not leave a directory that the next run would accept as a home
        // it already set up.
        let _ = created.remove();
        return Err(error.into());
    }
    info!("created home directory {}", path.display());
    Ok(Some(created))
}

/// The local Directory Services node, read through `dscl`.
struct DsclDirectory;

impl MacosDirectory for DsclDirectory {
    fn primary_group_users(&self, group: &str) -> Result<Vec<String>> {
        let output = dscl_read(&["-read", &format!("/Groups/{group}"), "PrimaryGroupID"])?;
        let Some(gid) = parse_dscl_attribute(&output, "PrimaryGroupID") else {
            return Ok(vec![]);
        };
        let output = dscl_read(&["-search", "/Users", "PrimaryGroupID", &gid])?;
        Ok(parse_dscl_search(&output))
    }

    fn memberships(&self, user: &str) -> Result<Vec<String>> {
        let output = dscl_read(&["-search", "/Groups", "GroupMembership", user])?;
        Ok(parse_dscl_search(&output))
    }

    fn id_holders(&self, kind: &str, attribute: &str, id: u32) -> Result<Vec<String>> {
        let output = dscl_read(&["-search", kind, attribute, &id.to_string()])?;
        Ok(parse_dscl_search(&output))
    }

    fn record_exists(&self, path: &str) -> Result<bool> {
        Ok(dscl_read_record(path, "RecordName")?.is_some())
    }

    fn group_gid(&self, group: &str) -> Result<Option<u32>> {
        let Some(output) = dscl_read_record(&format!("/Groups/{group}"), "PrimaryGroupID")? else {
            return Ok(None);
        };
        parse_dscl_attribute(&output, "PrimaryGroupID")
            .map(|gid| {
                gid.parse()
                    .map_err(|_| err!("group '{group}' has an invalid PrimaryGroupID '{gid}'"))
            })
            .transpose()
    }
}

/// `dscl . -read path key`, or None when the local node has no record at
/// `path`. Any other failure is an error.
fn dscl_read_record(path: &str, key: &str) -> Result<Option<String>> {
    let output = Command::new("/usr/bin/dscl")
        .args([".", "-read", path, key])
        .stdin(std::process::Stdio::null())
        .output()?;
    if output.status.success() {
        return Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("eDSRecordNotFound") {
        return Ok(None);
    }
    bail!(
        "dscl . -read {path} {key} failed with {}: {}",
        output.status,
        stderr.trim()
    )
}

/// Run a read-only `dscl .` query. A missing key in `-read` and a `-search`
/// with no matches both succeed with nothing for the parsers below to match;
/// any failure, such as a missing record, is an error.
fn dscl_read(args: &[&str]) -> Result<String> {
    let output = Command::new("/usr/bin/dscl")
        .arg(".")
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()?;
    if !output.status.success() {
        bail!(
            "dscl . {} failed with {}: {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The value of a single-valued attribute in `dscl -read` output
/// (`Key: value`). Attributes outside Apple's standard set, such as
/// `IsHidden`, are printed as `dsAttrTypeNative:Key: value`.
fn parse_dscl_attribute(output: &str, key: &str) -> Option<String> {
    output.lines().find_map(|line| {
        line.strip_prefix("dsAttrTypeNative:")
            .unwrap_or(line)
            .strip_prefix(key)?
            .strip_prefix(':')
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

/// The record names in `dscl -search` output, where each match starts an
/// unindented line `name<TAB><TAB>Key = (` followed by indented values.
fn parse_dscl_search(output: &str) -> Vec<String> {
    output
        .lines()
        .filter(|line| !line.starts_with(char::is_whitespace) && !line.starts_with(')'))
        .filter_map(|line| line.split('\t').next())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

/// Where the system keeps `program`, whatever `PATH` says.
fn account_program(program: &str) -> Option<PathBuf> {
    ["/usr/sbin", "/usr/bin", "/sbin", "/bin"]
        .iter()
        .map(|dir| PathBuf::from(dir).join(program))
        .find(|path| path.is_file())
}

fn run_account_command(program: &str, args: &[String]) -> Result<()> {
    let path = account_program(program)
        .ok_or_else(|| err!("required account command '{program}' was not found"))?;
    info!("$ {} {}", path.display(), args.join(" "));
    let status = Command::new(&path).args(args).status()?;
    if !status.success() {
        return Err(AccountCommandFailed {
            program: program.to_string(),
            status,
        }
        .into());
    }
    Ok(())
}

fn group_gid(name: &str) -> Result<Option<u32>> {
    Ok(mise_util::unix_accounts::group_by_name(name)?.map(|group| group.gid.as_raw()))
}

/// Remove a user, but not the group of the same name. With `USERGROUPS_ENAB`
/// in `/etc/login.defs`, `userdel` removes that group too, and has no option
/// against it, so create the group again with the GID it had. It had no
/// members to restore: `userdel` leaves a group that has other members or is
/// another user's primary group.
fn remove_user_keep_group(
    name: &str,
    args: &[String],
    gid_of: impl Fn(&str) -> Result<Option<u32>>,
    run: impl Fn(&str, &[String]) -> Result<()>,
) -> Result<()> {
    // Look now and not when planning, since an earlier step may have created
    // or renumbered the group.
    let gid = gid_of(name)?;
    // `userdel` can remove the accounts and still fail, such as when it cannot
    // delete the home directory, so check the group either way.
    let removed = run("userdel", args);
    let restored = match gid {
        Some(gid) => gid_of(name).and_then(|now| match now {
            Some(_) => Ok(()),
            None => run(
                "groupadd",
                &["--gid".to_string(), gid.to_string(), name.to_string()],
            ),
        }),
        None => Ok(()),
    }
    .map_err(|error| {
        error.wrap_err(format!(
            "failed to keep group {name}, which userdel can remove along with the user"
        ))
    });
    match (removed, restored) {
        (Err(error), Err(restore)) => Err(error.wrap_err(format!("{restore:#}"))),
        (removed, restored) => removed.and(restored),
    }
}

/// Turn lingering for `user` on or off. Enabling it only asks systemd to start
/// the user manager, so wait for that: the user units later in this run need
/// it.
fn set_linger(user: &str, enable: bool) -> Result<()> {
    let verb = if enable {
        "enable-linger"
    } else {
        "disable-linger"
    };
    run_account_command("loginctl", &[verb.to_string(), user.to_string()])?;
    if !enable {
        return Ok(());
    }
    let Some(account) = mise_util::unix_accounts::user_by_name(user)? else {
        bail!("user {user} was removed while mise enabled lingering for it");
    };
    let unit = format!("user@{}.service", account.uid.as_raw());
    // Lingering is on either way, and a user manager that does not start is
    // reported again by the units that need it.
    if let Err(error) = run_account_command("systemctl", &["start".to_string(), unit]) {
        warn!("lingering is enabled for {user}, but its user manager did not start: {error}");
    }
    Ok(())
}

/// An account command that exited unsuccessfully.
#[derive(Debug)]
struct AccountCommandFailed {
    program: String,
    status: std::process::ExitStatus,
}

impl std::fmt::Display for AccountCommandFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed with {}", self.program, self.status)
    }
}

impl std::error::Error for AccountCommandFailed {}

/// Whether a `useradd` with this outcome wrote the account. It can write it
/// and still fail: 12 is a home it could not create, 13 a mail spool, and 14
/// an SELinux mapping it could not set. Other failures are not counted: 9 is a name
/// that was already taken, and 10, a group file it could not update, can come
/// before the account is written, so a lookup could not tell this run's
/// account from another tool's. Every failure is reported either way.
fn useradd_wrote_account(
    result: &Result<()>,
    exit_code: impl Fn(&jdx_err::Report) -> Option<i32>,
) -> bool {
    match result {
        Ok(()) => true,
        Err(error) => matches!(exit_code(error), Some(12..=14)),
    }
}

fn account_command_exit_code(error: &jdx_err::Report) -> Option<i32> {
    error
        .downcast_ref::<AccountCommandFailed>()
        .and_then(|failed| failed.status.code())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_of_asks_the_system() {
        let root_group = nix::unistd::Group::from_gid(nix::unistd::Gid::from_raw(0))
            .unwrap()
            .unwrap()
            .name;
        assert!(groups_of("root").unwrap().contains(&root_group));
        assert_eq!(
            groups_of("mise-no-such-user-for-tests"),
            Some(BTreeSet::new())
        );
    }

    fn user(platform: Platform, inspection: UserInspection) -> UserRequest {
        UserRequest {
            name: "example".to_string(),
            state: AccountState::Present,
            uid: None,
            group: Some("example".to_string()),
            groups: None,
            exclusive_groups: false,
            home: None,
            shell: None,
            comment: None,
            system: false,
            create_home: false,
            move_home: false,
            remove_home: false,
            hidden: None,
            subordinate_ids: vec![],
            linger: None,
            primary_gid: None,
            nonlocal_groups: vec![],
            platform,
            inspection,
        }
    }

    const RANGE: IdRange = IdRange {
        start: 1000000,
        count: 2097152,
    };

    /// A user that declares `RANGE` as its sub-UIDs, with `subuid` as the
    /// contents of /etc/subuid.
    fn user_with_subuids(inspection: UserInspection, subuid: &str) -> UserRequest {
        let mut request = user(Platform::Linux, inspection);
        request.subordinate_ids = vec![subordinate_ids::Declared {
            kind: subordinate_ids::Kind::Uid,
            desired: RANGE,
            inspection: subordinate_ids::Inspection::new(
                &subordinate_ids::parse(subuid),
                "example",
                &[1500],
                RANGE,
            ),
        }];
        request
    }

    fn present_user(uid: u32, groups: &[&str]) -> UserInspection {
        UserInspection::Present {
            uid,
            desired_uid_owner: None,
            primary_group: "example".to_string(),
            groups: groups.iter().map(|group| group.to_string()).collect(),
            home: PathBuf::from("/var/empty"),
            shell: PathBuf::from("/usr/bin/false"),
            comment: String::new(),
            hidden: false,
            linger: Lingering::Off,
        }
    }

    fn group(platform: Platform, gid: Option<u32>, inspection: GroupInspection) -> GroupRequest {
        GroupRequest {
            name: "example".to_string(),
            state: AccountState::Present,
            gid,
            system: false,
            platform,
            inspection,
        }
    }

    fn run(program: &'static str, args: &[&str]) -> AccountStep {
        AccountStep::Run {
            program,
            args: args.iter().map(|arg| arg.to_string()).collect(),
        }
    }

    struct FakeDirectory {
        primary_group_users: Vec<String>,
        memberships: Vec<String>,
        existing_records: Vec<&'static str>,
        /// The gid of every group the fake knows; None for a group outside
        /// the local node.
        group_gid: Option<u32>,
        /// Records that hold any ID asked about.
        id_holders: Vec<&'static str>,
    }

    impl MacosDirectory for FakeDirectory {
        fn primary_group_users(&self, _group: &str) -> Result<Vec<String>> {
            Ok(self.primary_group_users.clone())
        }

        fn memberships(&self, _user: &str) -> Result<Vec<String>> {
            Ok(self.memberships.clone())
        }

        fn record_exists(&self, path: &str) -> Result<bool> {
            Ok(self.existing_records.contains(&path))
        }

        fn group_gid(&self, _group: &str) -> Result<Option<u32>> {
            Ok(self.group_gid)
        }

        fn id_holders(&self, _kind: &str, _attribute: &str, _id: u32) -> Result<Vec<String>> {
            Ok(self
                .id_holders
                .iter()
                .map(|name| name.to_string())
                .collect())
        }
    }

    const EMPTY_DIRECTORY: FakeDirectory = FakeDirectory {
        primary_group_users: vec![],
        memberships: vec![],
        existing_records: vec![],
        group_gid: Some(450),
        id_holders: vec![],
    };

    #[test]
    fn validates_account_names() {
        assert!(validate_name("user", "mise-cache_1").is_ok());
        assert!(validate_name("user", "1invalid").is_err());
        assert!(validate_name("user", "-invalid").is_err());
        assert!(validate_name("group", "invalid/name").is_err());
        assert!(validate_name("group", &"a".repeat(33)).is_err());
    }

    #[test]
    fn invoking_uid_prefers_sudo_uid_for_root() {
        assert_eq!(invoking_uid_from(0, Some("1000")), 1000);
        assert_eq!(invoking_uid_from(0, Some("0")), 0);
        assert_eq!(invoking_uid_from(0, Some("not-a-uid")), 0);
        assert_eq!(invoking_uid_from(1000, Some("501")), 1000);
    }

    #[test]
    fn desired_user_description_includes_managed_comment() {
        let mut request = user(Platform::Linux, UserInspection::Missing);
        request.comment = Some("managed by mise".to_string());
        request.system = true;
        assert!(request.desired().contains("comment managed by mise"));
    }

    #[test]
    fn primary_group_is_not_treated_as_supplementary() {
        let request = UserRequest::from_toml(
            Platform::Linux,
            "mise-primary-group-test".to_string(),
            UserTomlConfig {
                group: Some("developers".to_string()),
                groups: Some(vec!["sudo".to_string(), "developers".to_string()]),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(request.groups, Some(BTreeSet::from(["sudo".to_string()])));
    }

    #[test]
    fn hidden_is_macos_only() {
        let config = UserTomlConfig {
            group: Some("example".to_string()),
            hidden: Some(true),
            ..Default::default()
        };
        let error = validate_user_for_platform(Platform::Linux, "example", &config).unwrap_err();
        assert!(error.to_string().contains("only applies on macOS"));
        assert!(validate_user_for_platform(Platform::Macos, "example", &config).is_ok());
    }

    #[test]
    fn linger_is_linux_only() {
        let config = UserTomlConfig {
            group: Some("example".to_string()),
            linger: Some(false),
            ..Default::default()
        };
        let error = validate_user_for_platform(Platform::Macos, "example", &config).unwrap_err();
        assert!(error.to_string().contains("only applies on Linux"));
        assert!(validate_user_for_platform(Platform::Linux, "example", &config).is_ok());
    }

    #[test]
    fn an_absent_user_takes_no_linger() {
        let error = UserRequest::from_toml(
            Platform::Linux,
            "example".to_string(),
            UserTomlConfig {
                state: AccountState::Absent,
                linger: Some(false),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("may only set state"), "{error}");
    }

    #[test]
    fn a_linger_file_names_the_user() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!lingers_in(dir.path(), "example"));
        std::fs::write(dir.path().join("example"), "").unwrap();
        assert!(lingers_in(dir.path(), "example"));
        assert!(!lingers_in(&dir.path().join("missing"), "example"));
    }

    #[test]
    fn a_manager_on_its_way_up_or_down_is_not_running() {
        for state in ["inactive", "failed", "activating", "deactivating"] {
            assert!(is_stopped_state(state.as_bytes()), "{state}");
        }
        // Empty is what systemctl leaves on stdout where systemd does not run.
        for state in ["active", "reloading", "unknown", ""] {
            assert!(!is_stopped_state(state.as_bytes()), "{state}");
        }
    }

    #[test]
    fn a_stopped_manager_counts_except_for_root() {
        assert_eq!(lingering(1500, true, || true), Lingering::Stopped);
        assert_eq!(lingering(1500, true, || false), Lingering::On);
        assert_eq!(lingering(1500, false, || true), Lingering::Off);
        assert_eq!(lingering(0, true, || true), Lingering::On);
        assert_eq!(lingering(0, false, || true), Lingering::Off);
    }

    #[test]
    fn turning_lingering_off_can_wait() {
        let named = |name: &str, linger, inspection| UserRequest {
            name: name.to_string(),
            linger,
            ..user(Platform::Linux, inspection)
        };
        let mut lingering = present_user(1500, &[]);
        if let UserInspection::Present { linger, .. } = &mut lingering {
            *linger = Lingering::On;
        }
        let mut root = lingering.clone();
        if let UserInspection::Present { uid, .. } = &mut root {
            *uid = 0;
        }
        let mut requests = AccountRequests {
            groups: vec![],
            users: vec![
                named("off", Some(false), lingering.clone()),
                named("root", Some(false), root),
                named("keeps", Some(true), lingering),
                named("already", Some(false), present_user(1501, &[])),
                named("new", Some(false), UserInspection::Missing),
            ],
        };
        let held = requests.hold_linger_off();
        // A run that ends early names the user it did not get to.
        let dir = tempfile::tempdir().unwrap();
        assert!(held.still_on(dir.path()).is_none());
        std::fs::write(dir.path().join("off"), "").unwrap();
        assert!(
            held.still_on(dir.path())
                .unwrap()
                .contains("still on for off;")
        );
        assert_eq!(
            held.users,
            [LingerOff {
                name: "off".to_string(),
                uid: 1500,
            }]
        );
        assert_eq!(requests.users[0].plan().action, ResourceAction::Noop);
        // mise does not change root, and says so before anything is applied.
        assert_eq!(requests.users[1].plan().action, ResourceAction::Unknown);
        assert_eq!(requests.users[2].linger, Some(true));
        assert_eq!(requests.users[4].linger, Some(false));
        assert_eq!(
            AccountAction::DisableLinger {
                name: "off".to_string(),
                uid: 1500,
            }
            .linux_steps(),
            [
                AccountStep::CheckUid {
                    user: "off".to_string(),
                    uid: 1500,
                },
                AccountStep::Linger {
                    user: "off".to_string(),
                    enable: false,
                },
            ]
        );
    }

    #[test]
    fn linger_is_compared_and_changed_last() {
        let linger = |enable| AccountStep::Linger {
            user: "example".to_string(),
            enable,
        };
        let mut request = user(Platform::Linux, present_user(1500, &[]));
        // Not declared, so neither compared nor shown.
        assert!(!request.plan().current.contains("linger"));
        request.linger = Some(false);
        assert_eq!(request.plan().action, ResourceAction::Noop);
        request.linger = Some(true);
        let plan = request.plan();
        assert_eq!(plan.action, ResourceAction::Update);
        assert!(plan.current.ends_with("linger false"), "{plan:?}");
        assert!(plan.desired.ends_with("linger true"), "{plan:?}");
        assert_eq!(
            request.action().unwrap().unwrap().linux_steps(),
            vec![
                run("usermod", &["--gid", "example", "example"]),
                linger(true)
            ]
        );

        // Lingering is on, but nothing starts the manager before the next boot.
        if let UserInspection::Present { linger, .. } = &mut request.inspection {
            *linger = Lingering::Stopped;
        }
        let plan = request.plan();
        assert_eq!(plan.action, ResourceAction::Update);
        assert!(plan.current.ends_with("is not running"), "{plan:?}");
        let steps = request.action().unwrap().unwrap().linux_steps();
        assert_eq!(steps.last(), Some(&linger(true)));
        request.linger = Some(false);
        assert_eq!(request.plan().action, ResourceAction::Update);
        if let UserInspection::Present { linger, .. } = &mut request.inspection {
            *linger = Lingering::Off;
        }

        // A change to something else leaves lingering alone.
        request.linger = Some(false);
        request.comment = Some("Example".to_string());
        assert_eq!(
            request.action().unwrap().unwrap().linux_steps(),
            vec![run(
                "usermod",
                &["--gid", "example", "--comment", "Example", "example"]
            )]
        );

        // A new user may have the name of a removed one that lingered.
        request.inspection = UserInspection::Missing;
        let steps = request.action().unwrap().unwrap().linux_steps();
        assert_eq!(steps.last(), Some(&linger(false)));

        // The user manager starts units that may need the sub-IDs.
        let mut request = user_with_subuids(UserInspection::Missing, "");
        request.linger = Some(true);
        let passes = linux_passes(vec![request.action().unwrap().unwrap()]);
        assert_eq!(passes.commands.len(), 1);
        assert_eq!(passes.ranges.len(), 1);
        assert_eq!(passes.linger, vec![linger(true)]);
    }

    #[test]
    fn macos_rejects_fields_it_cannot_apply() {
        for config in [
            UserTomlConfig {
                system: true,
                ..Default::default()
            },
            UserTomlConfig {
                groups: Some(vec![]),
                exclusive_groups: true,
                ..Default::default()
            },
            UserTomlConfig {
                home: Some(PathBuf::from("/opt/example")),
                move_home: true,
                ..Default::default()
            },
            UserTomlConfig {
                state: AccountState::Absent,
                remove_home: true,
                ..Default::default()
            },
            UserTomlConfig {
                create_home: Some(true),
                ..Default::default()
            },
            UserTomlConfig {
                subuids: Some(subordinate_ids::SubordinateIdRange {
                    start: 100000,
                    count: 65536,
                }),
                ..Default::default()
            },
            UserTomlConfig {
                subgids: Some(subordinate_ids::SubordinateIdRange {
                    start: 100000,
                    count: 65536,
                }),
                ..Default::default()
            },
        ] {
            assert!(
                validate_user_for_platform(Platform::Macos, "example", &config).is_err(),
                "{config:?}"
            );
            assert!(validate_user_for_platform(Platform::Linux, "example", &config).is_ok());
        }
    }

    #[test]
    fn macos_requires_ids_to_create_accounts() {
        let error = UserRequest::from_toml(
            Platform::Macos,
            "mise-missing-uid-test".to_string(),
            UserTomlConfig {
                group: Some("staff".to_string()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("needs uid"));
        let error = GroupRequest::from_toml(
            Platform::Macos,
            "mise-missing-gid-test".to_string(),
            GroupTomlConfig::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("needs gid"));
        let error = GroupRequest::from_toml(
            Platform::Macos,
            "mise-system-group-test".to_string(),
            GroupTomlConfig {
                gid: Some(4450),
                system: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("sets system"));
    }

    #[test]
    fn macos_create_home_defaults_to_whether_home_is_set() {
        let with_home = UserRequest::from_toml(
            Platform::Macos,
            "mise-home-default-test".to_string(),
            UserTomlConfig {
                uid: Some(4450),
                group: Some("staff".to_string()),
                home: Some(PathBuf::from("/opt/mise-home-default-test")),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(with_home.create_home);
        let without_home = UserRequest::from_toml(
            Platform::Macos,
            "mise-home-default-test".to_string(),
            UserTomlConfig {
                uid: Some(4450),
                group: Some("staff".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!without_home.create_home);
    }

    #[test]
    fn macos_refuses_to_renumber_existing_accounts() {
        let mut linux = user(Platform::Linux, present_user(4450, &[]));
        linux.uid = Some(4451);
        assert_eq!(linux.plan().action, ResourceAction::Update);
        let mut macos = user(Platform::Macos, present_user(4450, &[]));
        macos.uid = Some(4451);
        assert_eq!(macos.plan().action, ResourceAction::Unknown);
        assert!(macos.action().is_err());

        let current = GroupInspection::Present {
            gid: 4450,
            desired_gid_owner: None,
        };
        assert_eq!(
            group(Platform::Linux, Some(4451), current.clone())
                .plan()
                .action,
            ResourceAction::Update
        );
        assert_eq!(
            group(Platform::Macos, Some(4451), current.clone())
                .plan()
                .action,
            ResourceAction::Unknown
        );
        assert_eq!(
            group(Platform::Macos, Some(4450), current).plan().action,
            ResourceAction::Noop
        );
    }

    #[test]
    fn macos_hidden_is_compared_and_updated() {
        let mut request = user(Platform::Macos, present_user(4450, &[]));
        request.primary_gid = Some(450);
        assert_eq!(request.plan().action, ResourceAction::Noop);
        request.hidden = Some(false);
        assert_eq!(request.plan().action, ResourceAction::Noop);
        request.hidden = Some(true);
        assert_eq!(request.plan().action, ResourceAction::Update);
        assert!(request.plan().current.ends_with("hidden false"));
        assert!(request.plan().desired.ends_with("hidden true"));
    }

    #[test]
    fn macos_update_refuses_a_user_removed_since_planning() {
        let mut request = user(Platform::Macos, present_user(4450, &[]));
        request.primary_gid = Some(450);
        request.hidden = Some(true);
        let error = request
            .action()
            .unwrap()
            .unwrap()
            .macos_steps(&EMPTY_DIRECTORY)
            .unwrap_err();
        assert!(error.to_string().contains("removed after mise planned"));
    }

    #[test]
    fn macos_update_adds_only_missing_groups() {
        let mut request = user(Platform::Macos, present_user(4450, &["_developer"]));
        request.groups = Some(BTreeSet::from([
            "_developer".to_string(),
            "com.apple.access_ssh".to_string(),
        ]));
        request.primary_gid = Some(450);
        assert_eq!(request.plan().action, ResourceAction::Update);
        let existing = FakeDirectory {
            existing_records: vec!["/Users/example"],
            memberships: vec!["_developer".to_string()],
            id_holders: vec!["example"],
            ..EMPTY_DIRECTORY
        };
        let action = request.action().unwrap().unwrap();

        // Memberships are read when the helper runs: one removed since
        // planning is added back.
        let left_developer = FakeDirectory {
            memberships: vec![],
            id_holders: vec!["example"],
            existing_records: vec!["/Users/example"],
            ..EMPTY_DIRECTORY
        };
        let steps = action.clone().macos_steps(&left_developer).unwrap();
        assert_eq!(steps.len(), 2, "both groups: {steps:?}");

        // The name now belongs to another account, with another UID.
        let recreated = FakeDirectory {
            existing_records: vec!["/Users/example"],
            id_holders: vec!["other"],
            ..EMPTY_DIRECTORY
        };
        let error = action
            .clone()
            .macos_steps(&recreated)
            .unwrap_err()
            .to_string();
        assert!(error.contains("no longer has UniqueID 4450"), "{error}");

        let steps = action.macos_steps(&existing).unwrap();
        assert_eq!(
            steps,
            vec![run(
                "dseditgroup",
                &[
                    "-o",
                    "edit",
                    "-n",
                    ".",
                    "-a",
                    "example",
                    "-t",
                    "user",
                    "com.apple.access_ssh"
                ]
            )]
        );
    }

    #[test]
    fn macos_update_writes_only_what_differs() {
        let existing = FakeDirectory {
            existing_records: vec!["/Users/example"],
            id_holders: vec!["example"],
            ..EMPTY_DIRECTORY
        };
        let steps = |request: &UserRequest| {
            request
                .action()
                .unwrap()
                .unwrap()
                .macos_steps(&existing)
                .unwrap()
        };
        let write = |attribute: &str, value: &str| {
            run(
                "dscl",
                &[".", "-create", "/Users/example", attribute, value],
            )
        };
        // Declares every attribute, each with the value the user has.
        let mut converged = user(Platform::Macos, present_user(4450, &[]));
        converged.primary_gid = Some(450);
        converged.home = Some(PathBuf::from("/var/empty"));
        converged.shell = Some(PathBuf::from("/usr/bin/false"));
        converged.comment = Some(String::new());
        converged.hidden = Some(false);
        assert_eq!(converged.plan().action, ResourceAction::Noop);

        let mut request = converged.clone();
        request.comment = Some("Example".to_string());
        assert_eq!(steps(&request), vec![write("RealName", "Example")]);

        let mut request = converged.clone();
        request.home = Some(PathBuf::from("/Users/example"));
        assert_eq!(
            steps(&request),
            vec![write("NFSHomeDirectory", "/Users/example")]
        );

        let mut request = converged.clone();
        request.shell = Some(PathBuf::from("/bin/zsh"));
        assert_eq!(steps(&request), vec![write("UserShell", "/bin/zsh")]);

        let mut request = converged.clone();
        request.hidden = Some(true);
        assert_eq!(steps(&request), vec![write("IsHidden", "1")]);

        let mut request = converged;
        request.group = Some("other".to_string());
        assert_eq!(steps(&request), vec![write("PrimaryGroupID", "450")]);
    }

    #[test]
    fn resolves_primary_gid_from_a_declared_group() {
        let groups = vec![group(Platform::Macos, Some(450), GroupInspection::Missing)];
        let mut users = vec![user(Platform::Macos, UserInspection::Missing)];
        resolve_primary_gids(&groups, &mut users).unwrap();
        assert_eq!(users[0].primary_gid, Some(450));
    }

    #[test]
    fn macos_creates_a_hidden_service_account() {
        let group = group(Platform::Macos, Some(450), GroupInspection::Missing);
        assert_eq!(
            group
                .action()
                .unwrap()
                .unwrap()
                .macos_steps(&EMPTY_DIRECTORY)
                .unwrap(),
            vec![
                run("dscl", &[".", "-create", "/Groups/example"]),
                run(
                    "dscl",
                    &[".", "-create", "/Groups/example", "PrimaryGroupID", "450"]
                ),
                run(
                    "dscl",
                    &[".", "-create", "/Groups/example", "Password", "*"]
                ),
            ]
        );

        let mut request = user(Platform::Macos, UserInspection::Missing);
        request.uid = Some(450);
        request.primary_gid = Some(450);
        request.home = Some(PathBuf::from("/opt/mise-ci/home"));
        request.shell = Some(PathBuf::from("/usr/bin/false"));
        request.comment = Some("mise CI".to_string());
        request.hidden = Some(true);
        request.create_home = true;
        request.groups = Some(BTreeSet::from(["_developer".to_string()]));
        let record = "/Users/example";
        assert_eq!(
            request
                .action()
                .unwrap()
                .unwrap()
                .macos_steps(&EMPTY_DIRECTORY)
                .unwrap(),
            vec![
                AccountStep::CreateHome {
                    path: PathBuf::from("/opt/mise-ci/home"),
                    uid: 450,
                    gid: 450,
                },
                run("dscl", &[".", "-create", record]),
                run("dscl", &[".", "-create", record, "UniqueID", "450"]),
                run("dscl", &[".", "-create", record, "PrimaryGroupID", "450"]),
                run(
                    "dscl",
                    &[
                        ".",
                        "-create",
                        record,
                        "NFSHomeDirectory",
                        "/opt/mise-ci/home"
                    ]
                ),
                run(
                    "dscl",
                    &[".", "-create", record, "UserShell", "/usr/bin/false"]
                ),
                run("dscl", &[".", "-create", record, "RealName", "mise CI"]),
                run("dscl", &[".", "-create", record, "Password", "*"]),
                run("dscl", &[".", "-create", record, "IsHidden", "1"]),
                run(
                    "dseditgroup",
                    &[
                        "-o",
                        "edit",
                        "-n",
                        ".",
                        "-a",
                        "example",
                        "-t",
                        "user",
                        "_developer"
                    ]
                ),
            ]
        );
    }

    #[test]
    fn macos_user_without_home_gets_var_empty() {
        let mut request = user(Platform::Macos, UserInspection::Missing);
        request.uid = Some(450);
        request.primary_gid = Some(450);
        let steps = request
            .action()
            .unwrap()
            .unwrap()
            .macos_steps(&EMPTY_DIRECTORY)
            .unwrap();
        assert!(steps.contains(&run(
            "dscl",
            &[
                ".",
                "-create",
                "/Users/example",
                "NFSHomeDirectory",
                "/var/empty"
            ]
        )));
        assert!(
            !steps
                .iter()
                .any(|step| matches!(step, AccountStep::CreateHome { .. }))
        );
    }

    #[test]
    fn macos_removal_leaves_memberships_and_protects_primary_groups() {
        let directory = FakeDirectory {
            primary_group_users: vec!["someone".to_string()],
            memberships: vec!["_developer".to_string()],
            ..EMPTY_DIRECTORY
        };
        let steps = AccountAction::RemoveUser {
            name: "example".to_string(),
            remove_home: false,
            keep_group: false,
        }
        .macos_steps(&directory)
        .unwrap();
        assert_eq!(
            steps,
            vec![
                run(
                    "dseditgroup",
                    &[
                        "-o",
                        "edit",
                        "-n",
                        ".",
                        "-d",
                        "example",
                        "-t",
                        "user",
                        "_developer"
                    ]
                ),
                run("dscl", &[".", "-delete", "/Users/example"]),
            ]
        );
        let error = AccountAction::RemoveGroup {
            name: "example".to_string(),
        }
        .macos_steps(&directory)
        .unwrap_err();
        assert!(error.to_string().contains("primary group of someone"));
        assert_eq!(
            AccountAction::RemoveGroup {
                name: "example".to_string(),
            }
            .macos_steps(&EMPTY_DIRECTORY)
            .unwrap(),
            vec![run("dscl", &[".", "-delete", "/Groups/example"])]
        );
    }

    #[test]
    fn subordinate_ids_drift_shows_in_the_plan() {
        let converged = user_with_subuids(present_user(1500, &[]), "example:1000000:2097152\n");
        let plan = converged.plan();
        assert_eq!(plan.action, ResourceAction::Noop, "{plan:?}");
        assert!(
            plan.current.ends_with("; subuids 1000000-3097151"),
            "{plan:?}"
        );
        assert!(
            plan.desired.ends_with("; subuids 1000000-3097151"),
            "{plan:?}"
        );

        // useradd's default range is replaced, and the plan says that
        // existing container storage then needs a migrate.
        let default = user_with_subuids(present_user(1500, &[]), "example:100000:65536\n");
        let plan = default.plan();
        assert_eq!(plan.action, ResourceAction::Update, "{plan:?}");
        assert!(
            plan.current.ends_with(
                "; subuids 100000-165535; changing its sub-IDs needs `podman system migrate` as example"
            ),
            "{plan:?}"
        );
        assert!(default.replaces_subordinate_ids());

        // A second range is drift too, and a missing one needs no migrate.
        let extra = user_with_subuids(
            present_user(1500, &[]),
            "example:1000000:2097152\nexample:5000000:10\n",
        );
        assert_eq!(extra.plan().action, ResourceAction::Update);
        let none = user_with_subuids(present_user(1500, &[]), "");
        assert_eq!(none.plan().action, ResourceAction::Update);
        assert!(!none.plan().current.contains("podman"));
        assert!(!none.replaces_subordinate_ids());

        let new = user_with_subuids(UserInspection::Missing, "other:1:10\n");
        assert_eq!(new.plan().action, ResourceAction::Create);
        assert!(!new.replaces_subordinate_ids());
    }

    #[test]
    fn subordinate_ids_overlapping_another_owner_are_unknown() {
        for inspection in [present_user(1500, &[]), UserInspection::Missing] {
            let request = user_with_subuids(inspection, "alice:3000000:65536\n");
            let plan = request.plan();
            assert_eq!(plan.action, ResourceAction::Unknown, "{plan:?}");
            assert!(
                plan.current.ends_with(
                    "subuids 1000000-3097151 overlaps alice's range 3000000-3065535 in /etc/subuid"
                ),
                "{plan:?}"
            );
            assert!(request.action().is_err());
        }
    }

    #[test]
    fn subordinate_ids_follow_the_account_command() {
        let request = user_with_subuids(UserInspection::Missing, "");
        let ranges = vec![(subordinate_ids::Kind::Uid, RANGE)];
        let steps = request.action().unwrap().unwrap().linux_steps();
        assert_eq!(
            steps,
            vec![
                run(
                    "useradd",
                    &[
                        "-K",
                        "SUB_UID_COUNT=0",
                        "--gid",
                        "example",
                        "--no-create-home",
                        "example"
                    ]
                ),
                AccountStep::SubordinateIds {
                    user: "example".to_string(),
                    uid: None,
                    ranges: ranges.clone(),
                },
            ]
        );
        let request = user_with_subuids(present_user(1500, &[]), "example:100000:65536\n");
        let steps = request.action().unwrap().unwrap().linux_steps();
        assert_eq!(
            steps,
            vec![
                // A replacement made since the plan is refused before usermod.
                AccountStep::CheckUid {
                    user: "example".to_string(),
                    uid: 1500,
                },
                run("usermod", &["--gid", "example", "example"]),
                AccountStep::SubordinateIds {
                    user: "example".to_string(),
                    uid: Some(1500),
                    ranges,
                },
            ]
        );
        // A user without sub-IDs gets only its command.
        let plain = user(Platform::Linux, UserInspection::Missing);
        assert_eq!(plain.action().unwrap().unwrap().linux_steps().len(), 1);
    }

    /// A present user `name` with UID `uid` that declares `start` with 10
    /// sub-UIDs, with `subuid` as the contents of /etc/subuid.
    fn mover(name: &str, uid: u32, start: u64, subuid: &str) -> UserRequest {
        let desired = IdRange { start, count: 10 };
        let mut request = user(Platform::Linux, present_user(uid, &[]));
        request.name = name.to_string();
        request.subordinate_ids = vec![subordinate_ids::Declared {
            kind: subordinate_ids::Kind::Uid,
            desired,
            inspection: subordinate_ids::Inspection::new(
                &subordinate_ids::parse(subuid),
                name,
                &[uid],
                desired,
            ),
        }];
        request
    }

    fn names(order: Vec<&UserRequest>) -> Vec<&str> {
        order.into_iter().map(|user| user.name.as_str()).collect()
    }

    #[test]
    fn a_removed_owner_hands_its_range_over_first() {
        let file = "old:1000000:65536\n";
        let mut old = UserRequest::absent("old");
        old.inspection = present_user(1600, &[]);
        let plain = user(Platform::Linux, UserInspection::Missing);
        let mut users = vec![
            UserRequest {
                name: "plain".to_string(),
                ..plain
            },
            user_with_subuids(present_user(1500, &[]), file),
            old,
        ];
        mark_released_subordinate_ids(&mut users);
        let plan = users[1].plan();
        assert_eq!(plan.action, ResourceAction::Update, "{plan:?}");
        assert!(
            plan.current.contains(
                "subuids 1000000-3097151 takes over old's range 1000000-1065535 in /etc/subuid, which this run releases first"
            ),
            "{plan:?}"
        );
        // The old user is removed after every new user is created, and before
        // any sub-ID change.
        assert_eq!(names(user_order(&users)), ["plain", "example", "old"]);
        let actions = user_order(&users)
            .into_iter()
            .map(|user| user.action().unwrap().unwrap())
            .collect();
        let LinuxPasses {
            commands, ranges, ..
        } = linux_passes(actions);
        assert_eq!(
            commands.last(),
            Some(&run("userdel", &["old"])),
            "{commands:?}"
        );
        assert_eq!(
            ranges,
            [AccountStep::SubordinateIds {
                user: "example".to_string(),
                uid: Some(1500),
                ranges: vec![(subordinate_ids::Kind::Uid, RANGE)],
            }]
        );

        // An owner that is already gone frees nothing: its line stays.
        let mut users = vec![
            user_with_subuids(present_user(1500, &[]), file),
            UserRequest::absent("old"),
        ];
        mark_released_subordinate_ids(&mut users);
        assert_eq!(users[0].plan().action, ResourceAction::Unknown);
        // So does one that keeps an overlapping range.
        let mut kept = UserRequest::absent("old");
        kept.state = AccountState::Present;
        let mut users = vec![user_with_subuids(present_user(1500, &[]), file), kept];
        mark_released_subordinate_ids(&mut users);
        assert_eq!(users[0].plan().action, ResourceAction::Unknown);
    }

    #[test]
    fn every_overlapping_owner_must_release() {
        // The declared range spans two owners' lines.
        let file = "first:1000000:10\nsecond:1000010:10\n";
        let absent = |name: &str| {
            let mut user = UserRequest::absent(name);
            user.inspection = present_user(1600, &[]);
            user
        };
        let mut users = vec![
            user_with_subuids(present_user(1500, &[]), file),
            absent("first"),
        ];
        mark_released_subordinate_ids(&mut users);
        let plan = users[0].plan();
        assert_eq!(plan.action, ResourceAction::Unknown, "{plan:?}");
        assert!(plan.current.contains("overlaps first's range"), "{plan:?}");

        let mut users = vec![
            user_with_subuids(present_user(1500, &[]), file),
            absent("first"),
            absent("second"),
        ];
        mark_released_subordinate_ids(&mut users);
        let plan = users[0].plan();
        assert_eq!(plan.action, ResourceAction::Update, "{plan:?}");
        assert!(
            plan.current.contains(
                "takes over first's range 1000000-1000009 and second's range 1000010-1000019"
            ),
            "{plan:?}"
        );
        assert_eq!(names(user_order(&users)), ["example", "first", "second"]);
    }

    #[test]
    fn movers_release_in_a_chain_but_not_in_a_swap() {
        // c takes b's range and b takes a's, while a moves to a free one.
        let file = "a:100:10\nb:200:10\nc:300:10\n";
        let mut users = vec![
            mover("c", 1003, 200, file),
            mover("b", 1002, 100, file),
            mover("a", 1001, 900, file),
        ];
        mark_released_subordinate_ids(&mut users);
        for user in &users {
            assert_eq!(
                user.plan().action,
                ResourceAction::Update,
                "{:?}",
                user.plan()
            );
        }
        assert_eq!(names(user_order(&users)), ["a", "b", "c"]);

        // Two users that swap ranges wait on each other forever: unknown.
        let file = "a:100:10\nb:200:10\n";
        let mut users = vec![mover("a", 1001, 200, file), mover("b", 1002, 100, file)];
        mark_released_subordinate_ids(&mut users);
        for user in &users {
            assert_eq!(
                user.plan().action,
                ResourceAction::Unknown,
                "{:?}",
                user.plan()
            );
        }
    }

    #[test]
    fn renumbering_is_blocked_by_a_numeric_line() {
        let mut request = user_with_subuids(present_user(1500, &[]), "1500:1000000:2097152\n");
        assert_eq!(request.plan().action, ResourceAction::Noop);
        request.uid = Some(1600);
        let plan = request.plan();
        assert_eq!(plan.action, ResourceAction::Unknown, "{plan:?}");
        assert!(plan.current.contains("for UID 1500 by number"), "{plan:?}");
    }

    fn deferred(request: &UserRequest) -> Vec<AccountStep> {
        let mut action = request.action().unwrap().unwrap();
        if let AccountAction::CreateUser {
            defer_default_subordinate_ids,
            ..
        } = &mut action
        {
            *defer_default_subordinate_ids = true;
        }
        action.linux_steps()
    }

    #[test]
    fn new_users_get_default_ranges_after_the_declared_ones() {
        let useradd = run(
            "useradd",
            &[
                "-K",
                "SUB_UID_COUNT=0",
                "-K",
                "SUB_GID_COUNT=0",
                "--gid",
                "example",
                "--no-create-home",
                "example",
            ],
        );
        // A user with only sub-UIDs gets its sub-GIDs by default, last.
        let declared = user_with_subuids(UserInspection::Missing, "");
        assert_eq!(
            deferred(&declared),
            vec![
                useradd.clone(),
                AccountStep::SubordinateIds {
                    user: "example".to_string(),
                    uid: None,
                    ranges: vec![(subordinate_ids::Kind::Uid, RANGE)],
                },
                AccountStep::DefaultSubordinateIds {
                    user: "example".to_string(),
                    kinds: vec![subordinate_ids::Kind::Gid],
                    reserved: vec![],
                },
            ]
        );
        let plain = user(Platform::Linux, UserInspection::Missing);
        assert_eq!(
            deferred(&plain),
            vec![
                useradd,
                AccountStep::DefaultSubordinateIds {
                    user: "example".to_string(),
                    kinds: vec![subordinate_ids::Kind::Uid, subordinate_ids::Kind::Gid],
                    reserved: vec![],
                },
            ]
        );
        // useradd gives a system user none, so mise does not either.
        let mut system = user(Platform::Linux, UserInspection::Missing);
        system.system = true;
        assert_eq!(deferred(&system).len(), 1);
    }

    #[test]
    fn defaults_follow_their_own_useradd_and_avoid_declared_ranges() {
        let deferred_action = |request: &UserRequest| {
            let mut action = request.action().unwrap().unwrap();
            if let AccountAction::CreateUser {
                defer_default_subordinate_ids,
                ..
            } = &mut action
            {
                *defer_default_subordinate_ids = true;
            }
            action
        };
        let plain = user(Platform::Linux, UserInspection::Missing);
        let declared = user_with_subuids(UserInspection::Missing, "");
        let passes = linux_passes(vec![deferred_action(&plain), deferred_action(&declared)]);
        assert_eq!(passes.commands.len(), 2);
        let reserved = vec![(subordinate_ids::Kind::Uid, RANGE)];
        assert_eq!(
            passes.defaults,
            [
                (
                    0,
                    AccountStep::DefaultSubordinateIds {
                        user: "example".to_string(),
                        kinds: vec![subordinate_ids::Kind::Uid, subordinate_ids::Kind::Gid],
                        reserved: reserved.clone(),
                    }
                ),
                (
                    1,
                    AccountStep::DefaultSubordinateIds {
                        user: "example".to_string(),
                        kinds: vec![subordinate_ids::Kind::Gid],
                        reserved,
                    }
                ),
            ]
        );
    }

    #[test]
    fn useradd_wrote_the_account_unless_it_failed_early() {
        let failed: Result<()> = Err(err!("useradd failed"));
        assert!(useradd_wrote_account(&Ok(()), |_| None));
        assert!(useradd_wrote_account(&failed, |_| Some(12)));
        assert!(useradd_wrote_account(&failed, |_| Some(13)));
        assert!(useradd_wrote_account(&failed, |_| Some(14)));
        assert!(!useradd_wrote_account(&failed, |_| Some(10)));
        // The name was taken: the account is someone else's.
        assert!(!useradd_wrote_account(&failed, |_| Some(9)));
        // Killed by a signal, or not an account command at all.
        assert!(!useradd_wrote_account(&failed, |_| None));
        assert_eq!(account_command_exit_code(&err!("other")), None);
        use std::os::unix::process::ExitStatusExt;
        let home = jdx_err::Report::new(AccountCommandFailed {
            program: "useradd".to_string(),
            status: std::process::ExitStatus::from_raw(12 << 8),
        });
        assert_eq!(home.to_string(), "useradd failed with exit status: 12");
        assert_eq!(account_command_exit_code(&home), Some(12));
    }

    #[test]
    fn rejects_two_users_with_overlapping_subordinate_ids() {
        let first = user_with_subuids(UserInspection::Missing, "");
        let mut second = user_with_subuids(UserInspection::Missing, "");
        second.name = "second".to_string();
        second.subordinate_ids[0].desired = IdRange {
            start: 3097151,
            count: 10,
        };
        let error = validate_requests(&[], &[first.clone(), second.clone()]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "bootstrap users 'example' and 'second' declare overlapping subuids: 1000000-3097151 and 3097151-3097160"
        );
        // Different kinds may share numbers, as useradd's defaults do.
        second.subordinate_ids[0].kind = subordinate_ids::Kind::Gid;
        let groups = [group(Platform::Linux, None, GroupInspection::Missing)];
        assert!(validate_requests(&groups, &[first, second]).is_ok());
    }

    #[test]
    fn linux_steps_are_shadow_utils_commands() {
        let mut request = user(Platform::Linux, UserInspection::Missing);
        request.system = true;
        request.uid = Some(450);
        assert_eq!(
            request.action().unwrap().unwrap().linux_step(),
            run(
                "useradd",
                &[
                    "--system",
                    "--uid",
                    "450",
                    "--gid",
                    "example",
                    "--no-create-home",
                    "example"
                ]
            )
        );
    }

    #[test]
    fn removing_a_group_that_userdel_took_along_is_not_an_error() {
        let name = "mise-no-such-group".to_string();
        // Never run `groupdel` on a group this host really has.
        assert_eq!(
            mise_util::unix_accounts::group_by_name(&name).unwrap(),
            None
        );
        let action = AccountAction::RemoveGroup { name };
        action.linux_step().run().unwrap();
    }

    #[test]
    fn removing_a_user_keeps_a_declared_group_of_the_same_name() {
        let mut absent = UserRequest::absent("example");
        absent.platform = Platform::Linux;
        absent.inspection = present_user(4450, &[]);
        let step = |groups: &[GroupRequest]| {
            let mut actions = vec![absent.action().unwrap().unwrap()];
            keep_declared_groups(&mut actions, groups);
            actions.remove(0).linux_step()
        };
        let inspection = GroupInspection::Present {
            gid: 4450,
            desired_gid_owner: None,
        };
        let declared = group(Platform::Linux, None, inspection);
        assert_eq!(
            step(std::slice::from_ref(&declared)),
            AccountStep::RemoveUserKeepGroup {
                name: "example".to_string(),
                args: vec!["example".to_string()],
            }
        );
        let plain = run("userdel", &["example"]);
        assert_eq!(step(&[]), plain);
        let mut other = declared.clone();
        other.name = "other".to_string();
        assert_eq!(step(&[other]), plain);
        let mut removed = declared;
        removed.state = AccountState::Absent;
        assert_eq!(step(&[removed]), plain);
    }

    #[test]
    fn a_group_userdel_removed_comes_back_with_its_gid() {
        use std::cell::{Cell, RefCell};
        // Returns the commands and whether it succeeded, for a userdel that
        // does or does not take the group along, and does or does not fail.
        let remove = |takes_group: bool, fails: bool| {
            let gid = Cell::new(Some(450));
            let commands = RefCell::new(vec![]);
            let result = remove_user_keep_group(
                "example",
                &["example".to_string()],
                |_| Ok(gid.get()),
                |program, args| {
                    commands
                        .borrow_mut()
                        .push(format!("{program} {}", args.join(" ")));
                    if program == "userdel" {
                        if takes_group {
                            gid.set(None);
                        }
                        if fails {
                            bail!("userdel failed");
                        }
                    }
                    Ok(())
                },
            );
            (commands.into_inner(), result.is_ok())
        };
        let userdel = "userdel example".to_string();
        let groupadd = "groupadd --gid 450 example".to_string();
        assert_eq!(
            remove(true, false),
            (vec![userdel.clone(), groupadd.clone()], true)
        );
        assert_eq!(remove(true, true), (vec![userdel.clone(), groupadd], false));
        assert_eq!(remove(false, false), (vec![userdel.clone()], true));
        assert_eq!(remove(false, true), (vec![userdel], false));
    }

    #[test]
    fn rejects_two_accounts_with_one_id() {
        let groups = vec![
            group(Platform::Macos, Some(450), GroupInspection::Missing),
            GroupRequest {
                name: "other".to_string(),
                ..group(Platform::Macos, Some(450), GroupInspection::Missing)
            },
        ];
        let error = validate_requests(&groups, &[]).unwrap_err();
        assert!(error.to_string().contains("both declare gid 450"));

        let mut first = user(Platform::Macos, UserInspection::Missing);
        first.uid = Some(450);
        first.group = Some("staff".to_string());
        let mut second = first.clone();
        second.name = "other".to_string();
        let error = validate_requests(&[], &[first.clone(), second.clone()]).unwrap_err();
        assert!(error.to_string().contains("both declare uid 450"));

        // An absent account's ID is not claimed.
        second.state = AccountState::Absent;
        assert!(validate_requests(&[], &[first, second]).is_ok());
    }

    #[test]
    fn group_references_may_contain_dots() {
        let request = UserRequest::from_toml(
            Platform::Macos,
            "mise-dotted-group-test".to_string(),
            UserTomlConfig {
                uid: Some(4450),
                group: Some("staff".to_string()),
                groups: Some(vec!["com.apple.access_ssh".to_string()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            request.groups,
            Some(BTreeSet::from(["com.apple.access_ssh".to_string()]))
        );
        // Names mise creates stay strict.
        assert!(validate_name("group", "com.example").is_err());
        assert!(validate_group_reference(".hidden").is_err());
    }

    #[test]
    fn macos_rolls_back_only_created_records() {
        assert!(
            AccountAction::RemoveUser {
                name: "example".to_string(),
                remove_home: false,
                keep_group: false,
            }
            .macos_rollback(&EMPTY_DIRECTORY, &mut vec![])
            .is_empty()
        );
        // A group whose GID another user already has is still deleted: the
        // record is this run's own.
        let directory = FakeDirectory {
            primary_group_users: vec!["someone".to_string()],
            ..EMPTY_DIRECTORY
        };
        assert_eq!(
            AccountAction::CreateGroup {
                name: "example".to_string(),
                gid: Some(450),
                system: false,
            }
            .macos_rollback(&directory, &mut vec![]),
            vec![run("dscl", &[".", "-delete", "/Groups/example"])]
        );

        // A user that failed after joining a group leaves that group too.
        let mut request = user(Platform::Macos, UserInspection::Missing);
        request.uid = Some(450);
        request.primary_gid = Some(450);
        let action = request.action().unwrap().unwrap();
        let directory = FakeDirectory {
            memberships: vec!["_developer".to_string()],
            ..EMPTY_DIRECTORY
        };
        assert_eq!(
            action.macos_rollback(&directory, &mut vec![]),
            vec![
                run(
                    "dseditgroup",
                    &[
                        "-o",
                        "edit",
                        "-n",
                        ".",
                        "-d",
                        "example",
                        "-t",
                        "user",
                        "_developer"
                    ]
                ),
                run("dscl", &[".", "-delete", "/Users/example"]),
            ]
        );
    }

    #[test]
    fn macos_helper_checks_the_directory_before_writing() {
        let mut request = user(Platform::Macos, UserInspection::Missing);
        request.uid = Some(450);
        request.primary_gid = Some(450);
        request.groups = Some(BTreeSet::from(["ldap-only".to_string()]));
        let action = request.action().unwrap().unwrap();

        let taken = FakeDirectory {
            existing_records: vec!["/Users/example"],
            ..EMPTY_DIRECTORY
        };
        let error = action.clone().macos_steps(&taken).unwrap_err();
        assert!(error.to_string().contains("created after mise planned"));

        let renumbered = FakeDirectory {
            group_gid: Some(451),
            ..EMPTY_DIRECTORY
        };
        let error = action.clone().macos_steps(&renumbered).unwrap_err();
        assert!(error.to_string().contains("not the planned 450"));

        let not_local = FakeDirectory {
            group_gid: None,
            ..EMPTY_DIRECTORY
        };
        let error = action.clone().macos_steps(&not_local).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not in the local directory node")
        );

        // dscl would let two records share the ID, so one taken since
        // planning stops the create.
        let id_taken = FakeDirectory {
            id_holders: vec!["other"],
            ..EMPTY_DIRECTORY
        };
        let error = action.macos_steps(&id_taken).unwrap_err().to_string();
        assert!(
            error.contains("UniqueID 450 for /Users/example now belongs to other"),
            "{error}"
        );
        let group = AccountAction::CreateGroup {
            name: "example".to_string(),
            gid: Some(450),
            system: false,
        };
        let error = group.macos_steps(&id_taken).unwrap_err().to_string();
        assert!(
            error.contains("PrimaryGroupID 450 for /Groups/example now belongs to other"),
            "{error}"
        );
    }

    #[test]
    fn a_group_outside_the_local_node_is_unknown() {
        let plan = group(Platform::Macos, Some(450), GroupInspection::NotLocal).plan();
        assert_eq!(plan.action, ResourceAction::Unknown);
        assert!(plan.current.contains("outside the local directory node"));

        // A new macOS user whose primary group has no local GID cannot be
        // created, so it is unknown rather than a create apply would refuse.
        let mut request = user(Platform::Macos, UserInspection::Missing);
        request.uid = Some(450);
        let plan = request.plan();
        assert_eq!(plan.action, ResourceAction::Unknown);
        assert!(
            plan.current.contains("not in the local directory node"),
            "{}",
            plan.current
        );
    }

    #[test]
    fn an_update_with_a_primary_group_outside_the_local_node_is_unknown() {
        let mut request = user(Platform::Macos, present_user(4450, &[]));
        request.hidden = Some(true);
        request.primary_gid = Some(450);
        assert_eq!(request.plan().action, ResourceAction::Update);
        request.primary_gid = None;
        let plan = request.plan();
        assert_eq!(plan.action, ResourceAction::Unknown);
        assert!(
            plan.current
                .ends_with("group 'example' is not in the local directory node"),
            "{}",
            plan.current
        );
    }

    #[test]
    fn a_new_user_in_a_group_outside_the_local_node_is_unknown() {
        let mut request = user(Platform::Macos, UserInspection::Missing);
        request.uid = Some(450);
        request.primary_gid = Some(450);
        assert_eq!(request.plan().action, ResourceAction::Create);
        request.nonlocal_groups = vec!["ldap-only".to_string()];
        let plan = request.plan();
        assert_eq!(plan.action, ResourceAction::Unknown);
        assert!(
            plan.current
                .ends_with("group 'ldap-only' is not in the local directory node"),
            "{}",
            plan.current
        );
    }

    #[test]
    fn a_user_outside_the_local_node_is_unknown() {
        for state in [AccountState::Present, AccountState::Absent] {
            let mut request = user(Platform::Macos, UserInspection::NotLocal);
            request.state = state;
            let plan = request.plan();
            assert_eq!(plan.action, ResourceAction::Unknown);
            assert!(plan.current.contains("outside the local directory node"));
        }
    }

    #[test]
    fn account_paths_must_not_climb() {
        assert!(validate_account_path("example", "home", Path::new("/opt/ci/home/")).is_ok());
        let error = validate_account_path("example", "home", Path::new("/opt/ci/home/.."))
            .unwrap_err()
            .to_string();
        assert!(error.contains("must not contain '..'"), "{error}");
    }

    #[test]
    fn created_home_is_removed_only_while_it_is_the_same_directory() {
        let dir = tempfile::tempdir().unwrap();
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        let home = dir.path().join("home");
        let created = create_home(&home, uid, gid).unwrap().unwrap();
        assert!(create_home(&home, uid, gid).unwrap().is_none());

        std::fs::remove_dir(&home).unwrap();
        std::fs::create_dir(dir.path().join("other")).unwrap();
        std::fs::create_dir(&home).unwrap();
        let error = created.remove().unwrap_err().to_string();
        assert!(error.contains("replaced"), "{error}");
        assert!(home.is_dir());

        std::fs::remove_dir(&home).unwrap();
        let created = create_home(&home, uid, gid).unwrap().unwrap();
        created.remove().unwrap();
        assert!(!home.exists());
    }

    #[test]
    fn create_home_accepts_a_trailing_slash() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("parent/home/");
        let home = PathBuf::from(format!("{}/", home.display()));
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        create_home(&home, uid, gid).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&home).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn create_home_refuses_a_file_and_keeps_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        assert!(create_home(&file, uid, gid).is_err());
        assert!(create_home(dir.path(), uid, gid).is_ok());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        assert!(create_home(&link, uid, gid).is_ok());
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("missing"), &dangling).unwrap();
        assert!(create_home(&dangling, uid, gid).is_err());
        let home = dir.path().join("home");
        create_home(&home, uid, gid).unwrap();
        assert!(home.is_dir());
    }

    #[test]
    fn parses_dscl_output() {
        let search = "_appserverusr\t\tGroupMembership = (\n    \"_mbsetupuser\",\n    jdx\n)\nadmin\t\tGroupMembership = (\n    root,\n    jdx\n)\n";
        assert_eq!(parse_dscl_search(search), vec!["_appserverusr", "admin"]);
        assert!(parse_dscl_search("").is_empty());
        assert_eq!(
            parse_dscl_attribute("PrimaryGroupID: 450\n", "PrimaryGroupID").as_deref(),
            Some("450")
        );
        assert_eq!(
            parse_dscl_attribute("No such key: IsHidden\n", "IsHidden"),
            None
        );
        assert_eq!(
            parse_dscl_attribute("IsHidden: 1\n", "IsHidden").as_deref(),
            Some("1")
        );
        assert_eq!(
            parse_dscl_attribute("dsAttrTypeNative:IsHidden: 1\n", "IsHidden").as_deref(),
            Some("1")
        );
    }
}
