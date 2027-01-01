//! `[bootstrap.users]` and `[bootstrap.groups]` for the local accounts of a Windows computer.
//!
//! Windows accounts have no numeric IDs, primary group, or login shell to choose, so the keys for
//! those do not apply. As every Linux and macOS user needs `group`, an entry for one is told from
//! an entry for Windows, and a full run leaves it out.

use std::collections::BTreeSet;

use indexmap::IndexMap;
use jdx_err::{Context, Result, bail};

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourcePlan};
use crate::windows_accounts as windows;
use crate::windows_security::{ELEVATION_HINT, Sid, is_elevated};

pub use mise_bootstrap::AccountState;
pub use mise_config::accounts::{GroupTomlConfig, UserTomlConfig};

/// Whether this host can manage `[bootstrap.users]` and `[bootstrap.groups]`.
pub const SUPPORTED: bool = true;

/// How long Windows lets a user's name be.
const USER_NAME_LIMIT: usize = 20;

#[derive(Clone, Debug)]
pub struct GroupRequest {
    pub name: String,
    pub state: AccountState,
    /// The SID of the group, when it exists.
    current: Option<Sid>,
}

#[derive(Clone, Debug)]
pub struct UserRequest {
    pub name: String,
    pub state: AccountState,
    /// Always `None`: Windows has no primary group to choose.
    pub group: Option<String>,
    pub groups: Option<BTreeSet<String>>,
    exclusive_groups: bool,
    comment: Option<String>,
    current: Option<CurrentUser>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CurrentUser {
    sid: Sid,
    full_name: String,
    groups: BTreeSet<String>,
    /// Whether mise runs as this user.
    runs_mise: bool,
}

/// The users whose lingering is turned off later; there are none here.
#[derive(Debug, Default)]
pub struct HeldLinger {}

impl HeldLinger {
    pub fn is_empty(&self) -> bool {
        true
    }

    pub fn turn_off(self, _yes: bool) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
pub struct AccountRequests {
    pub groups: Vec<GroupRequest>,
    pub users: Vec<UserRequest>,
}

impl AccountRequests {
    /// Leave these accounts' own entries as they are.
    pub fn leave_users(&mut self, users: &[String]) {
        self.users.retain(|user| !users.contains(&user.name));
    }

    /// The users whose lingering is turned off later: none here.
    pub fn hold_linger_off(&mut self) -> HeldLinger {
        HeldLinger {}
    }
}

/// A change to one account.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Action {
    CreateGroup(String),
    RemoveGroup(String),
    CreateUser {
        name: String,
        full_name: Option<String>,
        groups: Vec<String>,
    },
    UpdateUser {
        name: String,
        sid: Sid,
        full_name: Option<String>,
        join: Vec<String>,
        leave: Vec<String>,
    },
    RemoveUser {
        name: String,
        sid: Sid,
    },
}

/// The declared entries, the most local one for each name.
#[derive(Default)]
struct Declared {
    groups: IndexMap<String, GroupTomlConfig>,
    users: IndexMap<String, UserTomlConfig>,
}

impl Declared {
    fn from_config(config: &Config) -> Self {
        let mut declared = Self::default();
        for cf in config.config_files().values() {
            if let Some(bootstrap) = cf.bootstrap_config() {
                for (name, group) in bootstrap.groups {
                    declared.groups.entry(name).or_insert(group);
                }
                for (name, user) in bootstrap.users {
                    declared.users.entry(name).or_insert(user);
                }
            }
        }
        declared
    }

