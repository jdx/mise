//! Daemons that run a container image with Docker, Podman or wslc.
//!
//! A daemon with `image` is an ordinary custom daemon whose `run` command mise
//! writes: a short POSIX shell script that removes a stale container of the same
//! name, starts the container in the foreground with its ports published on
//! 127.0.0.1 only, and runs `<runtime> stop` when pitchfork stops the daemon.
//! Windows has no POSIX shell and no SIGTERM, so there `run` is the hidden
//! `mise daemons __container` command, which does the same in [`supervise`].
//! Everything else (ports, exports, proxy, readiness, supervision, logs) is the
//! custom-daemon path, so a container gets the same per-worktree ports and
//! exported variables as any other daemon.
use indexmap::IndexMap;
use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::ports::{self, PortClaim};
use crate::presets::quote;

/// Seconds the runtime waits for the container to exit after SIGTERM before it
/// sends SIGKILL. pitchfork's own stop timeout (5s by default) is raised above
/// this for container daemons; see [`stop_signal`].
const STOP_TIMEOUT_SECS: u32 = 10;

/// Slack on top of [`STOP_TIMEOUT_SECS`] for the runtime client to exit and the
/// script to clean up before pitchfork escalates to SIGKILL.
const STOP_SLACK_SECS: u32 = 5;

/// pitchfork's `stop_signal` for a container daemon: SIGTERM, then SIGKILL only
/// after the runtime's own grace period has passed. Left alone, pitchfork's
/// 5s default would kill the script in the middle of `<runtime> stop`.
///
/// On Windows pitchfork can only ask a daemon to stop with Ctrl+C, which it sends
/// for SIGINT; any other signal ends the process tree at once, and with it the
/// chance to stop the container.
pub fn stop_signal() -> toml::Value {
    let signal = if cfg!(windows) { "SIGINT" } else { "SIGTERM" };
    toml::Value::Table(toml::Table::from_iter([
        ("signal".to_string(), signal.into()),
        (
            "timeout".to_string(),
            format!("{}s", STOP_TIMEOUT_SECS + STOP_SLACK_SECS).into(),
        ),
    ]))
}

/// Set in the environment to run another docker-compatible CLI (`nerdctl`, a path)
/// or to pick Docker, Podman or wslc without editing the project's `mise.toml`.
/// A probe variable only on Windows: the runtime as `sh` reads it, for the script of
/// an argv probe, where `runtime` is quoted for cmd.
// Not a word character, so no `{{ name }}` template or port name can collide with it.
const RUNTIME_FOR_SH: &str = "@runtime_for_sh";

pub const RUNTIME_ENV: &str = "MISE_CONTAINER_RUNTIME";

/// Keys only a container daemon understands. Without `image` they would reach
/// pitchfork as unknown keys and fail there, far from the cause.
const CONTAINER_KEYS: &[&str] = &[
    "command",
    "container_port",
    "data_mount",
    "runtime",
    "runtime_args",
    "volumes",
];

/// Names that would shadow a template variable a probe can use.
const RESERVED_PORT_NAMES: &[&str] = &["port", "container", "runtime"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(test, derive(strum::EnumIter))]
pub(crate) enum Runtime {
    /// Docker if it is on PATH, otherwise Podman, and on Windows otherwise wslc.
    Auto,
    Docker,
    Podman,
    /// The container CLI that comes with WSL, on Windows only.
    Wslc,
}

impl Runtime {
    pub(crate) fn parse(name: &str, value: &toml::Value) -> Result<Self> {
        match value.as_str() {
            Some("auto") => Ok(Self::Auto),
            Some("docker") => Ok(Self::Docker),
            Some("podman") => Ok(Self::Podman),
            Some("wslc") => Ok(Self::Wslc),
            _ => bail!(
                "[daemons.{name}].runtime must be \"auto\", \"docker\", \"podman\" or \"wslc\"; to use another docker-compatible CLI, set {RUNTIME_ENV}"
            ),
        }
    }

    /// The executables to look for, in order.
    fn candidates(self) -> &'static [&'static str] {
        match self {
            Self::Auto if cfg!(windows) => &["docker", "podman", "wslc"],
            Self::Auto => &["docker", "podman"],
            Self::Docker => &["docker"],
            Self::Podman => &["podman"],
            Self::Wslc => &["wslc"],
        }
    }

    /// The runtime's executable, for Windows, where no shell looks it up when the
    /// daemon starts: [`RUNTIME_ENV`] when set, otherwise the first candidate on
    /// PATH.
    fn program(self) -> Result<PathBuf> {
        if let Some(program) = std::env::var_os(RUNTIME_ENV).filter(|v| !v.is_empty()) {
            return which::which(&program).map_err(|_| {
                jdx_err::err!("{RUNTIME_ENV} is {program:?}, which was not found on PATH")
            });
        }
        self.candidates()
            .iter()
            .find_map(|name| which::which(name).ok())
            .ok_or_else(|| jdx_err::err!("{}", self.missing_program()))
    }

    fn missing_program(self) -> String {
        match self {
            Self::Auto if cfg!(windows) => {
                "neither docker, podman nor wslc was found on PATH".into()
            }
            Self::Auto => "neither docker nor podman was found on PATH".into(),
            _ => format!("{} was not found on PATH", self.candidates()[0]),
        }
    }

    /// A shell expression for the runtime's executable, valid wherever the
    /// daemon's own command or a readiness probe runs: both go through `sh`.
    fn shell_expr(self) -> &'static str {
        match self {
            Self::Auto => {
                "${MISE_CONTAINER_RUNTIME:-$(command -v docker >/dev/null 2>&1 && echo docker || echo podman)}"
            }
            Self::Docker => "${MISE_CONTAINER_RUNTIME:-docker}",
            Self::Podman => "${MISE_CONTAINER_RUNTIME:-podman}",
            Self::Wslc => "${MISE_CONTAINER_RUNTIME:-wslc}",
        }
    }

    /// Why the runtime is missing, for the script to print.
    fn missing(self) -> &'static str {
        match self {
            Self::Auto => "neither docker nor podman was found on PATH",
            Self::Docker | Self::Podman => "$rt was not found on PATH",
            Self::Wslc => "$rt was not found on PATH, and wslc runs only on Windows",
        }
    }
}

/// One published port: where the container listens, and the host port it is
/// published on (127.0.0.1 only).
#[derive(Debug, Clone, PartialEq)]
enum PortDecl {
    Fixed {
        host: u16,
        container: u16,
    },
    /// The host port is `base + slot * stride`; `base` defaults to `container`.
    Auto {
        container: u16,
        base: Option<u16>,
        stride: u16,
    },
}

#[derive(Debug, Clone, PartialEq)]
enum Command {
    /// Shell text, as `run` is: the user quotes it.
    Line(String),
    Argv(Vec<String>),
}

/// The container keys of a daemon declaration, removed from its table.
#[derive(Debug)]
pub struct Decl {
    image: String,
    command: Option<Command>,
    runtime: Runtime,
    container_port: Option<u16>,
    ports: IndexMap<String, PortDecl>,
    volumes: Vec<String>,
    data_mount: Option<String>,
    data_dir: Option<String>,
    runtime_args: Vec<String>,
}

/// What a declaration becomes once the primary port is resolved.
#[derive(Debug)]
pub struct Built {
    /// The long-running command for pitchfork.
    pub run: String,
    /// The named `ports` as resolved, in declaration order. Allocated ones are
    /// marked auto, as a preset's are, so the load-time collision check sees them.
    pub ports: IndexMap<String, PortClaim>,
    /// Host directory mounted at `data_mount`.
    pub data_dir: Option<PathBuf>,
    /// Values for `{{ image }}`, `{{ container }}`, `{{ runtime }}`, `{{ port }}`
    /// and the named ports in `init`, `ready_cmd` and `health_cmd`.
    pub template_vars: IndexMap<String, String>,
}

