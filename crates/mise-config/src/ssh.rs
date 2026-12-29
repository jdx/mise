use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::schema::refs;

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

/// SSH trust for this machine: the keys that may log in as each user, the hardware-held key each user logs in elsewhere with, and the current user's client Host entries
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
pub struct SshTomlConfig {
    /// the public keys that may log in as each user, keyed by user name; written to that user's ~/.ssh/authorized_keys
    #[serde(default)]
    #[schemars(extend("propertyNames" = {
        "pattern": "^[A-Za-z0-9_][A-Za-z0-9_.-]*\\$?$",
        "description": "a local user name"
    }))]
    pub authorized_keys: IndexMap<String, AuthorizedKeysTomlConfig>,
    /// an SSH key each user holds in this machine's hardware, keyed by user name: the Secure Enclave on macOS, the TPM on Linux; created when missing, never replaced or deleted
    #[serde(default)]
    #[schemars(extend("propertyNames" = {
        "pattern": "^[A-Za-z0-9_][A-Za-z0-9_.-]*\\$?$",
        "description": "a local user name"
    }))]
    pub hardware_keys: IndexMap<String, HardwareKeyTomlConfig>,
    /// Host entries mise keeps in a marked region of the current user's ~/.ssh/config, keyed by the Host pattern, such as "*" or "ci-* !ci-old"
    #[serde(default)]
    #[schemars(extend("propertyNames" = {
        "pattern": "^[^\\s\"#][^\"#\\n\\r]*$",
        "description": "one or more ssh_config Host patterns, separated by spaces"
    }))]
    pub config: IndexMap<String, SshHostTomlConfig>,
}

/// the file name a hardware key has when the config does not set one
pub const DEFAULT_HARDWARE_KEY_NAME: &str = "id_hardware";

/// an SSH key one user holds in this machine's hardware
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, JsonSchema)]
pub struct HardwareKeyTomlConfig {
    /// file name of the key in the user's ~/.ssh; the public key is this name with .pub
    #[serde(default = "default_hardware_key_name")]
    #[schemars(regex(pattern = r"^[A-Za-z0-9_][A-Za-z0-9_.-]*$"))]
    pub name: String,
    /// OS or OS/arch selectors; entries on other platforms are skipped
    #[serde(default, deserialize_with = "crate::packages::deserialize_package_os")]
    #[schemars(schema_with = "refs::os_filter")]
    pub os: Vec<String>,
}

fn default_hardware_key_name() -> String {
    DEFAULT_HARDWARE_KEY_NAME.to_string()
}

/// the public keys that may log in as one user
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, JsonSchema)]
pub struct AuthorizedKeysTomlConfig {
    /// authorized_keys lines: optional options, the key type, the base64 key and an optional comment
    #[serde(default)]
    pub keys: Vec<String>,
    /// files of authorized_keys lines, such as .pub files, relative to the declaring config file or starting with ~/; blank lines and # comments are skipped
    #[serde(default)]
    pub key_files: Vec<String>,
    /// "ensure" adds the declared keys and keeps the others; "exact" writes only the declared keys and removes every other one, after a backup
    #[serde(default)]
    pub mode: AuthorizedKeysMode,
    /// OS or OS/arch selectors; entries on other platforms are skipped
    #[serde(default, deserialize_with = "crate::packages::deserialize_package_os")]
    #[schemars(schema_with = "refs::os_filter")]
    pub os: Vec<String>,
}

/// how mise treats keys in authorized_keys that the config does not declare
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizedKeysMode {
    /// add the declared keys that are missing and keep every other key
    #[default]
    Ensure,
    /// keep only the declared keys; the previous file is saved next to it first
    Exact,
}

/// one Host entry in ~/.ssh/config
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, JsonSchema)]
// an entry must write at least one option; `os` alone writes nothing
#[schemars(extend("anyOf" = [
    {"required": ["hostname"]},
    {"required": ["user"]},
    {"required": ["port"]},
    {"required": ["identity_agent"]},
    {"required": ["identity_file"]},
    {"required": ["identities_only"]},
    {"required": ["security_key_provider"]}
]))]
pub struct SshHostTomlConfig {
    /// HostName: the real host name or address to connect to
    pub hostname: Option<String>,
    /// User: the user to log in as
    pub user: Option<String>,
    /// Port: the port to connect to
    #[schemars(range(min = 1))]
    pub port: Option<u16>,
    /// IdentityAgent: the agent socket to use, such as ~/.ssh/tpm-agent.sock; "secretive" and "1password" name those apps' macOS sockets, and "none" turns the agent off
    pub identity_agent: Option<String>,
    /// IdentityFile: the key to offer; for a key held by an agent, the .pub file picks it
    pub identity_file: Option<String>,
    /// IdentitiesOnly: offer only the configured identity, not every key the agent holds
    pub identities_only: Option<bool>,
    /// SecurityKeyProvider: the library that reaches a security key; /usr/lib/ssh-keychain.dylib is the Mac's Secure Enclave
    pub security_key_provider: Option<String>,
    /// OS or OS/arch selectors; entries on other platforms are skipped
    #[serde(default, deserialize_with = "crate::packages::deserialize_package_os")]
    #[schemars(schema_with = "refs::os_filter")]
    pub os: Vec<String>,
}
