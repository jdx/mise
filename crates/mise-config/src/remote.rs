use std::path::PathBuf;

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::schema::refs;

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
pub struct RemoteTomlConfig {
    /// local project directory sent to inventory hosts
    pub source: Option<PathBuf>,
    /// OpenSSH client config file passed with `-F`, read instead of `~/.ssh/config` and the system-wide file
    pub ssh_config: Option<PathBuf>,
    /// default ordered config environments loaded by remote bootstrap
    pub mise_env: Option<Vec<String>>,
    /// install the provisioned mise on inventory hosts instead of only staging it
    // `default` keeps the field optional: schemars cannot see the `Option` through `schema_with`.
    #[serde(default)]
    #[schemars(schema_with = "refs::bootstrap_remote_install_mise")]
    pub install_mise: Option<InstallMiseTomlConfig>,
    /// dereference every symbolic link in the source archive
    #[serde(default)]
    pub copy_links: Option<bool>,
    /// source-relative symbolic links to dereference
    #[serde(default)]
    pub copy_link: Vec<PathBuf>,
    /// additional source archive exclusion patterns
    #[serde(default)]
    pub exclude: Vec<String>,
    /// default values for `{{ bootstrap.host.vars }}` on the hosts declared in this file; a host's
    /// own `vars` replace them key by key
    #[serde(default)]
    #[schemars(with = "IndexMap<String, serde_json::Value>")]
    pub vars: IndexMap<String, toml::Value>,
    /// remote bootstrap inventory keyed by target name
    #[serde(default)]
    pub hosts: IndexMap<String, RemoteHostTomlConfig>,
    /// [bootstrap.secrets] inputs resolved on this machine and handed to each host's bootstrap, keyed by secret name
    #[serde(default)]
    pub forward: IndexMap<String, RemoteForwardTomlConfig>,
    /// commands `mise bootstrap remote` runs on this machine, not on the hosts: before and after
    /// the run, and before and after each host
    #[serde(default)]
    pub hooks: RemoteHooksTomlConfig,
    /// apply to the selected hosts in batches, one host at a time by default, and stop the rollout when a host fails its apply or its health check
    #[serde(default)]
    pub rollout: Option<RemoteRolloutTomlConfig>,
}

// A more local config file's key wins, key by key (see `mise_system::remote_rollout`).
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoteRolloutTomlConfig {
    /// hosts applied at the same time in each batch (default: 1); the next batch starts only when every host of this one applied and passed its health check
    #[schemars(range(min = 1))]
    pub batch_size: Option<usize>,
    /// command that must succeed after a host's apply before the rollout moves on; a host's own `health_check` replaces it
    pub health_check: Option<RemoteHealthCheckTomlConfig>,
}

impl RemoteRolloutTomlConfig {
    /// `own` over `lower` (from a less local or an included file), key by key.
    pub fn merged(own: Option<Self>, lower: Option<Self>) -> Option<Self> {
        match (own, lower) {
            (Some(own), Some(lower)) => Some(Self {
                batch_size: own.batch_size.or(lower.batch_size),
                health_check: own.health_check.or(lower.health_check),
            }),
            (own, lower) => own.or(lower),
        }
    }
}

// Exactly one of `local` and `host`; mise also checks that when it reads the table.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("oneOf" = [{ "required": ["local"] }, { "required": ["host"] }]))]
pub struct RemoteHealthCheckTomlConfig {
    /// shell command run on this machine (`sh -c`, or `cmd /C` on Windows), with `MISE_REMOTE_HOST` set to the host's inventory name and `MISE_REMOTE_DESTINATION` to its `[user@]host`; exit status 0 means healthy
    pub local: Option<String>,
    /// shell command run on the host over SSH, with `MISE_REMOTE_HOST` set to its inventory name; exit status 0 means healthy
    pub host: Option<String>,
    /// how long to keep retrying a failing check before the host counts as failed, such as `10m` (default: `5m`, at most 7 days)
    pub timeout: Option<String>,
    /// how long to wait between attempts, such as `15s` (default: `10s`)
    pub interval: Option<String>,
}

// Typed so that a malformed hook fails the config instead of being skipped: a
// `post-run` that silently never runs could leave the fleet switched off. A
// phase this mise does not know gets mise's unknown-key warning.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub struct RemoteHooksTomlConfig {
    /// runs once, before the first host starts; when it fails, no host starts
    #[serde(rename = "pre-run")]
    pub pre_run: Option<RemoteHookTomlConfig>,
    /// runs once, after every host has finished, also when the run failed or was interrupted;
    /// `MISE_BOOTSTRAP_REMOTE_OUTCOME` is `success` or `failure`
    #[serde(rename = "post-run")]
    pub post_run: Option<RemoteHookTomlConfig>,
    /// runs before each host's apply; when it fails, that host fails and is not applied
    #[serde(rename = "pre-host")]
    pub pre_host: Option<RemoteHookTomlConfig>,
    /// runs after each host's apply, also when the apply failed; `MISE_BOOTSTRAP_REMOTE_OUTCOME`
    /// is `success` or `failure`
    #[serde(rename = "post-host")]
    pub post_host: Option<RemoteHookTomlConfig>,
}