/// Remove the container keys from `table`. `None` means the daemon is not a
/// container; it is an error to set a container-only key without `image`.
pub fn take(name: &str, table: &mut toml::Table) -> Result<Option<Decl>> {
    let Some(image) = table.remove("image") else {
        if let Some(key) = CONTAINER_KEYS.iter().find(|key| table.contains_key(**key)) {
            bail!("[daemons.{name}].{key} requires image");
        }
        return Ok(None);
    };
    let image = match image.as_str().map(str::trim) {
        Some(image) if !image.is_empty() && !image.starts_with('-') => image.to_string(),
        _ => bail!("[daemons.{name}].image must be a non-empty image reference"),
    };
    let runtime = table
        .remove("runtime")
        .map(|value| Runtime::parse(name, &value))
        .transpose()?
        .unwrap_or(Runtime::Auto);
    let command = table
        .remove("command")
        .map(|value| match value {
            toml::Value::String(line) => Ok(Command::Line(line)),
            toml::Value::Array(items) => strings(name, "command", items).map(Command::Argv),
            _ => bail!("[daemons.{name}].command must be a string or an array of strings"),
        })
        .transpose()?;
    let container_port = table
        .remove("container_port")
        .map(|value| port_number(name, "container_port", &value))
        .transpose()?;
    let mut ports: IndexMap<String, PortDecl> = IndexMap::new();
    if let Some(value) = table.remove("ports") {
        let Some(declared) = value.as_table() else {
            bail!("[daemons.{name}].ports must be a table");
        };
        for (key, value) in declared {
            validate_port_name(name, key)?;
            // Only a container has `{{ image }}`, which a port of that name would
            // shadow, as `__mise_image` would the checked value of a templated one.
            if key == "image" || key == "__mise_image" {
                bail!("[daemons.{name}].ports.{key}: a container's port cannot be named {key}");
            }
            // `http` and `http_port` are exported as the same variable.
            let var = crate::presets::named_port_var("DAEMON", key);
            if let Some(other) = ports
                .keys()
                .find(|other| crate::presets::named_port_var("DAEMON", other) == var)
            {
                bail!(
                    "[daemons.{name}].ports.{key} and ports.{other} are exported as the same variable; rename one of them"
                );
            }
            ports.insert(key.clone(), parse_port(name, key, value)?);
        }
    }
    let volumes = list(name, table, "volumes")?;
    let runtime_args = list(name, table, "runtime_args")?;
    let data_mount = table
        .remove("data_mount")
        .map(|value| match value.as_str() {
            Some(path) if path.starts_with('/') => Ok(path.to_string()),
            _ => bail!("[daemons.{name}].data_mount must be an absolute path inside the container"),
        })
        .transpose()?;
    let data_dir = table
        .remove("data_dir")
        .map(|value| match value.as_str() {
            Some(path) if !path.trim().is_empty() => Ok(path.to_string()),
            _ => bail!("[daemons.{name}].data_dir must not be empty"),
        })
        .transpose()?;
    if data_dir.is_some() && data_mount.is_none() {
        bail!("[daemons.{name}].data_dir requires data_mount, the path inside the container");
    }
    Ok(Some(Decl {
        image,
        command,
        runtime,
        container_port,
        ports,
        volumes,
        data_mount,
        data_dir,
        runtime_args,
    }))
}

fn strings(name: &str, key: &str, items: Vec<toml::Value>) -> Result<Vec<String>> {
    items
        .into_iter()
        .map(|item| match item {
            toml::Value::String(item) => Ok(item),
            _ => bail!("[daemons.{name}].{key} entries must be strings"),
        })
        .collect()
}

fn list(name: &str, table: &mut toml::Table, key: &str) -> Result<Vec<String>> {
    match table.remove(key) {
        None => Ok(Vec::new()),
        Some(toml::Value::Array(items)) => strings(name, key, items),
        Some(_) => bail!("[daemons.{name}].{key} must be an array of strings"),
    }
}

fn port_number(name: &str, key: &str, value: &toml::Value) -> Result<u16> {
    value
        .as_integer()
        .and_then(|n| u16::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| jdx_err::err!("[daemons.{name}].{key} must be an integer from 1 to 65535"))
}

/// A named port becomes a template variable and the middle of an exported
/// variable name.
pub(crate) fn validate_port_name(name: &str, key: &str) -> Result<()> {
    let mut chars = key.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid || RESERVED_PORT_NAMES.contains(&key) {
        bail!(
            "[daemons.{name}].ports.{key}: port names use letters, numbers and '_', and cannot be {}",
            RESERVED_PORT_NAMES.join(", ")
        );
    }
    Ok(())
}

fn parse_port(name: &str, key: &str, value: &toml::Value) -> Result<PortDecl> {
    let at = format!("ports.{key}");
    match value {
        toml::Value::Integer(_) => {
            let port = port_number(name, &at, value)?;
            Ok(PortDecl::Fixed {
                host: port,
                container: port,
            })
        }
        toml::Value::Table(fields) => {
            for field in fields.keys() {
                if !matches!(
                    field.as_str(),
                    "container" | "host" | "auto" | "base" | "stride"
                ) {
                    bail!("unknown [daemons.{name}].{at} key {field:?}");
                }
            }
            let container = fields
                .get("container")
                .map(|v| port_number(name, &format!("{at}.container"), v))
                .transpose()?
                .ok_or_else(|| {
                    jdx_err::err!(
                        "[daemons.{name}].{at} needs container, the port inside the container"
                    )
                })?;
            let field = |field: &str| {
                fields
                    .get(field)
                    .map(|v| port_number(name, &format!("{at}.{field}"), v))
                    .transpose()
            };
            if fields.contains_key("auto") {
                if fields.get("auto").and_then(toml::Value::as_bool) != Some(true) {
                    bail!("[daemons.{name}].{at}.auto must be true; use host for a fixed port");
                }
                if fields.contains_key("host") {
                    bail!("[daemons.{name}].{at} cannot set both host and auto");
                }
                return Ok(PortDecl::Auto {
                    container,
                    base: field("base")?,
                    stride: field("stride")?.unwrap_or(ports::DEFAULT_STRIDE),
                });
            }
            if fields.contains_key("base") || fields.contains_key("stride") {
                bail!("[daemons.{name}].{at}: base and stride need auto = true");
            }
            Ok(PortDecl::Fixed {
                host: field("host")?.unwrap_or(container),
                container,
            })
        }
        _ => bail!(
            "[daemons.{name}].{at} must be an integer from 1 to 65535, or a table with container and host or auto"
        ),
    }
}

/// Everything resolved outside the declaration that the command needs.
pub struct Context<'a> {
    pub name: &'a str,
    pub root: &'a Path,
    /// The daemon's pitchfork namespace, which carries the project and worktree.
    pub namespace: &'a str,
    /// The primary port, already resolved.
    pub claim: Option<PortClaim>,
    /// Names of the variables the daemon's `env` sets; they are passed through
    /// to the container by name so values stay out of the command line.
    pub env: Vec<String>,
    /// What the daemon's `env` sets [`RUNTIME_ENV`] to, which overrides the
    /// runtime for the container's supervisor and so for its probes.
    pub runtime_env: Option<String>,
    /// Where `data_mount` is stored when `data_dir` is not set.
    pub default_data_dir: PathBuf,
    /// The steps that run before the container, as written.
    pub init: &'a [String],
}

/// The container's name: unique per project checkout and daemon, and stable, so
/// a leftover container from an earlier run can be found and removed.
///
/// The readable part is lossy (a namespace `foo` with daemon `bar-db` and a
/// namespace `foo-bar` with daemon `db` read alike, and a namespace set in a
/// project's own pitchfork config can hold characters a name cannot), so a hash of
/// the exact identity ends the name. Starting one daemon removes a container by
/// this name, which must never be another daemon's.
pub fn container_name(namespace: &str, name: &str) -> String {
    let readable: String = namespace
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let hash = mise_util::hash::hash_to_str(&(namespace, name));
    let hash: String = hash.chars().take(8).collect();
    format!("mise-{readable}-{name}-{hash}")
}