    /// Take out the entries for Linux and macOS, one message each: those that set what only
    /// these have, and the groups that only such users name.
    fn leave_out_unix(&mut self) -> Vec<String> {
        let mut messages = vec![];
        let mut unix_groups = BTreeSet::new();
        self.users.retain(|name, user| {
            let Some(key) = unix_user_key(user) else {
                return true;
            };
            messages.push(format!("user {name}: Windows has no {key}"));
            unix_groups.extend(user.group.iter().cloned());
            unix_groups.extend(user.groups.iter().flatten().cloned());
            false
        });
        for user in self.users.values() {
            for group in user.groups.iter().flatten() {
                unix_groups.remove(group);
            }
        }
        self.groups.retain(|name, group| {
            let reason = match unix_group_key(group) {
                Some(key) => format!("Windows has no {key}"),
                None if unix_groups.contains(name) => {
                    "only users that are left out are in it".to_string()
                }
                None => return true,
            };
            messages.push(format!("group {name}: {reason}"));
            false
        });
        messages
    }

    fn requests(self) -> Result<AccountRequests> {
        let groups = self
            .groups
            .into_iter()
            .map(|(name, config)| GroupRequest::from_toml(name, &config))
            .collect::<Result<Vec<_>>>()?;
        let users = self
            .users
            .into_iter()
            .map(|(name, config)| UserRequest::from_toml(name, config, &groups))
            .collect::<Result<Vec<_>>>()?;
        refuse_repeated_names(&groups, &users)?;
        Ok(AccountRequests { groups, users })
    }
}

/// The first key that is set and has no meaning on Windows.
fn unix_user_key(user: &UserTomlConfig) -> Option<&'static str> {
    [
        ("group", user.group.is_some()),
        ("uid", user.uid.is_some()),
        ("home", user.home.is_some()),
        ("shell", user.shell.is_some()),
        ("system", user.system),
        ("create_home", user.create_home.is_some()),
        ("move_home", user.move_home),
        ("remove_home", user.remove_home),
        ("hidden", user.hidden.is_some()),
        ("subuids", user.subuids.is_some()),
        ("subgids", user.subgids.is_some()),
        ("linger", user.linger.is_some()),
    ]
    .into_iter()
    .find_map(|(key, set)| set.then_some(key))
}

fn unix_group_key(group: &GroupTomlConfig) -> Option<&'static str> {
    [("gid", group.gid.is_some()), ("system", group.system)]
        .into_iter()
        .find_map(|(key, set)| set.then_some(key))
}

/// Windows ignores the case of a name, and a user and a group cannot share one.
fn refuse_repeated_names(groups: &[GroupRequest], users: &[UserRequest]) -> Result<()> {
    let mut names = IndexMap::new();
    let entries = groups
        .iter()
        .map(|group| ("group", &group.name, group.state))
        .chain(users.iter().map(|user| ("user", &user.name, user.state)))
        .filter(|(.., state)| *state == AccountState::Present);
    for (kind, name, _) in entries {
        if let Some((other_kind, other)) = names.insert(name.to_lowercase(), (kind, name)) {
            bail!(
                "bootstrap {other_kind} '{other}' and {kind} '{name}' have the same name, which Windows does not allow"
            );
        }
    }
    Ok(())
}

pub fn requests_from_config(config: &Config) -> Result<AccountRequests> {
    Declared::from_config(config).requests()
}

/// The accounts for a run that applies other parts too. A config shared with Linux or macOS
/// declares accounts for those, which are left out with a warning.
pub fn prepare_requests_from_config(config: &Config) -> Result<AccountRequests> {
    let mut declared = Declared::from_config(config);
    for message in declared.leave_out_unix() {
        warn_once!("accounts: skipping {message}");
    }
    declared.requests()
}

fn validate_name(kind: &str, name: &str, limit: usize) -> Result<()> {
    let base = name.strip_suffix('$').unwrap_or(name);
    if name.len() > limit
        || !base.starts_with(|first: char| first == '_' || first.is_ascii_alphabetic())
        || !base.chars().all(|character| {
            character == '_' || character == '-' || character.is_ascii_alphanumeric()
        })
    {
        bail!(
            "invalid bootstrap {kind} name '{name}': use at most {limit} ASCII letters, digits, '_' or '-', with an optional trailing '$'"
        );
    }
    Ok(())
}

