use std::collections::BTreeSet;

use jdx_err::{Result, bail};

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourcePlan};

pub use mise_bootstrap::AccountState;
pub use mise_config::accounts::{GroupTomlConfig, UserTomlConfig};

/// Whether this host can manage `[bootstrap.users]` and `[bootstrap.groups]`.
pub const SUPPORTED: bool = false;

#[derive(Clone, Debug)]
pub struct GroupRequest {
    pub name: String,
    pub state: AccountState,
}

#[derive(Clone, Debug)]
pub struct UserRequest {
    pub name: String,
    pub state: AccountState,
    pub group: Option<String>,
    pub groups: Option<BTreeSet<String>>,
}

impl UserRequest {
    /// A user that `[bootstrap.users]` declares absent, for tests elsewhere in
    /// the crate. Only Unix tests use it.
    #[cfg(all(test, unix))]
    pub(crate) fn absent(name: &str) -> Self {
        Self {
            name: name.to_string(),
            state: AccountState::Absent,
            group: None,
            groups: None,
        }
    }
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

impl GroupRequest {
    pub(crate) fn plan(&self) -> ResourcePlan {
        ResourcePlan::new(
            ResourceId::new("group", &self.name),
            "unsupported",
            "unsupported",
            ResourceAction::Unknown,
        )
    }
}

impl UserRequest {
    pub(crate) fn plan(&self) -> ResourcePlan {
        ResourcePlan::new(
            ResourceId::new("user", &self.name),
            "unsupported",
            "unsupported",
            ResourceAction::Unknown,
        )
    }

    pub(crate) fn current_primary_group(&self) -> Option<&str> {
        None
    }
}

pub fn requests_from_config(config: &Config) -> Result<AccountRequests> {
    if accounts_configured(config) {
        bail!("bootstrap users and groups are only supported on Linux and macOS");
    }
    Ok(AccountRequests::default())
}

pub fn prepare_requests_from_config(config: &Config) -> Result<AccountRequests> {
    if accounts_configured(config) {
        warn!("ignoring [bootstrap.users] and [bootstrap.groups] on this platform");
    }
    Ok(AccountRequests::default())
}

pub fn plans(_requests: &AccountRequests) -> Vec<ResourcePlan> {
    vec![]
}

pub fn apply(requests: &AccountRequests, _dry_run: bool, _yes: bool) -> Result<bool> {
    if !requests.groups.is_empty() || !requests.users.is_empty() {
        bail!("bootstrap users and groups are only supported on Linux and macOS");
    }
    Ok(true)
}

pub fn apply_privileged_plan_from_stdin() -> Result<()> {
    bail!("bootstrap users and groups are only supported on Linux and macOS")
}

fn accounts_configured(config: &Config) -> bool {
    config.config_files().values().any(|cf| {
        cf.bootstrap_config().is_some_and(|bootstrap| {
            for group in bootstrap.groups.values() {
                let _ = (group.state, group.gid, group.system);
            }
            for user in bootstrap.users.values() {
                let _ = (
                    user.state,
                    user.uid,
                    &user.group,
                    &user.groups,
                    user.exclusive_groups,
                    &user.home,
                    &user.shell,
                    &user.comment,
                    user.system,
                    user.create_home,
                    user.move_home,
                    user.remove_home,
                    user.hidden,
                );
            }
            !bootstrap.groups.is_empty() || !bootstrap.users.is_empty()
        })
    })
}