impl Decl {
    pub fn build(self, cx: Context<'_>) -> Result<Built> {
        let Context {
            name,
            root,
            namespace,
            claim,
            env,
            runtime_env,
            default_data_dir,
            init,
        } = cx;
        let container = container_name(namespace, name);
        let mut publish = Vec::new();
        let mut taken: Vec<u16> = Vec::new();
        let mut claim_host = |port: u16, what: &str| -> Result<()> {
            if taken.contains(&port) {
                bail!("[daemons.{name}] publishes host port {port} more than once ({what})");
            }
            taken.push(port);
            Ok(())
        };
        if let Some(claim) = claim {
            // The port the container listens on defaults to the one the primary
            // checkout publishes, so `port = 5432` and `port = { auto, base = 5432 }`
            // both mean "5432 inside, 5432 on the primary checkout".
            let container_port = self.container_port.unwrap_or(claim.base);
            claim_host(claim.port, "port")?;
            publish.push((claim.port, container_port));
        } else if self.container_port.is_some() {
            bail!("[daemons.{name}].container_port needs port, the host port to publish it on");
        }
        // A named auto port moves with the same slot as the primary one, so a
        // worktree's ports never collide with the primary checkout's.
        let slot = match claim {
            Some(claim) if claim.is_auto() => (claim.port - claim.base) / claim.stride,
            _ => ports::slot(root),
        };
        let mut named: IndexMap<String, PortClaim> = IndexMap::new();
        for (key, port) in &self.ports {
            let (resolved, container_port) = match *port {
                PortDecl::Fixed { host, container } => (PortClaim::fixed(host), container),
                PortDecl::Auto {
                    container,
                    base,
                    stride,
                } => {
                    let base = base.unwrap_or(container);
                    let host = slot
                        .checked_mul(stride)
                        .and_then(|offset| base.checked_add(offset))
                        .ok_or_else(|| {
                            jdx_err::err!(
                                "[daemons.{name}].ports.{key} base {base} with stride {stride} exceeds 65535 for this worktree; choose a lower base or stride"
                            )
                        })?;
                    (
                        PortClaim {
                            port: host,
                            base,
                            stride,
                        },
                        container,
                    )
                }
            };
            let host = resolved.port;
            claim_host(host, &format!("ports.{key}"))?;
            publish.push((host, container_port));
            named.insert(key.clone(), resolved);
        }

        let mut mounts = Vec::new();
        let mut create = Vec::new();
        let data_dir = self.data_mount.as_ref().map(|mount| {
            let dir = match &self.data_dir {
                Some(dir) => root.join(mise_util::file::replace_path(dir)),
                None => default_data_dir.clone(),
            };
            mounts.push(format!("{}:{mount}", dir.to_string_lossy()));
            create.push(dir.clone());
            dir
        });
        for volume in &self.volumes {
            mounts.push(resolve_volume(name, root, volume, &mut create)?);
        }

        let mut script = String::from("{\n");
        script.push_str(&format!("rt=\"{}\"\n", self.runtime.shell_expr()));
        script.push_str(&format!(
            "command -v \"$rt\" >/dev/null 2>&1 || {{ echo {} >&2; exit 127; }}\n",
            quote(format!(
                "mise: daemon {name} needs a container runtime, but {}. Install Docker or Podman, set runtime on the daemon, or set {RUNTIME_ENV}.",
                self.runtime.missing()
            ))
            // `$rt` is expanded by the shell inside the double quotes the message sits in.
            .replace("$rt", "'\"$rt\"'")
        ));
        script.push_str(&format!("name={}\n", quote(&container)));
        // A previous run that was killed rather than stopped leaves its container
        // behind; the name is ours, so it is safe to take.
        script.push_str("\"$rt\" rm -f \"$name\" >/dev/null 2>&1\n");
        script.push_str(&format!(
            "trap 'stopping=1; \"$rt\" stop -t {STOP_TIMEOUT_SECS} \"$name\" >/dev/null 2>&1; kill \"$pid\" 2>/dev/null' TERM INT HUP\n"
        ));
        for dir in &create {
            let dir = quote(dir.to_string_lossy());
            // The runtime would create a missing source as root, which is what
            // creating it here is meant to avoid, so a failure ends the start.
            script.push_str(&format!("[ -e {dir} ] || mkdir -p {dir} || exit 1\n"));
        }
        script.push_str("[ -n \"$stopping\" ] && exit 0\n");
        // The arguments of `<runtime> run` after `--rm --name <name>`, unquoted.
        // There is no `--` before the image, which wslc would take for the image;
        // an image cannot start with `-`, so the runtime never reads it as a flag.
        let mut args = vec![
            "--label".to_string(),
            format!("dev.mise.daemon={namespace}/{name}"),
            "--label".to_string(),
            format!("dev.mise.project={}", root.to_string_lossy()),
        ];
        for (host, container_port) in &publish {
            args.push("-p".to_string());
            args.push(format!("127.0.0.1:{host}:{container_port}"));
        }
        for var in &env {
            if !is_env_name(var) {
                bail!("[daemons.{name}].env: {var:?} is not a valid variable name");
            }
            args.push("-e".to_string());
            args.push(var.clone());
        }
        for mount in &mounts {
            args.push("-v".to_string());
            args.push(mount.clone());
        }
        // Flags above are ours; what follows is the user's, and never a flag with a value.
        let ours = args.len();
        args.extend(self.runtime_args.iter().cloned());
        let image_at = args.len();
        args.push(self.image.clone());
        if cfg!(windows) {
            if let Some(command) = &self.command {
                args.extend(command.words(name)?);
            }
            let launch = Launch {
                runtime: self.runtime,
                container: container.clone(),
                create,
                args,
            };
            let program = self.runtime.probe_program(runtime_env);
            let mut template_vars = template_vars(
                &self.image,
                &container,
                quote_for_cmd(&program),
                claim,
                &named,
            );
            // An argv probe's `sh -c` script is read by sh, not by cmd.
            template_vars.insert(RUNTIME_FOR_SH.to_string(), quote(&program));
            return Ok(Built {
                run: launch.command_line(&mise_util::env::MISE_BIN.to_string_lossy())?,
                template_vars,
                ports: named,
                data_dir,
            });
        }
        let mut run = vec!["\"$rt\" run --rm --name \"$name\"".to_string()];
        // Flags and their values are shell words; only the values can need quotes.
        let mut words = args[..ours].iter();
        while let Some(word) = words.next() {
            match word.as_str() {
                "--label" | "-v" => run.push(format!("{word} {}", quote(words.next().unwrap()))),
                "-p" | "-e" => run.push(format!("{word} {}", words.next().unwrap())),
                _ => run.push(quote(word)),
            }
        }
        // When `init` checks a templated image, the container runs the value that
        // was checked, not a second reading of the template.
        let checked = is_templated_and_used(&self.image, init);
        for (index, word) in args.iter().enumerate().skip(ours) {
            run.push(if checked && index == image_at {
                "{{ __mise_image | quote }}".to_string()
            } else {
                quote(word)
            });
        }
        match &self.command {
            Some(Command::Line(line)) => run.push(line.clone()),
            Some(Command::Argv(argv)) => run.extend(argv.iter().map(quote)),
            None => {}
        }
        // In a group of its own, so a `command` that ends in a newline or a comment
        // cannot swallow the `&`.
        script.push_str("{ ");
        script.push_str(&run.join(" "));
        script.push_str("\n} &\npid=$!\nwait \"$pid\"\nstatus=$?\n");
        // A trapped signal ends `wait` early. The container is stopping and the
        // runtime client exits once it has; one still pulling the image is killed
        // by the trap. Collect the client, then remove the container again in case
        // a start that was already under way created it after the stop.
        script.push_str(
            "if [ -n \"$stopping\" ]; then wait \"$pid\" 2>/dev/null; \"$rt\" rm -f \"$name\" >/dev/null 2>&1; exit 0; fi\n",
        );
        script.push_str("exit \"$status\"\n}");

        Ok(Built {
            run: script,
            template_vars: template_vars(
                &self.image,
                &container,
                self.runtime.shell_expr().into(),
                claim,
                &named,
            ),
            ports: named,
            data_dir,
        })
    }
}

fn template_vars(
    image: &str,
    container: &str,
    runtime: String,
    claim: Option<PortClaim>,
    named: &IndexMap<String, PortClaim>,
) -> IndexMap<String, String> {
    let mut vars = IndexMap::new();
    vars.insert("image".to_string(), image.to_string());
    vars.insert("container".to_string(), container.to_string());
    vars.insert("runtime".to_string(), runtime);
    if let Some(claim) = claim {
        vars.insert("port".to_string(), claim.port.to_string());
    }
    for (key, claim) in named {
        vars.insert(key.clone(), claim.port.to_string());
    }
    vars
}