impl GroupRequest {
    fn from_toml(name: String, config: &GroupTomlConfig) -> Result<Self> {
        validate_name("group", &name, 32)?;
        if let Some(key) = unix_group_key(config) {
            bail!("bootstrap group '{name}' sets {key}, which Windows does not have");
        }
        let exists = windows::group(&name)
            .wrap_err_with(|| format!("failed to look up group '{name}'"))?
            .is_some();
        let current = if exists { Sid::lookup(&name)? } else { None };
        Ok(Self {
            name,
            state: config.state,
            current,
        })
    }

    pub(crate) fn plan(&self) -> ResourcePlan {
        let (current, action) = match (&self.current, self.state) {
            (None, AccountState::Absent) => ("absent", ResourceAction::Noop),
            (None, AccountState::Present) => ("absent", ResourceAction::Create),
            (Some(_), AccountState::Present) => ("present", ResourceAction::Noop),
            (Some(sid), AccountState::Absent) if sid.is_built_in() => {
                ("present; it is part of Windows", ResourceAction::Unknown)
            }
            (Some(_), AccountState::Absent) => ("present", ResourceAction::Remove),
        };
        let desired = match self.state {
            AccountState::Present => "present",
            AccountState::Absent => "absent",
        };
        with_rights(ResourcePlan::new(
            ResourceId::new("group", &self.name),
            current,
            desired,
            action,
        ))
    }

    fn action(&self) -> Option<Action> {
        match self.plan().action {
            ResourceAction::Create => Some(Action::CreateGroup(self.name.clone())),
            ResourceAction::Remove => Some(Action::RemoveGroup(self.name.clone())),
            _ => None,
        }
    }
}

/// Mark a change that this process may not make.
fn with_rights(mut plan: ResourcePlan) -> ResourcePlan {
    plan.needs_sudo = !is_elevated()
        && matches!(
            plan.action,
            ResourceAction::Create | ResourceAction::Update | ResourceAction::Remove
        );
    plan
}

/// The name of the group that `reference`, a name or a SID, stands for: one that exists, or one
/// that the config declares.
fn resolve_group(user: &str, reference: &str, groups: &[GroupRequest]) -> Result<String> {
    let declared = groups
        .iter()
        .find(|group| group.name.eq_ignore_ascii_case(reference));
    if let Some(group) = declared {
        if group.state == AccountState::Absent {
            bail!("bootstrap user '{user}' requires group '{reference}', but that group is absent");
        }
        return Ok(group.name.clone());
    }
    let name = match Sid::lookup(reference)? {
        // A name stays as it is: looking up its SID can lead to an account of a domain.
        Some(sid) if sid.is_written_as(reference) => sid.name(),
        _ => reference.to_string(),
    };
    windows::group(&name)
        .wrap_err_with(|| format!("failed to look up group '{reference}'"))?
        .ok_or_else(|| {
            jdx_err::err!("bootstrap user '{user}' requires undeclared group '{reference}'")
        })
}

impl UserRequest {
    fn from_toml(name: String, config: UserTomlConfig, groups: &[GroupRequest]) -> Result<Self> {
        validate_name("user", &name, USER_NAME_LIMIT)?;
        if let Some(key) = unix_user_key(&config) {
            let instead = if key == "group" {
                "; list its groups in groups"
            } else {
                ""
            };
            bail!("bootstrap user '{name}' sets {key}, which Windows does not have{instead}");
        }
        if config.state == AccountState::Absent
            && (config.groups.is_some() || config.exclusive_groups || config.comment.is_some())
        {
            bail!("absent bootstrap user '{name}' may only set state");
        }
        if config.exclusive_groups && config.groups.is_none() {
            bail!("bootstrap user '{name}' sets exclusive_groups without groups");
        }
        if config
            .comment
            .as_ref()
            .is_some_and(|comment| comment.contains([':', '\n', '\r']))
        {
            bail!("bootstrap user '{name}' comment must not contain ':', CR, or LF");
        }
        let groups = config
            .groups
            .map(|names| {
                names
                    .iter()
                    .map(|group| resolve_group(&name, group, groups))
                    .collect::<Result<BTreeSet<_>>>()
            })
            .transpose()?;
        let current = CurrentUser::look(&name)
            .wrap_err_with(|| format!("failed to look up user '{name}'"))?;
        Ok(Self {
            name,
            state: config.state,
            group: None,
            groups,
            exclusive_groups: config.exclusive_groups,
            comment: config.comment,
            current,
        })
    }

