//! `[daemons]`, `[daemons_settings]` and `[daemon_groups]`.

use schemars::JsonSchema;
use serde::Deserialize;

use schemars::{Schema, SchemaGenerator, json_schema};

use crate::dotfiles::schema::any_table;
use crate::schema::refs;

fn always_true(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"const": true})
}

fn preset_names(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "string", "enum": ["cockroachdb", "nats", "postgres", "redis", "spicedb"]})
}

fn provider_preset_names(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"enum": ["postgres", "cockroachdb", "nats"]})
}

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

// A `[daemons]` entry. A definition stays a raw table that mise-daemons checks when it builds the
// daemon, so its schema comes from the `Daemon*Decl` types below.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Declaration {
    Preset(String),
    Definition(toml::Table),
}

/// Project-wide daemon options.
// Every field is optional so a higher-precedence file can set one key without discarding the
// others; see [`DaemonSettings::merge`].
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::experimental::DAEMONS.labels())]
pub struct DaemonSettings {
    /// Fixed pitchfork namespace for this project, replacing the hashed default so other projects can refer to its daemons by qualified ID.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Append a worktree-specific suffix to an explicit namespace when the project root is a linked git worktree.
    #[serde(default)]
    #[schemars(extend("default" = true))]
    pub namespace_per_worktree: Option<bool>,
    /// Project component of this project's proxy hostnames, shared with other projects that set the same label, so their daemons are served as one project. Daemon IDs still use the namespace. Needs pitchfork 2.41.0 or later.
    #[serde(default)]
    pub label: Option<String>,
}

impl DaemonSettings {
    /// Overlay a higher-precedence file's table onto this one, key by key. A
    /// `mise.local.toml` that sets only `namespace_per_worktree` must not drop
    /// the `namespace` that `mise.toml` established, because other projects
    /// refer to daemons by the qualified ID that namespace produces.
    pub fn merge(&mut self, other: Self) {
        if other.namespace.is_some() {
            self.namespace = other.namespace;
        }
        if other.namespace_per_worktree.is_some() {
            self.namespace_per_worktree = other.namespace_per_worktree;
        }
        if other.label.is_some() {
            self.label = other.label;
        }
    }

    pub fn namespace_per_worktree(&self) -> bool {
        self.namespace_per_worktree.unwrap_or(true)
    }
}

// The table form of a `[daemon_groups]` entry.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupTable {
    /// Daemon or group names in this project.
    #[schemars(length(min = 1))]
    daemons: Vec<String>,
}

// A `[daemon_groups]` entry: a bare list of members or a table with `daemons`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum GroupDeclaration {
    /// Daemon or group names in this project.
    List(#[schemars(length(min = 1))] Vec<String>),
    Table(GroupTable),
}

impl GroupDeclaration {
    pub fn members(&self) -> &[String] {
        match self {
            GroupDeclaration::List(members) => members,
            GroupDeclaration::Table(table) => &table.daemons,
        }
    }
}

// The doc comments on the declaration types below are their descriptions in schema/mise.json.
// A definition stays a raw table that mise-daemons reads key by key, and keys it does not know
// are forwarded to pitchfork, so these types describe what a table may hold; nothing parses
// into them.

/// A fixed port, or "auto" to derive one from the project root so the primary checkout keeps the base port and each linked git worktree gets its own.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonPort {
    Fixed(#[schemars(range(min = 1, max = 65535))] u16),
    /// Offset the preset's default port by this project root's worktree slot.
    Auto(#[schemars(extend("const" = "auto"))] String),
    PerWorktree(DaemonPortAuto),
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonPortAuto {
    /// Enable per-worktree port allocation.
    #[schemars(schema_with = "always_true")]
    pub auto: bool,
    /// Port used by the primary checkout. Defaults to the preset's port; required for custom daemons.
    #[schemars(range(min = 1, max = 65535))]
    pub base: Option<u16>,
    /// Distance between consecutive worktree slots. Defaults to 1.
    #[schemars(range(min = 1, max = 65535))]
    pub stride: Option<u16>,
}

/// Hostname label the reverse proxy routes to this daemon, "@" to serve it at its checkout's own address, false to opt out, or true to use the daemon's name. Only a daemon with a port is routed. The hostname is `<proxy>.<worktree>.<project>.<tld>` in a linked git worktree and `<proxy>.<project>.<tld>` in the primary checkout, or `<proxy>.<primary_label>.<project>.<tld>` there when pitchfork's `primary_label` is set. A worktree of a bare repository has no `<worktree>` part. "@" leaves out `<proxy>`, and needs pitchfork 2.39.0 or later.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonProxy {
    Label(
        #[schemars(
            length(max = 63),
            regex(pattern = r"^(@|[a-z0-9]([a-z0-9-]*[a-z0-9])?)$")
        )]
        String,
    ),
    /// false opts out of the reverse proxy; true uses the daemon's name, which re-enables routing for a preset that opts out.
    Enabled(bool),
}