impl Command {
    /// The command as separate arguments. The string form is split as a shell
    /// splits words, without expanding anything: on Windows no shell reads it.
    fn words(&self, name: &str) -> Result<Vec<String>> {
        match self {
            Self::Argv(argv) => Ok(argv.clone()),
            Self::Line(line) => shell_words::split(line).map_err(|err| {
                jdx_err::err!("[daemons.{name}].command: {err}; use an array of arguments")
            }),
        }
    }
}

impl Runtime {
    /// `{{ runtime }}` in a probe on Windows, where cmd.exe runs probes:
    /// [`RUNTIME_ENV`] when set, otherwise the first candidate on PATH, by name.
    /// The probe runs with the same PATH, and a name keeps it free of the spaces
    /// in a path such as `C:\Program Files\WSL\wslc.exe`, which cmd would split.
    fn probe_program(self, daemon_env: Option<String>) -> String {
        daemon_env
            .or_else(|| std::env::var(RUNTIME_ENV).ok())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                let candidates = self.candidates();
                candidates
                    .iter()
                    .find(|name| which::which(name).is_ok())
                    .unwrap_or(&candidates[0])
                    .to_string()
            })
    }
}

/// Quotes a program for cmd.exe unless it is a plain name: a space or one of
/// cmd's metacharacters would otherwise split or end the command.
fn quote_for_cmd(program: &str) -> String {
    if program.contains(|c: char| " &|<>^%()!,;=\"".contains(c)) {
        crate::presets::cmd_program(program)
    } else {
        program.to_string()
    }
}

/// Everything `mise daemons __container` needs to run a container daemon.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Launch {
    runtime: Runtime,
    container: String,
    /// Host directories to create before the container starts.
    create: Vec<PathBuf>,
    /// The arguments of `<runtime> run` after `--rm --name <container>`.
    args: Vec<String>,
}

impl Launch {
    /// The daemon's `run` on Windows, a cmd.exe command line as pitchfork runs it.
    fn command_line(&self, mise: &str) -> Result<String> {
        Ok(format!(
            "{} daemons __container --context {}",
            crate::presets::cmd_program(mise),
            mise_util::path::escape_arg_for_cmd_line(&serde_json::to_string(self)?),
        ))
    }
}

/// Run a container daemon in the foreground until it exits or the daemon is
/// stopped, and return its exit code. This is the shell script of the Unix
/// `run`, for Windows: remove a stale container by our name, start the
/// container, and on Ctrl+C (pitchfork's stop on Windows) stop it with the
/// runtime's grace period and remove it again.
pub async fn supervise(context: &str) -> Result<i32> {
    use std::process::Stdio;
    use tokio::process::Command;

    let launch: Launch = serde_json::from_str(context)?;
    let name = &launch.container;
    // Listen before anything starts, so a stop that comes early is not lost.
    let mut stop = StopRequest::listen()?;
    let rt = launch.runtime.program().map_err(|err| {
        jdx_err::err!(
            "daemon container {name} needs a container runtime, but {err}. Install Docker, Podman or WSL 2.9.3 or later (for wslc), set runtime on the daemon, or set {RUNTIME_ENV}."
        )
    })?;
    let quiet = |args: &[&str]| {
        let mut command = Command::new(&rt);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    };
    // A previous run that was killed rather than stopped leaves its container
    // behind; the name is ours, so it is safe to take.
    quiet(&["rm", "-f", name]).status().await?;
    for dir in &launch.create {
        // The runtime would create a missing source as root (or refuse it), which
        // is what creating it here is meant to avoid.
        if !dir.exists() {
            std::fs::create_dir_all(dir)
                .map_err(|err| jdx_err::err!("creating {}: {err}", dir.display()))?;
        }
    }
    let mut run = Command::new(&rt);
    run.args(["run", "--rm", "--name", name]).args(&launch.args);
    // Ctrl+C reaches every process on the console. The runtime's client would
    // exit on it and leave the container running, so it gets none; stopping the
    // container is this process's job.
    #[cfg(windows)]
    run.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
    let mut client = tokio::select! {
        biased;
        _ = stop.requested() => return Ok(0),
        client = async { run.spawn() } => client?,
    };
    tokio::select! {
        status = client.wait() => return Ok(status?.code().unwrap_or(1)),
        _ = stop.requested() => {}
    }
    let grace = STOP_TIMEOUT_SECS.to_string();
    quiet(&["stop", "-t", &grace, name]).status().await?;
    // The client may still be pulling the image, with no container to stop yet.
    let _ = client.start_kill();
    let _ = client.wait().await;
    // A start that was already under way may have created the container after
    // the stop.
    quiet(&["rm", "-f", name]).status().await?;
    Ok(0)
}

/// The ways a daemon is asked to stop: Ctrl+C, Ctrl+Break or closing the
/// console on Windows, SIGTERM, SIGINT or SIGHUP elsewhere.
struct StopRequest {
    #[cfg(windows)]
    signals: (
        tokio::signal::windows::CtrlC,
        tokio::signal::windows::CtrlBreak,
        tokio::signal::windows::CtrlClose,
    ),
    #[cfg(unix)]
    signals: [tokio::signal::unix::Signal; 3],
}

impl StopRequest {
    fn listen() -> Result<Self> {
        #[cfg(windows)]
        {
            use tokio::signal::windows::*;
            Ok(Self {
                signals: (ctrl_c()?, ctrl_break()?, ctrl_close()?),
            })
        }
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                signals: [
                    signal(SignalKind::terminate())?,
                    signal(SignalKind::interrupt())?,
                    signal(SignalKind::hangup())?,
                ],
            })
        }
    }

    async fn requested(&mut self) {
        #[cfg(windows)]
        {
            let (c, b, close) = &mut self.signals;
            tokio::select! {
                _ = c.recv() => {}
                _ = b.recv() => {}
                _ = close.recv() => {}
            }
        }
        #[cfg(unix)]
        {
            let [term, int, hup] = &mut self.signals;
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
                _ = hup.recv() => {}
            }
        }
    }
}

fn is_env_name(var: &str) -> bool {
    let mut chars = var.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A `-v` argument. A source that is a path (starts with `.`, `/` or `~`, or on
/// Windows with a drive such as `C:\`) is resolved against the project root and
/// created when missing, because Podman refuses a missing source and Docker
/// would create it owned by root. Anything else is a named volume, or an
/// anonymous one, and passes through.
fn resolve_volume(
    name: &str,
    root: &Path,
    volume: &str,
    create: &mut Vec<PathBuf>,
) -> Result<String> {
    resolve_volume_for(name, root, volume, create, cfg!(windows))
}

fn resolve_volume_for(
    name: &str,
    root: &Path,
    volume: &str,
    create: &mut Vec<PathBuf>,
    windows: bool,
) -> Result<String> {
    // The colon after a drive letter does not end the source.
    let drive = windows && has_drive(volume);
    let split = volume[if drive { 2 } else { 0 }..]
        .find(':')
        .map(|at| at + if drive { 2 } else { 0 });
    let (source, rest) = match split {
        Some(at) => (&volume[..at], Some(&volume[at + 1..])),
        None => (volume, None),
    };
    if volume.trim().is_empty() || source.is_empty() {
        bail!("[daemons.{name}].volumes entry {volume:?} needs a source");
    }
    let Some(rest) = rest else {
        return Ok(volume.to_string());
    };
    let is_path = drive
        || matches!(source.chars().next(), Some('.' | '/' | '~'))
        || (windows && source.starts_with('\\'));
    if !is_path {
        return Ok(volume.to_string());
    }
    let path = if drive {
        PathBuf::from(source)
    } else {
        root.join(mise_util::file::replace_path(source))
    };
    create.push(path.clone());
    Ok(format!("{}:{rest}", path.to_string_lossy()))
}

/// `C:\...` or `C:/...`.
fn has_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// The index of the script in `[<shell>, <options>..., "-c", <script>, ...]`, which a
/// shell evaluates. `-c` can be bundled with other short options (`-ec`) or follow
/// them (`-eu -c`).
fn shell_script_index(args: &[&str]) -> Option<usize> {
    // A Windows path uses `\\` even when this code is compiled elsewhere.
    let program = args
        .first()?
        .rsplit(['/', '\\'])
        .next()?
        .to_ascii_lowercase();
    let program = program.strip_suffix(".exe").unwrap_or(&program);
    if !matches!(program, "sh" | "bash" | "zsh" | "dash") {
        return None;
    }
    for (i, arg) in args.iter().enumerate().skip(1) {
        if arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c') {
            return Some(i + 1);
        }
        if !arg.starts_with('-') {
            return None;
        }
    }
    None
}

static RUNTIME_VARIABLE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"\{\{\s*runtime\s*\}\}").unwrap());