    pub(crate) fn plan(&self) -> ResourcePlan {
        let (current, action) = match (&self.current, self.state) {
            (None, AccountState::Absent) => ("absent".to_string(), ResourceAction::Noop),
            (None, AccountState::Present) => ("absent".to_string(), ResourceAction::Create),
            (Some(user), AccountState::Absent) => {
                let (reason, action) = if user.sid.is_built_in() {
                    ("; it is part of Windows", ResourceAction::Unknown)
                } else if user.runs_mise {
                    ("; mise runs as this user", ResourceAction::Unknown)
                } else {
                    ("", ResourceAction::Remove)
                };
                (format!("present{reason}"), action)
            }
            (Some(user), AccountState::Present) => {
                let current = format!(
                    "present; groups {}; comment {}",
                    user.groups.iter().cloned().collect::<Vec<_>>().join(","),
                    user.full_name
                );
                match self.update(user) {
                    None => (current, ResourceAction::Noop),
                    Some(_) if user.sid.is_built_in() => (
                        format!("{current}; it is part of Windows"),
                        ResourceAction::Unknown,
                    ),
                    Some(_) => (current, ResourceAction::Update),
                }
            }
        };
        with_rights(ResourcePlan::new(
            ResourceId::new("user", &self.name),
            current,
            self.desired(),
            action,
        ))
    }

    fn desired(&self) -> String {
        if self.state == AccountState::Absent {
            return "absent; preserve profile".to_string();
        }
        let mut desired = "present".to_string();
        if let Some(groups) = &self.groups {
            desired.push_str(&format!(
                "; {} groups {}",
                if self.exclusive_groups {
                    "exact"
                } else {
                    "additional"
                },
                groups.iter().cloned().collect::<Vec<_>>().join(",")
            ));
        }
        if let Some(comment) = &self.comment {
            desired.push_str(&format!("; comment {comment}"));
        }
        desired
    }

    /// The change that an existing user needs.
    fn update(&self, user: &CurrentUser) -> Option<Action> {
        let missing_from = |names: &BTreeSet<String>, others: &BTreeSet<String>| {
            names
                .iter()
                .filter(|name| !others.iter().any(|other| other.eq_ignore_ascii_case(name)))
                .cloned()
                .collect::<Vec<_>>()
        };
        let (join, leave) = match &self.groups {
            None => (vec![], vec![]),
            Some(groups) => (
                missing_from(groups, &user.groups),
                if self.exclusive_groups {
                    missing_from(&user.groups, groups)
                } else {
                    vec![]
                },
            ),
        };
        let full_name = self
            .comment
            .clone()
            .filter(|comment| *comment != user.full_name);
        (full_name.is_some() || !join.is_empty() || !leave.is_empty()).then(|| Action::UpdateUser {
            name: self.name.clone(),
            sid: user.sid.clone(),
            full_name,
            join,
            leave,
        })
    }

    fn action(&self) -> Option<Action> {
        match (self.plan().action, &self.current) {
            (ResourceAction::Create, _) => Some(Action::CreateUser {
                name: self.name.clone(),
                full_name: self.comment.clone(),
                groups: self.groups.iter().flatten().cloned().collect(),
            }),
            (ResourceAction::Update, Some(user)) => self.update(user),
            (ResourceAction::Remove, Some(user)) => Some(Action::RemoveUser {
                name: self.name.clone(),
                sid: user.sid.clone(),
            }),
            _ => None,
        }
    }

    /// Always `None`: Windows has no primary group to choose.
    pub(crate) fn current_primary_group(&self) -> Option<&str> {
        None
    }
}