/// Whether the proxy terminates TLS for this daemon or passes the connection through to it.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DaemonProxyTls {
    Terminate,
    Passthrough,
}

/// Stop this daemon after this long without proxy traffic when the proxy started it, for example "30m". false exempts it from idle shutdown even when pitchfork's proxy.idle_timeout is set; "0" does the same. Idle shutdown is off unless this or pitchfork's proxy.idle_timeout is set, and a daemon started with `mise daemons start` is never stopped for inactivity. Requires pitchfork 2.27.0.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonProxyIdleTimeout {
    After(#[schemars(regex(pattern = r"^\s*[0-9]"))] String),
    Never(#[schemars(extend("enum" = [false]))] bool),
}

/// idempotent setup commands run before the daemon's long-running process
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonInit {
    One(String),
    Many(Vec<String>),
}

/// Pitchfork's structured port configuration, forwarded verbatim.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(extend("not" = {"required": ["auto"]}))]
pub struct DaemonPitchforkPort(#[schemars(schema_with = "any_table")] pub toml::Table);

// The port of a custom daemon: mise's own, or one of the forms pitchfork reads itself.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonCommandPort {
    Mise(#[schemars(schema_with = "refs::daemon_port")] DaemonPort),
    Pitchfork(DaemonPitchforkPort),
    /// Ports the daemon is expected to listen on, forwarded to pitchfork verbatim.
    PitchforkList(Vec<u16>),
}

// One `[daemons]` entry. Which shape a table is follows from its keys, so each names the keys
// that belong to another shape in `not`.
/// A daemon: a version request for the preset of the same name, or a table describing a custom command, task, preset, another project's daemon, or a shared provider.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonDecl {
    /// Version request for a preset matching the daemon name.
    Version(String),
    Command(Box<DaemonCommandDecl>),
    Task(Box<DaemonTaskDecl>),
    Preset(Box<DaemonPresetDecl>),
    Container(Box<DaemonContainerDecl>),
    Project(DaemonProjectDecl),
    Provider(DaemonProviderRefDecl),
    Extends(Box<DaemonExtendsDecl>),
}

/// A daemon that inherits the keys of a `[daemon_templates]` entry.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(extend(
    "additionalProperties" = true,
    "not" = {"anyOf": [
        {"required": ["project"]},
        {"required": ["provider"]},
        {"required": ["resource"]}
    ]}
))]
pub struct DaemonExtendsDecl {
    /// Name of the `[daemon_templates]` entry to inherit. Keys set here replace the template's; `env`, `ports` and `options` are merged by key.
    pub extends: String,
    // Keys that replace the template's. Which kind of daemon results is only
    // known after merging, so each takes its widest shape and none is required.
    /// Shell command for the daemon's long-running process.
    pub run: Option<String>,
    /// mise task run as this daemon's long-running process
    pub task: Option<String>,
    /// arguments passed to the task after `--`
    pub args: Option<Vec<String>>,
    /// Service preset that supplies the daemon's command, port and data directory.
    #[serde(default)]
    #[schemars(schema_with = "preset_names")]
    pub preset: Option<String>,
    /// Version request for the preset's tool.
    pub version: Option<String>,
    /// Tool to install the server from, in place of the preset's default.
    pub tool: Option<String>,
    /// Preset options, such as `database`.
    #[serde(default)]
    #[schemars(schema_with = "any_table")]
    pub options: Option<toml::Table>,
    /// Named ports, merged with the template's by name.
    #[schemars(extend("propertyNames" = {
        "pattern": "^[A-Za-z_][A-Za-z0-9_]*$",
        "not": {"enum": ["port", "container", "runtime"]}
    }))]
    pub ports: Option<std::collections::BTreeMap<String, DaemonExtendsNamedPort>>,
    /// Container image the daemon runs with Docker, Podman or wslc.
    #[schemars(length(min = 1))]
    pub image: Option<String>,
    /// Docker, Podman or wslc (Windows only), or `auto`.
    pub runtime: Option<DaemonContainerRuntime>,
    pub command: Option<DaemonContainerCommand>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_init")]
    pub init: Option<DaemonInit>,
    /// false runs the daemon's setup steps and probes without the project's tool environment.
    pub mise: Option<bool>,
    pub port: Option<DaemonCommandPort>,
    /// Port the container listens on for `port`.
    #[schemars(range(min = 1, max = 65535))]
    pub container_port: Option<u16>,
    /// Volumes as `source:target[:options]`.
    pub volumes: Option<Vec<String>>,
    /// Path inside the container where a host data directory is mounted.
    #[schemars(regex(pattern = r"^/"))]
    pub data_mount: Option<String>,
    /// Data directory, relative to the declaring project root or absolute.
    #[schemars(length(min = 1))]
    pub data_dir: Option<String>,
    /// Extra arguments for `<runtime> run`.
    pub runtime_args: Option<Vec<String>>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy")]
    pub proxy: Option<DaemonProxy>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy_tls")]
    pub proxy_tls: Option<DaemonProxyTls>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy_idle_timeout")]
    pub proxy_idle_timeout: Option<DaemonProxyIdleTimeout>,
    /// URL the daemon answers on, a template that sees `port`, `ports` and `name`.
    pub url: Option<String>,
    /// In a linked Git worktree, use the daemon declared in the repository's main checkout.
    pub main_checkout: Option<bool>,
}

