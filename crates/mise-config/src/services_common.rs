use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::schema::refs;

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    #[default]
    Running,
    Stopped,
    // User scope only: the installed service definition is removed.
    Absent,
    // System services and existing user units only: mise enables, disables, or masks the unit
    // but never starts or stops it.
    Unchanged,
}

impl ServiceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Absent => "absent",
            Self::Unchanged => "unchanged",
        }
    }
}

// Which service manager a `[bootstrap.services]` entry targets.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServiceScope {
    // An existing Linux systemd system unit or Windows service.
    #[default]
    System,
    // A service mise defines for the current user: a systemd user unit on Linux, a LaunchAgent
    // on macOS, a Scheduled Task on Windows.
    User,
}

// Restart policy of a user-scope service, with one meaning on every platform.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ServiceRestart {
    // Restart whenever the process exits, even successfully.
    Always,
    // Restart only after a failure.
    #[default]
    OnFailure,
    // Never restart automatically.
    Never,
}

impl ServiceRestart {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::OnFailure => "on-failure",
            Self::Never => "never",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServiceChangeAction {
    Reload,
    Restart,
    #[default]
    ReloadOrRestart,
    None,
}

impl ServiceChangeAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reload => "reload",
            Self::Restart => "restart",
            Self::ReloadOrRestart => "reload-or-restart",
            Self::None => "none",
        }
    }
}

/// existing Linux systemd unit or Windows service that mise starts, stops, enables, or masks (with scope user, an existing systemd user unit), or a user service mise defines from command or builtin
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, JsonSchema)]
#[schemars(extend("not" = {"required": ["builtin", "command"]}))]
pub struct ServiceTomlConfig {
    /// leave this entry out, even if a lower config declares it: mise does nothing to what it names
    #[serde(default)]
    pub skip: bool,
    /// OS or OS/arch selectors; the service is skipped on other platforms
    #[serde(default, deserialize_with = "crate::packages::deserialize_package_os")]
    #[schemars(schema_with = "refs::os_filter")]
    pub os: Vec<String>,
    /// running or stopped; absent removes a user service's definition (user scope only); unchanged sets enabled without starting or stopping the service (system services and existing user units only)
    #[serde(default)]
    pub state: ServiceState,
    /// start the service at boot (system scope) or at login (user scope)
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// keep the service from starting at all: a masked unit on Linux, the startup type Disabled on Windows; system scope only
    #[serde(default)]
    pub masked: bool,
    /// what a running service does when a managed file that notifies it changes; system scope only
    #[serde(default)]
    pub on_change: ServiceChangeAction,
    /// Defaults to system; builtin implies user
    #[serde(default)]
    pub scope: Option<ServiceScope>,
    /// A mise-provided user service
    #[serde(default)]
    #[schemars(extend("enum" = ["history-watch", "tool-update"]))]
    pub builtin: Option<String>,
    /// User service command; mutually exclusive with builtin
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub command: Option<String>,
    /// text the service manager shows for the service; user scope only
    #[serde(default)]
    pub description: Option<String>,
    /// when to restart the process after it exits: on-failure, always, or never; on Windows, always and on-failure both retry failed runs only; user scope only
    #[serde(default)]
    #[schemars(extend("default" = "on-failure"))]
    pub restart: Option<ServiceRestart>,
    /// environment variables for the process; user scope only
    #[serde(default)]
    #[schemars(extend("additionalProperties" = {"type": "string", "description": "value of the environment variable"}))]
    pub environment: IndexMap<String, String>,
    /// directory to run the process in, with ~ expanded; user scope only
    #[serde(default)]
    pub working_directory: Option<String>,
    /// start the service only after `mise bootstrap` installs [tools] and plugin packages; user scope only
    #[serde(default)]
    pub requires_tools: bool,
    /// hold a restart or stop of the running service until a check passes
    #[serde(default)]
    pub restart_when: Option<crate::restart_when::RestartWhenTomlConfig>,
    /// absolute paths that must all exist before mise enables or starts a systemd service
    #[serde(default)]
    #[schemars(inner(length(min = 1), regex(pattern = r"^(?:/|\{[{%])")))]
    pub requires_paths: Vec<String>,
}

impl Default for ServiceTomlConfig {
    fn default() -> Self {
        Self {
            state: ServiceState::Running,
            enabled: true,
            masked: false,
            on_change: ServiceChangeAction::default(),
            scope: None,
            builtin: None,
            command: None,
            description: None,
            restart: None,
            environment: IndexMap::new(),
            working_directory: None,
            requires_tools: false,
            restart_when: None,
            requires_paths: vec![],
            skip: false,
            os: vec![],
        }
    }
}

impl ServiceTomlConfig {
    /// Whether `other` declares the same service. Where both apply, it does not matter which
    /// other platforms each of them names.
    pub fn is_same_as(&self, other: &Self) -> bool {
        let without_os = |config: &Self| Self {
            os: vec![],
            ..config.clone()
        };
        without_os(self) == without_os(other)
    }

    /// The effective scope: explicit `scope`, else `"user"` when a `builtin`
    /// is named, else `"system"`.
    pub fn scope(&self) -> ServiceScope {
        self.scope.unwrap_or(if self.builtin.is_some() {
            ServiceScope::User
        } else {
            ServiceScope::System
        })
    }

    /// A `scope = "user"` entry with neither `command` nor `builtin` manages a unit that already
    /// exists in the systemd user manager, such as one a package installed, rather than defining
    /// a service of its own.
    pub fn adopts_existing_unit(&self) -> bool {
        self.scope() == ServiceScope::User && self.builtin.is_none() && self.command.is_none()
    }

    /// Fields that only apply to user-scope services, when set.
    pub fn user_only_fields(&self) -> Vec<&'static str> {
        [
            (self.builtin.is_some(), "builtin"),
            (self.command.is_some(), "command"),
            (self.description.is_some(), "description"),
            (self.restart.is_some(), "restart"),
            (!self.environment.is_empty(), "environment"),
            (self.working_directory.is_some(), "working_directory"),
            (self.requires_tools, "requires_tools"),
            (self.state == ServiceState::Absent, "state = \"absent\""),
        ]
        .into_iter()
        .filter_map(|(is_set, field)| is_set.then_some(field))
        .collect()
    }
}

fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> ServiceTomlConfig {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn os_takes_one_selector_or_a_list() {
        assert_eq!(parse("os = \"linux\"").os, ["linux"]);
        assert_eq!(
            parse("os = [\"linux\", \"macos/arm64\"]").os,
            ["linux", "macos/arm64"]
        );
        for os in ["[]", "\"\"", "[\"\"]"] {
            let err = toml::from_str::<ServiceTomlConfig>(&format!("os = {os}")).unwrap_err();
            assert!(
                err.to_string()
                    .contains("os must contain at least one non-empty selector"),
                "{err}"
            );
        }
    }

    #[test]
    fn user_scope_without_a_definition_adopts_an_existing_unit() {
        assert!(parse("scope = \"user\"").adopts_existing_unit());
        assert!(parse("scope = \"user\"\nmasked = true").adopts_existing_unit());
        assert!(!parse("scope = \"user\"\ncommand = \"sleep 1\"").adopts_existing_unit());
        assert!(!parse("builtin = \"history-watch\"").adopts_existing_unit());
        assert!(!parse("state = \"running\"").adopts_existing_unit());
    }
}