impl CurrentUser {
    fn look(name: &str) -> std::io::Result<Option<Self>> {
        let Some(user) = windows::user(name)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            runs_mise: user.sid == Sid::current_user()?,
            sid: user.sid,
            full_name: user.full_name,
            groups: windows::groups_of(name)?.into_iter().collect(),
        }))
    }
}

pub fn plans(requests: &AccountRequests) -> Vec<ResourcePlan> {
    requests
        .groups
        .iter()
        .map(GroupRequest::plan)
        .chain(requests.users.iter().map(UserRequest::plan))
        .collect()
}

/// The planned changes in the order in which to make them: groups before the users in them, and
/// removals last.
fn ordered(requests: &AccountRequests) -> Vec<(ResourcePlan, Option<Action>)> {
    let groups = |state| {
        requests
            .groups
            .iter()
            .filter(move |group| group.state == state)
            .map(|group| (group.plan(), group.action()))
    };
    let users = |state| {
        requests
            .users
            .iter()
            .filter(move |user| user.state == state)
            .map(|user| (user.plan(), user.action()))
    };
    groups(AccountState::Present)
        .chain(users(AccountState::Present))
        .chain(users(AccountState::Absent))
        .chain(groups(AccountState::Absent))
        .collect()
}

pub fn apply(requests: &AccountRequests, dry_run: bool, yes: bool) -> Result<bool> {
    let changes = ordered(requests);
    let mut unknown = false;
    for (plan, _) in &changes {
        if plan.action == ResourceAction::Unknown {
            if !dry_run {
                bail!(
                    "refusing unsafe change to bootstrap {} ({}); inspect `mise bootstrap plan`",
                    plan.id,
                    plan.current
                );
            }
            warn!(
                "would not change {}: current {}, desired {} (manual action required)",
                plan.id, plan.current, plan.desired
            );
            unknown = true;
        } else if plan.needs_sudo && !dry_run {
            // Nothing has changed yet.
            bail!("cannot change {}: {ELEVATION_HINT}", plan.id);
        }
    }
    let actions = changes
        .into_iter()
        .filter_map(|(_, action)| action)
        .collect::<Vec<_>>();
    if dry_run {
        for action in &actions {
            miseprintln!("would {}", action.description());
        }
    }
    if actions.is_empty() {
        if !unknown {
            info!("accounts: already converged");
        }
        return Ok(true);
    }
    if dry_run {
        return Ok(true);
    }
    if mise_ui::prompt::should_ask(yes)
        && !mise_ui::prompt::confirm(format!("accounts: apply {} change(s)?", actions.len()))?
            .is_yes()
    {
        info!("accounts: skipped");
        return Ok(false);
    }
    for action in actions {
        let description = action.description();
        info!("accounts: {description}");
        action
            .run()
            .wrap_err_with(|| format!("failed to {description}"))?;
    }
    info!("accounts: applied changes");
    Ok(true)
}

impl Action {
    fn description(&self) -> String {
        match self {
            Self::CreateGroup(name) => format!("create group {name}"),
            Self::RemoveGroup(name) => format!("remove group {name}"),
            Self::CreateUser { name, groups, .. } if groups.is_empty() => {
                format!("create user {name}")
            }
            Self::CreateUser { name, groups, .. } => {
                format!("create user {name} in {}", groups.join(", "))
            }
            Self::UpdateUser {
                name,
                full_name,
                join,
                leave,
                ..
            } => {
                let mut changes = vec![];
                if let Some(full_name) = full_name {
                    changes.push(format!("set its full name to '{full_name}'"));
                }
                if !join.is_empty() {
                    changes.push(format!("add it to {}", join.join(", ")));
                }
                if !leave.is_empty() {
                    changes.push(format!("remove it from {}", leave.join(", ")));
                }
                format!("update user {name}: {}", changes.join("; "))
            }
            Self::RemoveUser { name, .. } => format!("remove user {name}, keeping its profile"),
        }
    }