// A named port of whichever kind of daemon the template makes.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonExtendsNamedPort {
    Fixed(#[schemars(range(min = 1, max = 65535))] u16),
    Table(#[schemars(schema_with = "any_table")] toml::Table),
}

// Extra keys are forwarded to pitchfork, so the table is open.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(extend(
    "additionalProperties" = true,
    "not" = {"anyOf": [
        {"required": ["extends"]},
        {"required": ["preset"]},
        {"required": ["project"]},
        {"required": ["task"]},
        {"required": ["args"]},
        {"required": ["image"]},
        {"required": ["provider"]},
        {"required": ["resource"]}
    ]}
))]
pub struct DaemonCommandDecl {
    /// Shell command for the daemon's long-running process.
    pub run: String,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_init")]
    pub init: Option<DaemonInit>,
    /// false runs the process and its setup without the project's tool environment.
    pub mise: Option<bool>,
    pub port: Option<DaemonCommandPort>,
    /// More named ports, each exported as `<NAME>_<PORT>_PORT` and moved by the same worktree slot as `port`.
    #[schemars(extend("propertyNames" = {
        "pattern": "^[A-Za-z_][A-Za-z0-9_]*$",
        "not": {"enum": ["port", "container", "runtime"]}
    }))]
    pub ports: Option<std::collections::BTreeMap<String, DaemonCommandNamedPort>>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy")]
    pub proxy: Option<DaemonProxy>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy_tls")]
    pub proxy_tls: Option<DaemonProxyTls>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy_idle_timeout")]
    pub proxy_idle_timeout: Option<DaemonProxyIdleTimeout>,
    /// URL the daemon answers on, a template that sees `port`, `ports` and `name`, such as `redis://127.0.0.1:{{ port }}/0`. Used when the proxy does not serve the daemon, for example with `proxy = false`: mise exports it as `<NAME>_URL` and pitchfork gives it as `{{ daemons.<name>.url }}`. Needs pitchfork 2.36.0 or later.
    pub url: Option<String>,
    /// In a linked Git worktree, use the daemon this project declares in the repository's main checkout instead of running one per worktree: the same process, port and data. A worktree of a bare repository has no main checkout and runs its own.
    pub main_checkout: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(extend(
    "additionalProperties" = true,
    "not" = {"anyOf": [
        {"required": ["extends"]},
        {"required": ["run"]},
        {"required": ["preset"]},
        {"required": ["project"]},
        {"required": ["image"]},
        {"required": ["provider"]},
        {"required": ["resource"]}
    ]}
))]
pub struct DaemonTaskDecl {
    /// mise task run as this daemon's long-running process
    pub task: String,
    /// arguments passed to the task after `--`
    pub args: Option<Vec<String>>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_init")]
    pub init: Option<DaemonInit>,
    /// false runs the daemon's setup steps and probes without the project's tool environment; the task itself always runs through `mise run`.
    pub mise: Option<bool>,
    pub port: Option<DaemonCommandPort>,
    /// More named ports, each exported as `<NAME>_<PORT>_PORT` and moved by the same worktree slot as `port`.
    #[schemars(extend("propertyNames" = {
        "pattern": "^[A-Za-z_][A-Za-z0-9_]*$",
        "not": {"enum": ["port", "container", "runtime"]}
    }))]
    pub ports: Option<std::collections::BTreeMap<String, DaemonCommandNamedPort>>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy")]
    pub proxy: Option<DaemonProxy>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy_tls")]
    pub proxy_tls: Option<DaemonProxyTls>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy_idle_timeout")]
    pub proxy_idle_timeout: Option<DaemonProxyIdleTimeout>,
    /// URL the daemon answers on, a template that sees `port`, `ports` and `name`, such as `redis://127.0.0.1:{{ port }}/0`. Used when the proxy does not serve the daemon, for example with `proxy = false`: mise exports it as `<NAME>_URL` and pitchfork gives it as `{{ daemons.<name>.url }}`. Needs pitchfork 2.36.0 or later.
    pub url: Option<String>,
    /// In a linked Git worktree, use the daemon this project declares in the repository's main checkout instead of running one per worktree: the same process, port and data. A worktree of a bare repository has no main checkout and runs its own.
    pub main_checkout: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(extend(
    "additionalProperties" = true,
    "not" = {"anyOf": [
        {"required": ["extends"]},
        {"required": ["project"]},
        {"required": ["task"]},
        {"required": ["args"]},
        {"required": ["image"]},
        {"required": ["provider"]},
        {"required": ["resource"]}
    ]}
))]
pub struct DaemonPresetDecl {
    /// Persistent preset data directory, relative to the declaring project root or absolute. Defaults to mise state storage.
    #[schemars(length(min = 1))]
    pub data_dir: Option<String>,
    /// Service preset that supplies the daemon's command, port and data directory.
    #[schemars(schema_with = "preset_names")]
    pub preset: String,
    /// Version request for the preset's tool.
    pub version: String,
    /// Tool to install the server from, in place of the preset's default.
    pub tool: Option<String>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_port")]
    pub port: Option<DaemonPort>,
    /// Overrides for the preset's additional named ports.
    pub ports: Option<std::collections::BTreeMap<String, DaemonPortNumber>>,
    /// Preset options, such as `database`.
    #[serde(default)]
    #[schemars(schema_with = "any_table")]
    pub options: Option<toml::Table>,
    /// Shell command that replaces the preset's command.
    pub run: Option<String>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_init")]
    pub init: Option<DaemonInit>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy")]
    pub proxy: Option<DaemonProxy>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy_tls")]
    pub proxy_tls: Option<DaemonProxyTls>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy_idle_timeout")]
    pub proxy_idle_timeout: Option<DaemonProxyIdleTimeout>,
    /// In a linked Git worktree, use the daemon this project declares in the repository's main checkout instead of running one per worktree: the same process, port and data. A worktree of a bare repository has no main checkout and runs its own.
    pub main_checkout: Option<bool>,
}

