use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::Deserialize;

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

/// tools that mise bootstrap installs as another account, with that account's home and environment
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AccountToolsTomlConfig {
    /// tools to install for the account, keyed by tool name (options in brackets, as in "rust[profile=minimal]"); each value is a version or a list of versions
    #[serde(default)]
    #[schemars(extend("propertyNames" = {"minLength": 1}))]
    pub tools: IndexMap<String, AccountToolVersions>,
    /// environment variables the install runs with, such as CARGO_HOME, RUSTUP_HOME or MISE_DATA_DIR; HOME, USER and LOGNAME come from the account and cannot be set, and SHELL (default /bin/sh) and PATH (default: a system path) can be
    #[serde(default)]
    #[schemars(extend("propertyNames" = {"pattern": "^[A-Za-z_][A-Za-z0-9_]*$"}))]
    pub env: IndexMap<String, String>,
    /// absolute path of the mise executable the account runs, such as /usr/local/libexec/mise; defaults to the mise that runs bootstrap, which the account cannot run when it is under your home directory
    #[serde(default)]
    #[schemars(extend("pattern" = "^/"))]
    pub mise: Option<String>,
}

/// a version, or a list of versions
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum AccountToolVersions {
    /// a version, such as "1.91.1", "stable" or "latest"
    One(String),
    /// several versions to install side by side
    Many(Vec<String>),
}

impl AccountToolVersions {
    pub fn versions(&self) -> Vec<String> {
        match self {
            Self::One(version) => vec![version.clone()],
            Self::Many(versions) => versions.clone(),
        }
    }
}