    fn run(self) -> Result<()> {
        match self {
            Self::CreateGroup(name) => windows::add_group(&name)?,
            Self::RemoveGroup(name) => windows::remove_group(&name)?,
            Self::CreateUser {
                name,
                full_name,
                groups,
            } => {
                windows::add_user(&name)?;
                if let Err(error) = set_up(&name, full_name.as_deref(), &groups) {
                    // So that the next run creates it again.
                    if let Err(left) = windows::remove_user(&name) {
                        warn!("accounts: user {name} was created only in part: {left}");
                    }
                    return Err(error);
                }
            }
            Self::UpdateUser {
                name,
                sid,
                full_name,
                join,
                leave,
            } => {
                expect_user(&name, &sid)?;
                if let Some(full_name) = full_name {
                    windows::set_full_name(&name, &full_name)?;
                }
                join_groups(&sid, &join)?;
                for group in leave {
                    windows::remove_member(&group, &sid)
                        .wrap_err_with(|| format!("failed to remove it from {group}"))?;
                }
            }
            Self::RemoveUser { name, sid } => {
                expect_user(&name, &sid)?;
                windows::remove_user(&name)?;
            }
        }
        Ok(())
    }
}

fn set_up(name: &str, full_name: Option<&str>, groups: &[String]) -> Result<()> {
    if let Some(full_name) = full_name {
        windows::set_full_name(name, full_name)?;
    }
    let Some(user) = windows::user(name)? else {
        bail!("it is gone again");
    };
    join_groups(&user.sid, groups)
}

fn join_groups(user: &Sid, groups: &[String]) -> Result<()> {
    for group in groups {
        windows::add_member(group, user)
            .wrap_err_with(|| format!("failed to add it to {group}"))?;
    }
    Ok(())
}

/// Check that the name still stands for the user that was looked at.
fn expect_user(name: &str, sid: &Sid) -> Result<()> {
    match windows::user(name)? {
        Some(user) if user.sid == *sid => Ok(()),
        _ => bail!("it changed since mise looked at it; run mise again"),
    }
}