/// The container runtime that runs a daemon's image.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DaemonContainerRuntime {
    Auto,
    Docker,
    Podman,
    Wslc,
}

/// The command and arguments the container runs in place of the image's default: shell text, or an argument array.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonContainerCommand {
    Line(String),
    Argv(Vec<String>),
}

/// A port the container listens on, published on 127.0.0.1 only. An integer publishes the same port number on the host; a table sets the container port and either a fixed host port or a per-worktree one.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonContainerPort {
    Same(#[schemars(range(min = 1, max = 65535))] u16),
    Table(DaemonContainerPortTable),
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonContainerPortTable {
    /// Port the container listens on.
    #[schemars(range(min = 1, max = 65535))]
    pub container: u16,
    /// Fixed host port. Defaults to the container port.
    #[schemars(range(min = 1, max = 65535))]
    pub host: Option<u16>,
    /// Enable per-worktree port allocation, instead of a fixed host port.
    #[serde(default)]
    #[schemars(schema_with = "always_true")]
    pub auto: Option<bool>,
    /// Host port used by the primary checkout. Defaults to the container port.
    #[schemars(range(min = 1, max = 65535))]
    pub base: Option<u16>,
    /// Distance between consecutive worktree slots. Defaults to 1.
    #[schemars(range(min = 1, max = 65535))]
    pub stride: Option<u16>,
}

// Extra keys, such as `env` and the readiness checks, are forwarded to pitchfork, so the table is
// open.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(extend(
    "additionalProperties" = true,
    "not" = {"anyOf": [
        {"required": ["extends"]},
        {"required": ["run"]},
        {"required": ["preset"]},
        {"required": ["project"]},
        {"required": ["task"]},
        {"required": ["args"]},
        {"required": ["provider"]},
        {"required": ["resource"]}
    ]}
))]
pub struct DaemonContainerDecl {
    /// Container image the daemon runs with Docker, Podman or wslc, for example `postgres:18`. mise runs it in the foreground, so its output is the daemon's log, and stops it when the daemon stops.
    #[schemars(length(min = 1))]
    pub image: String,
    /// Docker, Podman or wslc (Windows only). `auto` uses Docker when it is on PATH, otherwise Podman, and on Windows otherwise wslc. The MISE_CONTAINER_RUNTIME environment variable overrides this with any docker-compatible CLI.
    pub runtime: Option<DaemonContainerRuntime>,
    pub command: Option<DaemonContainerCommand>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_port")]
    pub port: Option<DaemonPort>,
    /// Port the container listens on for `port`. Defaults to the port's `base`, or to the port itself when it is fixed.
    #[schemars(range(min = 1, max = 65535))]
    pub container_port: Option<u16>,
    /// More published ports by name, each exported as `<NAME>_<PORT>_PORT`.
    #[schemars(extend("propertyNames" = {
        "pattern": "^[A-Za-z_][A-Za-z0-9_]*$",
        "not": {"enum": ["port", "container", "runtime", "image"]}
    }))]
    pub ports: Option<std::collections::BTreeMap<String, DaemonContainerPort>>,
    /// Volumes as `source:target[:options]`. A source starting with `.`, `/` or `~` is a path, relative to the project root, and is created when missing; anything else is a named volume.
    pub volumes: Option<Vec<String>>,
    /// Path inside the container where a host data directory is mounted. The directory is data_dir, or per-checkout mise state storage by default.
    #[schemars(regex(pattern = r"^/"))]
    pub data_mount: Option<String>,
    /// Host directory mounted at data_mount, relative to the declaring project root or absolute. Defaults to mise state storage.
    #[schemars(length(min = 1))]
    pub data_dir: Option<String>,
    /// Extra arguments for `<runtime> run`, such as `--shm-size=1g`, placed before the image.
    pub runtime_args: Option<Vec<String>>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_init")]
    pub init: Option<DaemonInit>,
    /// false runs setup commands and readiness checks without the project's tool environment.
    pub mise: Option<bool>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy")]
    pub proxy: Option<DaemonProxy>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy_tls")]
    pub proxy_tls: Option<DaemonProxyTls>,
    #[serde(default)]
    #[schemars(schema_with = "refs::daemon_proxy_idle_timeout")]
    pub proxy_idle_timeout: Option<DaemonProxyIdleTimeout>,
    /// URL the daemon answers on, a template that sees `port`, `ports` and `name`, such as `redis://127.0.0.1:{{ port }}/0`. Used when the proxy does not serve the daemon, for example with `proxy = false`: mise exports it as `<NAME>_URL` and pitchfork gives it as `{{ daemons.<name>.url }}`. Needs pitchfork 2.36.0 or later.
    pub url: Option<String>,
    /// In a linked Git worktree, use the daemon this project declares in the repository's main checkout instead of running one per worktree: the same process, port and data. A worktree of a bare repository has no main checkout and runs its own.
    pub main_checkout: Option<bool>,
}