/// Fill the same variables as [`render_probes`] into `init` steps, which are shell
/// commands run before the container starts.
pub fn render_init(
    name: &str,
    steps: &mut Vec<String>,
    vars: &IndexMap<String, String>,
) -> Result<()> {
    let guard = image_guard(steps, vars);
    for step in steps.iter_mut() {
        check_shell_image(name, "init", step, vars)?;
        // With a guard, the steps use the value it has rendered and checked.
        if guard.is_some() {
            *step = IMAGE_VARIABLE
                .replace_all(step, regex::NoExpand("{{ __mise_image }}"))
                .into_owned();
        }
        substitute_str(step, vars);
    }
    if let Some(guard) = guard {
        steps.insert(0, guard);
    }
    Ok(())
}

/// Whether `init` uses an image that is itself a template.
pub fn needs_image_guard(steps: &[String], vars: &IndexMap<String, String>) -> bool {
    vars.get("image")
        .is_some_and(|image| is_templated_and_used(image, steps))
}

fn is_templated_and_used(image: &str, steps: &[String]) -> bool {
    IMAGE_TEMPLATE.is_match(image) && steps.iter().any(|step| IMAGE_VARIABLE.is_match(step))
}

/// The value of a templated image is known only once the daemon starts, so a step
/// ahead of the ones that use it stops the start unless it is one line of the
/// characters of a reference. The step renders it once into `__mise_image`, which
/// the steps after it use, so they get the value that was checked. pitchfork has
/// no `quote` filter, so it leaves the command to `mise x`, whose filter quotes
/// the value: whatever it holds, the check reads it as one word. The message has
/// no doubled braces, which would be rendered too.
fn image_guard(steps: &[String], vars: &IndexMap<String, String>) -> Option<String> {
    if !needs_image_guard(steps, vars) {
        return None;
    }
    let image = vars.get("image")?;
    // REFERENCE, for awk, where a `/` ends the pattern.
    let reference = REFERENCE.as_str().replace('/', r"\/");
    Some(format!(
        "{{% set __mise_image %}}{image}{{% endset %}}{{ printf '%s\\n' {{{{ __mise_image | quote }}}} | awk 'NR > 1 || !/{reference}/ || /^$/ || /^-/ {{ bad = 1 }} END {{ exit bad }}' || {{ echo 'mise: the image rendered to nothing, a flag, or characters a shell would read as syntax' >&2; exit 1; }}; }}"
    ))
}

/// The characters of an image reference, whose registry may be a bracketed IPv6
/// address.
static REFERENCE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^(\[[0-9A-Fa-f:.]+\])?[A-Za-z0-9._/:@-]*$").unwrap()
});

/// The characters of [`REFERENCE`], in any order.
static REFERENCE_FRAGMENTS: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9._/:@\[\]-]*$").unwrap());

static IMAGE_VARIABLE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"\{\{\s*image\s*\}\}").unwrap());

/// The expressions and tags of an image that is itself a template.
static IMAGE_TEMPLATE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(?s)\{\{.*?\}\}|\{%.*?%\}").unwrap());

/// `{{ image }}` is substituted into text a shell may read, so there the image must
/// be nothing but the characters of an image reference.
///
/// An image that is itself a template, such as `{{ vars.db_image }}`, is rendered
/// when the daemon starts, along with `run`, which `init` is part of. So `init`
/// takes the template as written: the text around its expressions is checked here,
/// and the rendered value by [`image_guard`]. Probes are rendered by pitchfork, which has no `[vars]`.
fn check_shell_image(
    name: &str,
    key: &str,
    text: &str,
    vars: &IndexMap<String, String>,
) -> Result<()> {
    if !IMAGE_VARIABLE.is_match(text) {
        return Ok(());
    }
    let Some(image) = vars.get("image") else {
        return Ok(());
    };
    let literal = IMAGE_TEMPLATE.replace_all(image, "");
    if literal != image.as_str() {
        if key != "init" {
            bail!(
                "[daemons.{name}].{key}: {{{{ image }}}} cannot be used with image {image:?}, a template that is rendered only for run and init"
            );
        }
        // cmd.exe runs init there, and cannot check the rendered value.
        if cfg!(windows) {
            bail!(
                "[daemons.{name}].{key}: {{{{ image }}}} cannot be used with image {image:?}, a template, on Windows"
            );
        }
    }
    // The text around a template's expressions is only part of a reference, such
    // as the brackets around an IPv6 address: the guard checks the whole.
    let pattern = if literal == image.as_str() {
        &REFERENCE
    } else {
        &REFERENCE_FRAGMENTS
    };
    if !pattern.is_match(&literal) {
        bail!(
            "[daemons.{name}].{key}: {{{{ image }}}} cannot be used with image {image:?}, which has characters a shell would read as syntax"
        );
    }
    Ok(())
}

/// Fill in `{{ image }}`, `{{ container }}`, `{{ runtime }}`, `{{ port }}` and the
/// named ports in `ready_cmd` and `health_cmd`: the container name and the runtime
/// are not known when the configuration is written. Any other `{{ ... }}`, such as pitchfork's
/// `{{ name }}`, is left for pitchfork.
pub fn render_probes(
    name: &str,
    table: &mut toml::Table,
    vars: &IndexMap<String, String>,
) -> Result<()> {
    for key in ["ready_cmd", "health_cmd"] {
        let Some(command) = super::presets::probe_command(table, key) else {
            continue;
        };
        let texts: Vec<&str> = match &*command {
            toml::Value::String(text) => vec![text],
            toml::Value::Array(items) => items.iter().filter_map(toml::Value::as_str).collect(),
            _ => vec![],
        };
        for text in texts {
            check_shell_image(name, key, text, vars)?;
        }
        // `runtime` is a shell expression, and an argv probe runs without a shell:
        // only the script of `sh -c "..."` evaluates it, anywhere else it would reach
        // a program as a literal name.
        if let toml::Value::Array(argv) = command {
            let args: Vec<&str> = argv.iter().filter_map(toml::Value::as_str).collect();
            let script = shell_script_index(&args);
            if args
                .iter()
                .enumerate()
                .any(|(i, arg)| Some(i) != script && RUNTIME_VARIABLE.is_match(arg))
            {
                bail!(
                    "[daemons.{name}].{key}: {{{{ runtime }}}} is a shell expression, so it works in the string form of the command, for example \"{{{{ runtime }}}} exec {{{{ container }}}} ...\", or as the script of [\"sh\", \"-c\", \"...\"], not as another argument"
                );
            }
        }
        match command {
            toml::Value::Array(_) if vars.contains_key(RUNTIME_FOR_SH) => {
                let mut vars = vars.clone();
                vars.insert("runtime".to_string(), vars[RUNTIME_FOR_SH].clone());
                substitute(command, &vars);
            }
            _ => substitute(command, vars),
        }
    }
    Ok(())
}

fn substitute(value: &mut toml::Value, vars: &IndexMap<String, String>) {
    match value {
        toml::Value::String(text) => substitute_str(text, vars),
        toml::Value::Array(items) => items.iter_mut().for_each(|item| substitute(item, vars)),
        _ => {}
    }
}

