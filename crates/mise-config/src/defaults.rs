// The host scope is part of a preference's identity.
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum HostScope {
    #[default]
    Any,
    Current,
}

/// Whose preferences an entry writes: the user's own, or the machine-wide ones in
/// /Library/Preferences that every user reads.
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DefaultsScope {
    #[default]
    User,
    System,
}