/// Port for this named port of the preset: a fixed port, or an allocation that gives each linked git worktree its own.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonPortNumber {
    Fixed(#[schemars(range(min = 1, max = 65535))] u16),
    /// Offset a base port by the same worktree slot the daemon's `port = "auto"` uses.
    PerWorktree(DaemonNamedPortAuto),
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonNamedPortAuto {
    /// Enable per-worktree allocation of this named port.
    #[schemars(schema_with = "always_true")]
    pub auto: bool,
    /// Port used by the primary checkout. Defaults to the preset's default for this port; independent of the daemon's own `port`.
    #[schemars(range(min = 1, max = 65535))]
    pub base: Option<u16>,
    /// Distance between consecutive worktree slots. Defaults to 1.
    #[schemars(range(min = 1, max = 65535))]
    pub stride: Option<u16>,
}

/// Port for this named port of the daemon: a fixed port, or an allocation that gives each linked git worktree its own.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonCommandNamedPort {
    Fixed(#[schemars(range(min = 1, max = 65535))] u16),
    /// Offset a base port by the same worktree slot the daemon's `port = "auto"` uses.
    PerWorktree(DaemonCommandNamedPortAuto),
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonCommandNamedPortAuto {
    /// Enable per-worktree allocation of this named port.
    #[schemars(schema_with = "always_true")]
    pub auto: bool,
    /// Port used by the primary checkout.
    #[schemars(range(min = 1, max = 65535))]
    pub base: u16,
    /// Distance between consecutive worktree slots. Defaults to 1.
    #[schemars(range(min = 1, max = 65535))]
    pub stride: Option<u16>,
}

/// Daemon declared by another project, run under that project's namespace and root.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonProjectDecl {
    /// Directory of a project whose mise configuration declares the daemon. A relative path resolves against this project root.
    pub project: String,
    /// Daemon name inside the referenced project, when it differs from this key.
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonProviderRefDecl {
    /// Name of a globally defined shared server provider.
    pub provider: String,
    /// Database or NATS account shared by consumers choosing this name. Omit for a checkout-specific resource.
    #[schemars(regex(pattern = r"^[a-z][a-z0-9_]{0,62}$"))]
    pub resource: Option<String>,
}

// A provider reads the shapes a daemon's `port` has, and means something else by them: it is one
// server for every checkout, so its slot comes from its own state directory, never a checkout.
/// The server's port, the same in every checkout: a fixed port, or "auto" (the default) for the preset's default port moved by a slot derived from the provider's state directory, `$MISE_STATE_DIR/daemon-providers/<name>`, so it is never the preset's default port itself.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonProviderPort {
    Fixed(#[schemars(range(min = 1, max = 65535))] u16),
    /// Move the preset's default port by the provider's slot.
    Auto(#[schemars(extend("const" = "auto"))] String),
    Slot(DaemonProviderPortAuto),
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonProviderPortAuto {
    /// Derive the port from the provider's slot.
    #[schemars(schema_with = "always_true")]
    pub auto: bool,
    /// Port the slot is counted from. Defaults to the preset's port. The server never gets this port itself: its slot is at least 1.
    #[schemars(range(min = 1, max = 65535))]
    pub base: Option<u16>,
    /// Distance between consecutive slots. Defaults to 1.
    #[schemars(range(min = 1, max = 65535))]
    pub stride: Option<u16>,
}

/// Port for this named port of the preset, the same in every checkout: a fixed port, or a base port moved by the provider's slot.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum DaemonProviderNamedPort {
    Fixed(#[schemars(range(min = 1, max = 65535))] u16),
    /// Move a base port by the provider's slot: the one its `port = "auto"` uses, or with a fixed `port` the slot of its state directory, which is 0 unless that directory is in a linked Git worktree.
    Slot(DaemonProviderNamedPortAuto),
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonProviderNamedPortAuto {
    /// Derive this named port from the provider's slot.
    #[schemars(schema_with = "always_true")]
    pub auto: bool,
    /// Port the slot is counted from. Defaults to the preset's default for this port; independent of the provider's own `port`.
    #[schemars(range(min = 1, max = 65535))]
    pub base: Option<u16>,
    /// Distance between consecutive slots. Defaults to 1.
    #[schemars(range(min = 1, max = 65535))]
    pub stride: Option<u16>,
}

// One `[daemon_providers]` entry: a shared server owned by the user.
/// A PostgreSQL, CockroachDB or NATS server that every checkout shares, with a separate database or NATS account for each.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonProviderDecl {
    /// Service preset that runs the server.
    #[schemars(schema_with = "provider_preset_names")]
    pub preset: String,
    /// Version request for the preset's tool.
    pub version: String,
    pub port: Option<DaemonProviderPort>,
    /// Overrides for the preset's additional named ports.
    pub ports: Option<std::collections::BTreeMap<String, DaemonProviderNamedPort>>,
    /// Preset options, such as `database`.
    #[serde(default)]
    #[schemars(schema_with = "any_table")]
    pub options: Option<toml::Table>,
    /// Persistent server data directory; a relative path resolves inside the provider's state directory. Defaults to `$MISE_STATE_DIR/daemon-providers/<name>/data`.
    #[schemars(length(min = 1))]
    pub data_dir: Option<String>,
    /// Tool to install the server from, in place of the preset's default.
    pub tool: Option<String>,
    /// How long to wait for the server's readiness check before stopping it and failing the start, for example "15m". The wait includes first-start initialization. Defaults to "5m".
    #[schemars(regex(pattern = r"^\s*[0-9]"))]
    pub ready_timeout: Option<String>,
}