fn substitute_str(text: &mut String, vars: &IndexMap<String, String>) {
    // One pass, so that text filled in is never read as a placeholder.
    static VARIABLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#""\{\{\s*runtime\s*\}\}"|\{\{\s*(\w+)\s*\}\}"#).unwrap()
    });
    // On Windows a runtime with a space comes quoted, and quoting it again, as
    // Unix needs, would end the quotes. The written pair is the one to keep.
    *text = VARIABLE
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let found = match (caps.get(1), vars.get("runtime")) {
                (Some(name), _) => vars.get(name.as_str()).cloned(),
                (None, Some(runtime)) if runtime.starts_with('"') => Some(runtime.clone()),
                (None, Some(runtime)) => Some(format!("\"{runtime}\"")),
                (None, None) => None,
            };
            found.unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl(source: &str) -> Decl {
        let mut table: toml::Table = toml::from_str(source).unwrap();
        take("db", &mut table).unwrap().unwrap()
    }

    fn cx<'a>(root: &'a Path, claim: Option<PortClaim>) -> Context<'a> {
        Context {
            name: "db",
            root,
            namespace: "proj-abc",
            claim,
            env: vec![],
            runtime_env: None,
            default_data_dir: PathBuf::from("/state/data/db"),
            init: &[],
        }
    }

    #[test]
    fn a_table_without_image_is_not_a_container() {
        let mut table: toml::Table = toml::from_str("run = \"exec sleep 1\"").unwrap();
        assert!(take("db", &mut table).unwrap().is_none());
        assert!(table.contains_key("run"));
    }

    #[test]
    fn container_only_keys_need_image() {
        for key in [
            "command = \"x\"",
            "volumes = []",
            "runtime = \"podman\"",
            "container_port = 80",
            "data_mount = \"/data\"",
            "runtime_args = []",
        ] {
            let mut table: toml::Table = toml::from_str(&format!("run = \"x\"\n{key}")).unwrap();
            let err = take("db", &mut table).unwrap_err().to_string();
            assert!(err.contains("requires image"), "{key}: {err}");
        }
    }

    #[test]
    fn rejects_bad_declarations() {
        let bad = |source: &str| {
            let mut table: toml::Table = toml::from_str(source).unwrap();
            take("db", &mut table).unwrap_err().to_string()
        };
        assert!(bad("image = \"\"").contains("image"));
        assert!(bad("image = \"-v\"").contains("image"));
        assert!(bad("image = \"x\"\nruntime = \"lxc\"").contains("runtime"));
        assert!(bad("image = \"x\"\ndata_dir = \"d\"").contains("data_mount"));
        assert!(bad("image = \"x\"\ndata_mount = \"rel\"").contains("absolute"));
        assert!(bad("image = \"x\"\nports.port = 1").contains("cannot be"));
        assert!(bad("image = \"x\"\nports.a-b = 1").contains("port names"));
        assert!(
            bad("image = \"x\"\nports.http = 1\nports.http_port = 2").contains("same variable")
        );
        assert!(bad("image = \"x\"\nports.http = { host = 1 }").contains("container"));
        assert!(
            bad("image = \"x\"\nports.http = { container = 1, host = 2, auto = true }")
                .contains("both host and auto")
        );
        assert!(bad("image = \"x\"\nports.http = { container = 1, base = 2 }").contains("auto"));
        assert!(
            bad("image = \"x\"\nports.http = { container = 1, bogus = 2 }").contains("unknown")
        );
        assert!(bad("image = \"x\"\nports.http = \"80\"").contains("must be an integer"));
    }

    #[test]
    #[cfg(unix)]
    fn publishes_on_loopback_only() {
        let root = Path::new("/work/proj");
        let built = decl("image = \"postgres:18\"")
            .build(cx(root, Some(PortClaim::fixed(5432))))
            .unwrap();
        assert!(
            built.run.contains("-p 127.0.0.1:5432:5432"),
            "{}",
            built.run
        );
        assert!(!built.run.contains("-p 5432"));
        // No `--` before the image: wslc would take it for the image.
        assert!(built.run.contains(" 'postgres:18'"));
        assert!(!built.run.contains(" -- "));
    }

    #[test]
    #[cfg(unix)]
    fn container_port_defaults_to_the_base_of_an_auto_port() {
        let root = Path::new("/work/proj");
        let claim = PortClaim {
            port: 5440,
            base: 5432,
            stride: 1,
        };
        let built = decl("image = \"postgres:18\"")
            .build(cx(root, Some(claim)))
            .unwrap();
        assert!(
            built.run.contains("-p 127.0.0.1:5440:5432"),
            "{}",
            built.run
        );
        let built = decl("image = \"x\"\ncontainer_port = 80")
            .build(cx(root, Some(claim)))
            .unwrap();
        assert!(built.run.contains("-p 127.0.0.1:5440:80"), "{}", built.run);
    }

    #[test]
    #[cfg(unix)]
    fn named_ports_follow_the_primary_slot() {
        let root = Path::new("/work/proj");
        let claim = PortClaim {
            port: 26264,
            base: 26257,
            stride: 1,
        };
        let built = decl(
            "image = \"x\"\nports.http = { container = 8080, auto = true, base = 27000, stride = 2 }\nports.fixed = { container = 9, host = 4000 }\nports.same = 7000",
        )
        .build(cx(Path::new("/work/proj"), Some(claim)))
        .unwrap();
        assert_eq!(built.ports["http"].port, 27014);
        assert!(built.ports["http"].is_auto());
        assert!(!built.ports["fixed"].is_auto());
        assert_eq!(built.ports["fixed"].port, 4000);
        assert_eq!(built.ports["same"].port, 7000);
        assert!(built.run.contains("-p 127.0.0.1:27014:8080"));
        assert!(built.run.contains("-p 127.0.0.1:4000:9"));
        // The base defaults to the container port.
        let built = decl("image = \"x\"\nports.http = { container = 8080, auto = true }")
            .build(cx(root, Some(claim)))
            .unwrap();
        assert_eq!(built.ports["http"].port, 8087);
        let _ = root;
    }

    #[test]
    fn a_named_port_that_overflows_is_an_error() {
        let root = Path::new("/work/proj");
        let claim = PortClaim {
            port: 5439,
            base: 5432,
            stride: 1,
        };
        let err = decl("image = \"x\"\nports.http = { container = 80, auto = true, base = 65535 }")
            .build(cx(root, Some(claim)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeds 65535"), "{err}");
    }

    #[test]
    fn duplicate_host_ports_are_rejected() {
        let root = Path::new("/work/proj");
        let err = decl("image = \"x\"\nports.http = 5432")
            .build(cx(root, Some(PortClaim::fixed(5432))))
            .unwrap_err()
            .to_string();
        assert!(err.contains("more than once"), "{err}");
    }

    #[test]
    fn container_port_needs_a_published_port() {
        let err = decl("image = \"x\"\ncontainer_port = 80")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap_err()
            .to_string();
        assert!(err.contains("needs port"), "{err}");
    }

    #[test]
    #[cfg(unix)]
    fn the_name_carries_the_checkout_identity() {
        let readable = container_name("proj-abc", "db");
        assert!(readable.starts_with("mise-proj-abc-db-"), "{readable}");
        assert!(container_name("my proj/x", "db").starts_with("mise-my-proj-x-db-"));
        // Names that read alike stay distinct.
        assert_ne!(
            container_name("foo", "bar-db"),
            container_name("foo-bar", "db")
        );
        assert_ne!(container_name("a b", "db"), container_name("a-b", "db"));
        let built = decl("image = \"x\"")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap();
        assert!(built.run.contains("name='mise-proj-abc-db-"));
        assert!(built.run.contains("--label 'dev.mise.daemon=proj-abc/db'"));
        assert!(built.run.contains("--label 'dev.mise.project=/work/proj'"));
    }

    #[test]
    #[cfg(unix)]
    fn stale_containers_are_removed_and_stop_is_forwarded() {
        let built = decl("image = \"x\"")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap();
        let rm = built.run.find("\"$rt\" rm -f \"$name\"").unwrap();
        let run = built.run.find("\"$rt\" run --rm").unwrap();
        assert!(rm < run);
        assert!(built.run.contains("trap 'stopping=1; \"$rt\" stop -t 10"));
        // The client is killed too (it may still be pulling), and the name is
        // cleared once more afterwards.
        assert!(built.run.contains("kill \"$pid\""));
        assert!(
            built
                .run
                .contains("wait \"$pid\" 2>/dev/null; \"$rt\" rm -f")
        );
    }

    #[test]
    #[cfg(unix)]
    fn volumes_resolve_against_the_project_root() {
        let built = decl(
            "image = \"x\"\nvolumes = [\"./data:/data\", \"/abs:/abs:ro\", \"named:/n\", \"/anon\"]",
        )
        .build(cx(Path::new("/work/proj"), None))
        .unwrap();
        assert!(built.run.contains("-v '/work/proj/./data:/data'"));
        assert!(built.run.contains("-v '/abs:/abs:ro'"));
        assert!(built.run.contains("-v 'named:/n'"));
        assert!(built.run.contains("-v '/anon'"));
        // Path sources are created before the container starts; named volumes are not.
        assert!(
            built
                .run
                .contains("[ -e '/work/proj/./data' ] || mkdir -p '/work/proj/./data'")
        );
        assert!(!built.run.contains("mkdir -p 'named"));
    }

    #[test]
    #[cfg(unix)]
    fn data_mount_stores_data_per_checkout_by_default() {
        let built = decl("image = \"x\"\ndata_mount = \"/var/lib/data\"")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap();
        assert_eq!(built.data_dir, Some(PathBuf::from("/state/data/db")));
        assert!(built.run.contains("-v '/state/data/db:/var/lib/data'"));
        let built = decl("image = \"x\"\ndata_mount = \"/d\"\ndata_dir = \".data/db\"")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap();
        assert_eq!(built.data_dir, Some(PathBuf::from("/work/proj/.data/db")));
    }

    #[test]
    #[cfg(unix)]
    fn env_is_passed_by_name_so_values_stay_out_of_the_command() {
        let mut context = cx(Path::new("/work/proj"), None);
        context.env = vec!["POSTGRES_PASSWORD".into()];
        let built = decl("image = \"x\"").build(context).unwrap();
        assert!(built.run.contains(" -e POSTGRES_PASSWORD "));
        let mut context = cx(Path::new("/work/proj"), None);
        context.env = vec!["BAD NAME".into()];
        assert!(decl("image = \"x\"").build(context).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn command_is_shell_text_or_an_argv() {
        let line = decl("image = \"x\"\ncommand = \"start --insecure\"")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap();
        assert!(line.run.contains(" 'x' start --insecure\n} &"));
        // A trailing newline or comment stays inside the group.
        let multi = decl("image = \"x\"\ncommand = \"\"\"\nserve --flag # why\n\"\"\"")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap();
        assert!(
            multi.run.contains("serve --flag # why\n\n} &"),
            "{}",
            multi.run
        );
        let argv = decl("image = \"x\"\ncommand = [\"sh\", \"-c\", \"a b\"]")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap();
        assert!(argv.run.contains(" 'x' 'sh' '-c' 'a b'\n} &"));
    }

    #[test]
    fn runtime_args_are_passed_whole() {
        let built = decl("image = \"x\"\nruntime_args = [\"-e\", \"GREETING=hello world\"]")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap();
        // The script keeps the value one word; on Windows it is one argument.
        if cfg!(windows) {
            assert!(built.run.contains("GREETING=hello world"), "{}", built.run);
        } else {
            assert!(
                built.run.contains(" '-e' 'GREETING=hello world' 'x'"),
                "{}",
                built.run
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn runtime_args_come_before_the_image() {
        let built = decl("image = \"x\"\nruntime_args = [\"--shm-size=1g\"]")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap();
        let args = built.run.find("'--shm-size=1g'").unwrap();
        assert!(args < built.run.find(" 'x'").unwrap());
    }

    #[test]
    #[cfg(unix)]
    fn the_runtime_can_be_picked_or_overridden() {
        let auto = decl("image = \"x\"")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap();
        assert!(auto.run.contains("command -v docker"));
        assert!(auto.run.contains("neither docker nor podman"));
        let podman = decl("image = \"x\"\nruntime = \"podman\"")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap();
        assert!(podman.run.contains("${MISE_CONTAINER_RUNTIME:-podman}"));
        assert!(!podman.run.contains("command -v docker"));
        let wslc = decl("image = \"x\"\nruntime = \"wslc\"")
            .build(cx(Path::new("/work/proj"), None))
            .unwrap();
        assert!(wslc.run.contains("${MISE_CONTAINER_RUNTIME:-wslc}"));
        assert!(wslc.run.contains("wslc runs only on Windows"));
    }

    #[test]
    fn shell_script_index_accepts_windows_executable_names() {
        assert_eq!(shell_script_index(&["sh.exe", "-c", "x"]), Some(2));
        assert_eq!(
            shell_script_index(&["C:\\Git\\BASH.EXE", "-c", "x"]),
            Some(2)
        );
        assert_eq!(shell_script_index(&["python.exe", "-c", "x"]), None);
    }

    #[test]
    fn a_port_named_runtime_for_sh_does_not_shadow_the_runtime() {
        let mut vars = IndexMap::new();
        vars.insert("runtime".to_string(), "docker".to_string());
        vars.insert("runtime_for_sh".to_string(), "8080".to_string());
        let mut table: toml::Table = toml::from_str(
            "ready_cmd = [\"sh\", \"-c\", \"{{ runtime }} ps {{ runtime_for_sh }}\"]",
        )
        .unwrap();
        render_probes("db", &mut table, &vars).unwrap();
        assert_eq!(table["ready_cmd"][2].as_str().unwrap(), "docker ps 8080");
    }

    #[test]
    fn an_argv_probe_script_gets_the_runtime_quoted_for_sh() {
        let mut vars = IndexMap::new();
        vars.insert("runtime".to_string(), "\"C:\"^%\"x\"".to_string());
        vars.insert(RUNTIME_FOR_SH.to_string(), "'C:%x'".to_string());
        let mut table: toml::Table = toml::from_str(
            "ready_cmd = [\"sh\", \"-c\", \"{{ runtime }} ps\"]\nhealth_cmd = \"{{ runtime }} ps\"",
        )
        .unwrap();
        render_probes("db", &mut table, &vars).unwrap();
        assert_eq!(table["ready_cmd"][2].as_str(), Some("'C:%x' ps"));
        assert_eq!(table["health_cmd"].as_str(), Some("\"C:\"^%\"x\" ps"));
    }

    #[test]
    fn a_runtime_path_with_spaces_is_quoted_for_cmd() {
        assert_eq!(quote_for_cmd("wslc"), "wslc");
        assert_eq!(
            quote_for_cmd(r"C:\Program Files\WSL\wslc.exe"),
            r#""C:\Program Files\WSL\wslc.exe""#
        );
        assert_eq!(
            quote_for_cmd(r"C:\tools&utils\podman.exe"),
            r#""C:\tools&utils\podman.exe""#
        );
    }

    #[test]
    fn windows_runs_the_container_through_mise() {
        let launch = Launch {
            runtime: Runtime::Wslc,
            container: "mise-proj-db-1234".into(),
            create: vec![PathBuf::from(r"C:\state\data\db")],
            args: vec!["-e".into(), "PGPASSWORD".into(), "postgres:18".into()],
        };
        let line = launch
            .command_line(r"C:\Program Files\mise\mise.exe")
            .unwrap();
        assert!(
            line.starts_with(r#""C:\Program Files\mise\mise.exe" daemons __container --context "#),
            "{line}"
        );
        // The context reaches the command intact through cmd.exe's quoting.
        let context = &line[line.find("--context ").unwrap() + "--context ".len()..];
        let json = serde_json::to_string(&launch).unwrap();
        assert_eq!(
            context,
            mise_util::path::escape_arg_for_cmd_line(&json),
            "{context}"
        );
        let parsed: Launch = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, launch);
        assert!(json.contains("\"runtime\":\"wslc\""), "{json}");
    }

    #[test]
    fn the_command_string_is_split_into_words_without_a_shell() {
        let words = |source: &str| {
            let Some(command) = decl(source).command else {
                panic!("{source}")
            };
            command.words("db")
        };
        assert_eq!(
            words("image = \"x\"\ncommand = \"start --insecure 'a b'\"").unwrap(),
            ["start", "--insecure", "a b"]
        );
        assert_eq!(
            words("image = \"x\"\ncommand = [\"sh\", \"-c\", \"a b\"]").unwrap(),
            ["sh", "-c", "a b"]
        );
        let err = words("image = \"x\"\ncommand = \"start 'open\"")
            .unwrap_err()
            .to_string();
        assert!(err.contains("array of arguments"), "{err}");
    }

    #[test]
    fn windows_volume_sources_can_start_with_a_drive() {
        let root = Path::new(r"C:\work\proj");
        let mut create = Vec::new();
        let volume = |v: &str, create: &mut Vec<PathBuf>| {
            resolve_volume_for("db", root, v, create, true).unwrap()
        };
        assert_eq!(volume(r"D:\data:/data", &mut create), r"D:\data:/data");
        assert_eq!(volume("D:/data:/data:ro", &mut create), "D:/data:/data:ro");
        assert_eq!(create.len(), 2);
        assert_eq!(volume("named:/n", &mut create), "named:/n");
        assert_eq!(create.len(), 2);
        // Elsewhere, `c:/data` is the named volume `c`.
        let mut create = Vec::new();
        assert_eq!(
            resolve_volume_for("db", Path::new("/work"), "c:/data", &mut create, false).unwrap(),
            "c:/data"
        );
        assert!(create.is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn probes_see_the_container_runtime_and_ports() {
        let built = decl("image = \"x\"\nports.http = 8080")
            .build(cx(Path::new("/work/proj"), Some(PortClaim::fixed(5432))))
            .unwrap();
        let mut table: toml::Table = toml::from_str(
            "ready_cmd = \"{{ runtime }} exec {{ container }} true {{ port }} {{ http }} {{ name }}\"\nhealth_cmd = [\"c\", \"{{ container }}\"]",
        )
        .unwrap();
        render_probes("db", &mut table, &built.template_vars).unwrap();
        let ready = table["ready_cmd"].as_str().unwrap();
        assert!(ready.contains(" exec mise-proj-abc-db-"), "{ready}");
        // Pitchfork's own variables are left for pitchfork.
        assert!(ready.ends_with(" 5432 8080 {{ name }}"), "{ready}");
        assert!(ready.starts_with("${MISE_CONTAINER_RUNTIME:-"), "{ready}");
        assert!(
            table["health_cmd"][1]
                .as_str()
                .unwrap()
                .starts_with("mise-proj-abc-db-")
        );
        // An argv probe has no shell to evaluate the runtime expression.
        let mut argv: toml::Table =
            toml::from_str("ready_cmd = [\"{{ runtime }}\", \"exec\"]").unwrap();
        let err = render_probes("db", &mut argv, &built.template_vars)
            .unwrap_err()
            .to_string();
        assert!(err.contains("shell expression"), "{err}");
        // Options may come with or before `-c`.
        for shell in [
            "[\"bash\", \"-ec\", \"{{ runtime }} exec\"]",
            "[\"sh\", \"-eu\", \"-c\", \"{{ runtime }} exec\"]",
            "[\"/bin/sh\", \"-c\", \"{{ runtime }} exec\"]",
        ] {
            let mut table: toml::Table = toml::from_str(&format!("ready_cmd = {shell}")).unwrap();
            render_probes("db", &mut table, &built.template_vars).unwrap();
        }
        // Nor as an argument of another program, which gets it as a literal name.
        let mut timeout: toml::Table =
            toml::from_str("ready_cmd = [\"timeout\", \"5\", \"{{ runtime }}\", \"exec\"]")
                .unwrap();
        assert!(render_probes("db", &mut timeout, &built.template_vars).is_err());
        // Inside a shell it is evaluated, so that form is fine.
        let mut shell: toml::Table =
            toml::from_str("ready_cmd = [\"sh\", \"-c\", \"{{ runtime }} exec {{ container }}\"]")
                .unwrap();
        render_probes("db", &mut shell, &built.template_vars).unwrap();
        assert!(
            shell["ready_cmd"][2]
                .as_str()
                .unwrap()
                .contains(" exec mise-proj-abc-db-")
        );
    }
    #[cfg(unix)]
    #[test]
    fn the_guard_stops_a_rendered_image_a_shell_would_read_as_syntax() {
        let vars = IndexMap::from([("image".to_string(), "{{ vars.image }}".to_string())]);
        let mut steps = vec!["test {{ image }} = \"$EXPECTED\"".to_string()];
        render_init("db", &mut steps, &vars).unwrap();
        let init = steps.join(" && ");
        // Render it as `mise x` does at start, and run what comes out.
        let mut tera = mise_util::tera::get_tera(None);
        let mut passes = |value: &str| {
            let mut ctx = tera::Context::new();
            ctx.insert("vars", &IndexMap::from([("image", value)]));
            let script = mise_util::tera::render_str(&mut tera, &init, &ctx).unwrap();
            std::process::Command::new("sh")
                .arg("-c")
                .arg(script)
                .env("EXPECTED", value)
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        assert!(passes("ghcr.io/a/b_c:1.2@sha256:ab"));
        assert!(passes("[::1]:5000/team/db:3"));
        assert!(!passes("db:1'; exit 0; '"));
        assert!(!passes("db 1"));
        assert!(!passes("db:1\nMISE_IMAGE_END\nexit 0"));
        assert!(!passes("$(exit 0)"));
        assert!(!passes(""));
        assert!(!passes("--privileged"));
    }

    #[test]
    fn init_is_substituted_as_written_and_a_shell_image_is_checked() {
        let runtime = "${MISE_CONTAINER_RUNTIME:-docker}";
        let mut vars = IndexMap::from([("runtime".to_string(), runtime.to_string())]);
        let mut steps = vec!["\"{{ runtime }}\" ps && {{runtime}} ls".to_string()];
        render_init("db", &mut steps, &vars).unwrap();
        assert_eq!(steps[0], format!("\"{runtime}\" ps && {runtime} ls"));

        vars.insert("image".into(), "redis; rm -rf x".into());
        let mut steps = vec!["docker pull {{ image }}".to_string()];
        assert!(render_init("db", &mut steps, &vars).is_err());
        let mut probe: toml::Table = toml::from_str("ready_cmd = 'x {{image}}'").unwrap();
        assert!(render_probes("db", &mut probe, &vars).is_err());
        vars.insert("image".into(), "ghcr.io/a/b_c:1.2@sha256:ab".into());
        render_init("db", &mut steps, &vars).unwrap();
        assert_eq!(steps[0], "docker pull ghcr.io/a/b_c:1.2@sha256:ab");

        vars.insert("image".into(), "[::1]:5000/team/db:3".into());
        let mut steps = vec!["docker pull {{ image }}".to_string()];
        render_init("db", &mut steps, &vars).unwrap();
        assert_eq!(steps[0], "docker pull [::1]:5000/team/db:3");

        // A templated image reaches init as written, to be rendered with `run`.
        vars.insert(
            "image".into(),
            "{{ vars.registry }}/db:{{ vars.tag }}".into(),
        );
        let mut steps = vec!["docker pull {{ image }}".to_string()];
        if cfg!(windows) {
            assert!(render_init("db", &mut steps, &vars).is_err());
        } else {
            render_init("db", &mut steps, &vars).unwrap();
            assert!(
                steps[0].starts_with(
                    "{% set __mise_image %}{{ vars.registry }}/db:{{ vars.tag }}{% endset %}"
                ),
                "{}",
                steps[0]
            );
            assert_eq!(steps[1], "docker pull {{ __mise_image }}");
            vars.insert("image".into(), "[{{ vars.registry }}]:5000/db".into());
            let mut steps = vec!["docker pull {{ image }}".to_string()];
            render_init("db", &mut steps, &vars).unwrap();
        }
        let mut probe: toml::Table = toml::from_str("ready_cmd = 'x {{image}}'").unwrap();
        assert!(render_probes("db", &mut probe, &vars).is_err());

        // The text around the expressions is still checked.
        vars.insert("image".into(), "{{ vars.db_image }}; rm -rf x".into());
        let mut steps = vec!["docker pull {{ image }}".to_string()];
        assert!(render_init("db", &mut steps, &vars).is_err());

        // A runtime that comes quoted, as on Windows, is not quoted twice.
        vars.insert("runtime".into(), "\"C:\\a b\\docker.exe\"".into());
        let mut steps = vec!["\"{{ runtime }}\" ps && {{ runtime }} ls".to_string()];
        render_init("db", &mut steps, &vars).unwrap();
        assert_eq!(
            steps[0],
            "\"C:\\a b\\docker.exe\" ps && \"C:\\a b\\docker.exe\" ls"
        );
    }
}