pub fn apply_privileged_plan_from_stdin() -> Result<()> {
    bail!("mise does not ask for administrator rights on Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared(toml: &str) -> Declared {
        #[derive(serde::Deserialize)]
        struct Sections {
            #[serde(default)]
            groups: IndexMap<String, GroupTomlConfig>,
            #[serde(default)]
            users: IndexMap<String, UserTomlConfig>,
        }
        let Sections { groups, users } = toml::from_str(toml).unwrap();
        Declared { groups, users }
    }

    fn error(toml: &str) -> String {
        declared(toml).requests().unwrap_err().to_string()
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(ToString::to_string).collect()
    }

    fn existing(mut user: UserRequest, sid: &str, groups: &[&str]) -> UserRequest {
        user.current = Some(CurrentUser {
            sid: Sid::lookup(sid).unwrap().unwrap(),
            full_name: "Old".to_string(),
            groups: set(groups),
            runs_mise: false,
        });
        user
    }

    fn user(toml: &str) -> UserRequest {
        let mut requests = declared(&format!("[groups.mise-a]\n[users.mise-test]\n{toml}"))
            .requests()
            .unwrap();
        requests.users.remove(0)
    }

    const SID: &str = "S-1-5-21-1-2-3-1001";

    #[test]
    fn leaves_out_the_accounts_of_other_systems() {
        let mut declared = declared(
            r#"
            [groups.deploy]
            [groups.shared]
            [groups.numbered]
            gid = 900
            [groups.ours]
            [users.deploy]
            group = "deploy"
            groups = ["shared"]
            [users.gone]
            state = "absent"
            [users.runner]
            groups = ["shared"]
            "#,
        );
        let messages = declared.leave_out_unix();
        assert_eq!(
            declared.users.keys().collect::<Vec<_>>(),
            ["gone", "runner"]
        );
        assert_eq!(
            declared.groups.keys().collect::<Vec<_>>(),
            ["shared", "ours"]
        );
        assert_eq!(
            messages,
            [
                "user deploy: Windows has no group",
                "group deploy: only users that are left out are in it",
                "group numbered: Windows has no gid",
            ]
        );
    }

    #[test]
    fn refuses_what_windows_does_not_have() {
        let message = error("[users.deploy]\ngroup = \"deploy\"");
        assert!(message.contains("list its groups in groups"), "{message}");
        assert!(error("[groups.deploy]\nsystem = true").contains("sets system"));
        for bad in [
            "[users.a-name-of-21-characte]",
            "[users.x]\nexclusive_groups = true",
            "[users.x]\nstate = \"absent\"\ngroups = []",
            "[users.x]\ncomment = \"a:b\"",
            "[users.x]\ngroups = [\"mise-no-such-group\"]",
            "[groups.g]\nstate = \"absent\"\n[users.x]\ngroups = [\"G\"]",
        ] {
            error(bad);
        }
        assert!(error("[groups.X]\n[users.x]").contains("same name"));
    }

    #[test]
    fn a_new_user_is_created_in_its_groups() {
        let request = user("groups = [\"MISE-A\", \"S-1-5-32-545\"]\ncomment = \"CI\"");
        let users = Sid::lookup("S-1-5-32-545").unwrap().unwrap().name();
        assert_eq!(request.plan().action, ResourceAction::Create);
        assert_eq!(request.plan().needs_sudo, !is_elevated());
        let Some(Action::CreateUser {
            full_name, groups, ..
        }) = request.action()
        else {
            panic!("not created");
        };
        assert_eq!(full_name.as_deref(), Some("CI"));
        assert_eq!(
            groups.into_iter().collect::<BTreeSet<_>>(),
            set(&["mise-a", users.as_str()])
        );
    }

    #[test]
    fn an_existing_user_gets_only_what_differs() {
        let same = existing(user("groups = [\"mise-a\"]"), SID, &["MISE-A", "other"]);
        assert_eq!(same.plan().action, ResourceAction::Noop);
        assert_eq!(same.action(), None);

        let exact = existing(
            user("groups = [\"mise-a\"]\nexclusive_groups = true\ncomment = \"New\""),
            SID,
            &["other"],
        );
        assert_eq!(exact.plan().action, ResourceAction::Update);
        assert_eq!(
            exact.action().unwrap().description(),
            "update user mise-test: set its full name to 'New'; add it to mise-a; remove it from other"
        );
    }

    #[test]
    fn keeps_the_accounts_of_windows_and_the_one_that_runs_mise() {
        let administrator = "S-1-5-21-1-2-3-500";
        let absent = || user("state = \"absent\"");
        let removed = existing(absent(), SID, &[]);
        assert_eq!(removed.plan().action, ResourceAction::Remove);
        let built_in = existing(absent(), administrator, &[]);
        assert_eq!(built_in.plan().action, ResourceAction::Unknown);
        let changed = existing(user("comment = \"New\""), administrator, &[]);
        assert_eq!(changed.plan().action, ResourceAction::Unknown);
        let mut own = existing(absent(), SID, &[]);
        own.current.as_mut().unwrap().runs_mise = true;
        assert_eq!(own.plan().action, ResourceAction::Unknown);
        let requests = AccountRequests {
            groups: vec![],
            users: vec![own],
        };
        assert!(apply(&requests, false, true).is_err());
        assert!(apply(&requests, true, true).is_ok());
    }

    #[test]
    fn removals_come_last_and_users_before_their_groups() {
        let requests = declared(
            r#"
            [groups.mise-old]
            state = "absent"
            [groups.mise-new]
            [users.mise-old-user]
            state = "absent"
            [users.mise-new-user]
            groups = ["mise-new"]
            "#,
        )
        .requests()
        .unwrap();
        let order = ordered(&requests)
            .iter()
            .map(|(plan, _)| plan.id.to_string())
            .collect::<Vec<_>>();
        let expected = ["mise-new", "mise-new-user", "mise-old-user", "mise-old"];
        for (id, name) in order.iter().zip(expected) {
            assert!(id.ends_with(name), "{order:?}");
        }
    }
}