// `"cmd"`, `["cmd", ...]` or `{ run = ..., description = "..." }`, like `[bootstrap.hooks]`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum RemoteHookTomlConfig {
    /// shell command run on this machine
    Command(String),
    /// shell commands run on this machine in order; the first that fails stops the hook
    Commands(Vec<String>),
    Table(RemoteHookTableTomlConfig),
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoteHookTableTomlConfig {
    /// shell command, or commands run in order, on this machine
    pub run: RemoteHookCommandsTomlConfig,
    /// printed in place of the command
    pub description: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum RemoteHookCommandsTomlConfig {
    /// shell command
    Command(String),
    /// shell commands run in order; the first that fails stops the hook
    Commands(Vec<String>),
}

impl RemoteHooksTomlConfig {
    /// Add `lower`'s hooks, from a file this one includes: its commands run first, and the merged
    /// hook prints its commands instead of either description, like `[bootstrap.hooks]`.
    pub fn merge_below(&mut self, lower: Self) {
        fn merge(own: &mut Option<RemoteHookTomlConfig>, lower: Option<RemoteHookTomlConfig>) {
            *own = match (lower, own.take()) {
                (Some(lower), Some(own)) => {
                    let (mut commands, _) = lower.into_parts();
                    commands.extend(own.into_parts().0);
                    Some(RemoteHookTomlConfig::Commands(commands))
                }
                (lower, own) => own.or(lower),
            };
        }
        merge(&mut self.pre_run, lower.pre_run);
        merge(&mut self.post_run, lower.post_run);
        merge(&mut self.pre_host, lower.pre_host);
        merge(&mut self.post_host, lower.post_host);
    }
}

impl RemoteHookTomlConfig {
    /// The hook's commands, in order, and its description.
    pub fn into_parts(self) -> (Vec<String>, Option<String>) {
        match self {
            Self::Command(command) => (vec![command], None),
            Self::Commands(commands) => (commands, None),
            Self::Table(table) => {
                let commands = match table.run {
                    RemoteHookCommandsTomlConfig::Command(command) => vec![command],
                    RemoteHookCommandsTomlConfig::Commands(commands) => commands,
                };
                (commands, table.description)
            }
        }
    }
}

// `token = true`, `token = false` or `token = { command = "..." }`. The value
// itself never lives here: `[bootstrap.secrets]` names the variable it goes in.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum RemoteForwardTomlConfig {
    /// forward the value this machine has for the secret (its environment variable, or a --prompt-secrets prompt); false stops a less local config from forwarding it
    Forward(bool),
    Options(RemoteForwardOptionsTomlConfig),
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoteForwardOptionsTomlConfig {
    /// shell command run on this machine before each host's bootstrap, when the secret's environment variable is unset; its standard output, without trailing line endings, is the value
    pub command: Option<String>,
}

/// SSH target that `mise bootstrap remote` can bootstrap, selected by name or tag
#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct RemoteHostTomlConfig {
    /// SSH host name or address
    pub host: String,
    /// SSH user
    pub user: Option<String>,
    /// SSH port
    #[schemars(range(min = 1))]
    pub port: Option<u16>,
    /// SSH identity file
    pub identity_file: Option<PathBuf>,
    /// OpenSSH client config file for this host, replacing `[bootstrap.remote] ssh_config`
    pub ssh_config: Option<PathBuf>,
    /// host-specific local project directory to send
    pub source: Option<PathBuf>,
    /// ordered config environments loaded by remote bootstrap
    pub mise_env: Option<Vec<String>>,
    /// dereference every symbolic link in this host's source archive
    pub copy_links: Option<bool>,
    /// source-relative symbolic links to dereference for this host
    #[serde(default)]
    pub copy_link: Vec<PathBuf>,
    /// additional source archive exclusion patterns for this host
    #[serde(default)]
    pub exclude: Vec<String>,
    /// OpenSSH options passed with `-o`
    #[serde(default)]
    pub ssh_options: Vec<String>,
    /// inventory selection tags
    #[serde(default)]
    pub tags: Vec<String>,
    /// values the host's bootstrap templates read as `{{ bootstrap.host.vars.<name> }}`; they are
    /// sent to the host, so do not put secrets here
    #[serde(default)]
    #[schemars(with = "IndexMap<String, serde_json::Value>")]
    pub vars: IndexMap<String, toml::Value>,
    /// install the provisioned mise on this host instead of only staging it
    // `default` keeps the field optional: schemars cannot see the `Option` through `schema_with`.
    #[serde(default)]
    #[schemars(schema_with = "refs::bootstrap_remote_install_mise")]
    pub install_mise: Option<InstallMiseTomlConfig>,
    /// local mise executable to upload
    pub mise_bin: Option<PathBuf>,
    /// existing mise executable name or path on the host
    pub remote_mise: Option<String>,
    /// remote shell command that installs mise
    pub bootstrap_command: Option<String>,
    /// health check for this host in a rolling apply, replacing `[bootstrap.remote.rollout] health_check`
    pub health_check: Option<RemoteHealthCheckTomlConfig>,
}

// `install_mise = true` or `install_mise = "~/bin/mise"`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum InstallMiseTomlConfig {
    /// install the provisioned mise to ~/.local/bin/mise, or do not install it
    Enabled(bool),
    /// absolute or ~/-relative remote path to install the provisioned mise to
    Path(String),
}

impl InstallMiseTomlConfig {
    pub fn path(self) -> Option<String> {
        match self {
            Self::Enabled(false) => None,
            Self::Enabled(true) => Some(DEFAULT_INSTALL_MISE_PATH.to_string()),
            Self::Path(path) => Some(path),
        }
    }
}

/// Where `install_mise = true` puts the executable. This matches the default
/// used by <https://mise.run> and is already searched by remote mise discovery.
pub const DEFAULT_INSTALL_MISE_PATH: &str = "~/.local/bin/mise";
