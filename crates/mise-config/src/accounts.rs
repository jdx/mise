use std::path::PathBuf;

use mise_bootstrap::AccountState;
use schemars::JsonSchema;
use serde::Deserialize;

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

/// local group that bootstrap creates, updates, or removes
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[schemars(extend(
    "if" = {
        "required": ["state"],
        "properties": {"state": {"const": "absent"}},
        "additionalProperties": true
    },
    "then" = {
        "properties": {"gid": false, "system": {"const": false}},
        "additionalProperties": true
    }
))]
pub struct GroupTomlConfig {
    /// whether the group should exist
    #[serde(default)]
    #[schemars(schema_with = "account_state")]
    pub state: AccountState,
    /// numeric group ID; required to create a group on macOS, not on Windows
    #[schemars(range(max = 4294967295u32))]
    pub gid: Option<u32>,
    /// create a system group; Linux only
    #[serde(default)]
    pub system: bool,
}

/// local user that bootstrap creates, updates, or removes
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[schemars(extend("allOf" = [
    {
        "if": {
            "required": ["state"],
            "properties": {"state": {"const": "absent"}},
            "additionalProperties": true
        },
        "then": {
            "properties": {
                "uid": false,
                "group": false,
                "groups": false,
                "home": false,
                "shell": false,
                "comment": false,
                "create_home": false,
                "hidden": false,
                "subuids": false,
                "subgids": false,
                "linger": false,
                "exclusive_groups": {"const": false},
                "system": {"const": false},
                "move_home": {"const": false}
            },
            "additionalProperties": true
        },
        "else": {
            "properties": {"remove_home": {"const": false}},
            "additionalProperties": true
        }
    },
    {
        "if": {
            "required": ["exclusive_groups"],
            "properties": {"exclusive_groups": {"const": true}},
            "additionalProperties": true
        },
        "then": {"required": ["groups"], "additionalProperties": true}
    },
    {
        "if": {
            "required": ["move_home"],
            "properties": {"move_home": {"const": true}},
            "additionalProperties": true
        },
        "then": {"required": ["home"], "additionalProperties": true}
    }
]))]
pub struct UserTomlConfig {
    /// whether the user should exist
    #[serde(default)]
    #[schemars(schema_with = "account_state")]
    pub state: AccountState,
    /// numeric user ID; required to create a user on macOS, not on Windows
    #[schemars(range(max = 4294967295u32))]
    pub uid: Option<u32>,
    /// primary group; required for a present user on Linux and macOS, not on Windows
    #[schemars(length(max = 32), regex(pattern = r"^[A-Za-z_][A-Za-z0-9_.-]*\$?$"))]
    pub group: Option<String>,
    /// supplementary groups; on Windows the local groups, by name or SID
    // Any name that Windows allows for a local group. Linux and macOS allow fewer, which mise
    // checks when it runs: the schema does not know the platform.
    #[schemars(inner(
        length(min = 1, max = 256),
        regex(pattern = r#"^[^"/\\\[\]:;|=,+*?<>\r\n]+$"#)
    ))]
    pub groups: Option<Vec<String>>,
    /// remove the user from supplementary groups not listed in groups
    #[serde(default)]
    pub exclusive_groups: bool,
    /// home directory; an absolute path without '..', ':', CR or LF
    #[schemars(regex(
        pattern = r"^(/(|\.|[^./:\r\n][^/:\r\n]*|\.[^./:\r\n][^/:\r\n]*|\.\.[^/:\r\n]+))+$"
    ))]
    pub home: Option<PathBuf>,
    /// login shell; an absolute path without '..', ':', CR or LF
    #[schemars(regex(
        pattern = r"^(/(|\.|[^./:\r\n][^/:\r\n]*|\.[^./:\r\n][^/:\r\n]*|\.\.[^/:\r\n]+))+$"
    ))]
    pub shell: Option<PathBuf>,
    /// comment (GECOS) field, RealName on macOS, or full name on Windows, without ':', CR or LF
    #[schemars(regex(pattern = r"^[^:\r\n]*$"))]
    pub comment: Option<String>,
    /// create a system user
    #[serde(default)]
    pub system: bool,
    /// create the home directory
    pub create_home: Option<bool>,
    /// move the existing home directory to home
    #[serde(default)]
    pub move_home: bool,
    /// remove the home directory when removing the user
    #[serde(default)]
    pub remove_home: bool,
    /// hide the user from the macOS login window and user lists (IsHidden); macOS only
    pub hidden: Option<bool>,
    /// the user's only sub-UID range in /etc/subuid, for rootless containers; Linux only
    pub subuids: Option<SubordinateIdRange>,
    /// the user's only sub-GID range in /etc/subgid, for rootless containers; Linux only
    pub subgids: Option<SubordinateIdRange>,
    /// keep the user's systemd user manager running from boot, without a login session; Linux only
    pub linger: Option<bool>,
}

/// range of subordinate IDs: start through start + count - 1, ending at 4294967294 or below
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubordinateIdRange {
    /// first ID of the range
    #[schemars(range(max = 4294967294u32))]
    pub start: u32,
    /// number of IDs in the range
    #[schemars(range(min = 1, max = 4294967294u32))]
    pub count: u32,
}

// `AccountState` lives in mise-bootstrap, which does not depend on schemars.
fn account_state(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"enum": ["present", "absent"], "default": "present"})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_accept_every_name_windows_allows() {
        let schema = serde_json::to_value(schemars::schema_for!(UserTomlConfig)).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let valid = |name: &str| {
            validator.is_valid(&serde_json::json!({"group": "main", "groups": [name]}))
        };
        for name in [
            "docker",
            "com.apple.access_ssh",
            "Remote Desktop Users",
            "Benutzer für CI",
            "123Readers",
            "SQLServerMSSQLUser$BUILDHOST$SQLEXPRESS",
            "R&D",
            "S-1-5-32-545",
        ] {
            assert!(valid(name), "{name}");
        }
        for name in ["", "DOMAIN\\readers", "a/b", "a,b", "a:b", "a\nb"] {
            assert!(!valid(name), "{name:?}");
        }
        assert!(!valid(&"a".repeat(257)));
    }
}
