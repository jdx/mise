//! User-owned servers. A provider is never a member of a consumer's lifecycle.
use super::host::ConfigMap;
use super::{Daemon, DaemonSet, ports, presets, runtime};
use indexmap::IndexMap;
use jdx_err::{Result, bail};
use mise_util::env_diff::EnvMap;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Provider {
    pub name: String,
    pub source: PathBuf,
    pub declaration: toml::Table,
}

/// The presets that can run a shared server.
pub(crate) const PROVIDER_PRESETS: [&str; 3] = ["postgres", "cockroachdb", "nats"];

/// The keys a provider takes besides `preset` and `version`.
pub(crate) const PROVIDER_KEYS: [&str; 6] = [
    "port",
    "ports",
    "options",
    "data_dir",
    "tool",
    "ready_timeout",
];

pub fn directory(name: &str) -> PathBuf {
    mise_util::dirs::STATE.join("daemon-providers").join(name)
}

pub fn load(files: &ConfigMap) -> Result<IndexMap<String, Provider>> {
    load_selected(files, None)
}

pub fn load_selected(
    files: &ConfigMap,
    names: Option<&std::collections::HashSet<String>>,
) -> Result<IndexMap<String, Provider>> {
    let mut providers = IndexMap::new();
    for cf in files.values().rev() {
        let declarations = cf.daemon_providers();
        if declarations.is_empty() {
            continue;
        }
        for (name, declaration) in declarations {
            if names.is_some_and(|names| !names.contains(&name)) {
                continue;
            }
            if !super::host::is_global_config(cf.get_path()) {
                bail!(
                    "[daemon_providers] belongs in global mise configuration, not {}",
                    cf.get_path().display()
                );
            }
            super::validate_name("provider", &name)?;
            if !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            {
                bail!("invalid provider name {name:?}");
            }
            let provider = Provider {
                name: name.clone(),
                source: cf.get_path().into(),
                declaration,
            };
            providers.insert(name, provider);
        }
    }
    // Only the definition that wins is checked: a broken lower-precedence copy
    // of a provider is overridden, so it cannot be what runs.
    for provider in providers.values() {
        provider.daemon()?;
    }
    Ok(providers)
}

impl Provider {
    pub fn id(&self) -> String {
        format!("mise-provider-{}/server", self.name)
    }

    pub fn daemon(&self) -> Result<Daemon> {
        let mut table = self.declaration.clone();
        let preset = super::take_string(&mut table, "preset")?
            .ok_or_else(|| jdx_err::err!("provider {} requires preset", self.name))?;
        if !PROVIDER_PRESETS.contains(&preset.as_str()) {
            bail!(
                "provider {}: supported presets are postgres, cockroachdb and nats",
                self.name
            );
        }
        let version = super::take_string(&mut table, "version")?
            .ok_or_else(|| jdx_err::err!("provider {} requires version", self.name))?;
        for value in [
            Some(version.as_str()),
            table.get("tool").and_then(toml::Value::as_str),
        ]
        .into_iter()
        .flatten()
        {
            if value.contains("{{") || value.contains("{%") {
                bail!(
                    "provider versions and tools must be literal, not consumer-dependent templates"
                );
            }
        }
        for key in table.keys() {
            if !PROVIDER_KEYS.contains(&key.as_str()) {
                bail!(
                    "provider {} does not accept {key:?}; lifecycle and commands are managed by mise",
                    self.name
                );
            }
        }
        let ready_timeout = take_ready_timeout(&self.name, &mut table)?;
        let root = directory(&self.name);
        if preset == "nats" {
            super::providers_nats::configure(&mut table, &root)?;
        }
        let request = table.remove("port").unwrap_or_else(|| "auto".into());
        let claim = match ports::parse(&self.name, request)? {
            ports::PortRequest::Fixed(port) => ports::PortClaim::fixed(port),
            ports::PortRequest::Auto { base, stride } => ports::resolve_slot(
                "server",
                ports::hashed_slot(&root),
                base,
                stride,
                Some(presets::default_port(&preset)?),
                runtime::read_state(&root)?.ports.get("server").copied(),
            )?,
            _ => bail!("provider ports must be integers or auto allocations"),
        };
        table
            .entry("data_dir".to_string())
            .or_insert_with(|| root.join("data").to_string_lossy().into_owned().into());
        // Render unwrapped commands: the frozen tool environment below belongs to
        // this provider, never to a consuming project or the supervisor's shell.
        table.insert("mise".into(), false.into());
        // Shared stores can have several consumers' databases to checkpoint.
        // Pitchfork's short default can kill PostgreSQL before that completes.
        table.insert(
            "stop_signal".into(),
            toml::Value::Table(toml::Table::from_iter([
                (
                    "signal".into(),
                    if preset == "postgres" {
                        "SIGINT"
                    } else {
                        "SIGTERM"
                    }
                    .into(),
                ),
                ("timeout".into(), "60s".into()),
            ])),
        );

        table.insert("proxy_idle_timeout".into(), false.into());
        table.insert("auto".into(), toml::Value::Array(vec![]));
        let mut daemon = presets::expand(
            "server",
            &preset,
            &version,
            table,
            presets::Extras {
                init: &[],
                port: Some(claim),
                labels: &Default::default(),
                imported: false,
            },
            &self.source,
            &root,
        )?;
        // The readiness command is mise's; only its deadline is the user's.
        if let Some(timeout) = ready_timeout
            && let Some(toml::Value::Table(ready)) = daemon.table.get_mut("ready_cmd")
        {
            ready.insert("timeout".into(), timeout.into());
        }
        Ok(daemon)
    }

    /// Management follows the user's global configuration, never a consumer's
    /// tools or env. Persist only connection identity, not the user's environment.
    pub async fn runtime(&self) -> Result<runtime::Runtime> {
        let root = directory(&self.name);
        let previous = runtime::read_state(&root)?;
        let mut rt =
            super::host::global_runtime(previous.bin.is_file().then_some(previous.bin)).await?;
        let path = root.join("supervisor.json");
        if path.is_file() {
            let identity: EnvMap = serde_json::from_slice(&std::fs::read(path)?)?;
            rt.env.extend(identity);
        }
        Ok(rt)
    }

    pub async fn install(&self) -> Result<()> {
        super::host::install_provider_tools(&self.name, &self.source, &self.daemon()?).await
    }

    pub fn ensure_runnable_as_user(&self) -> Result<()> {
        match self.daemon()?.preset {
            Some(preset) => {
                presets::ensure_runnable_as_user(&format!("daemon provider {}", self.name), &preset)
            }
            None => Ok(()),
        }
    }

    pub async fn prepare(&self, rt: &runtime::Runtime, force_registration: bool) -> Result<()> {
        let root = directory(&self.name);
        std::fs::create_dir_all(&root)?;
        let _lock = mise_util::lock_file::LockFile::at(&root.join("provider.lock")).lock()?;
        let connection = root.join("supervisor.json");
        let owner = Box::pin(self.runtime()).await?;
        let identity = supervisor_identity(&owner.env);
        if supervisor_identity(&rt.env) != identity {
            bail!(
                "provider {} belongs to the user's supervisor; remove the consumer's Pitchfork directory overrides",
                self.name
            );
        }
        runtime::write_if_changed(&connection, &serde_json::to_vec(&identity)?)?;
        let rt = &owner;
        let path = root.join("definition.json");
        let desired = serde_json::to_vec(&self.declaration)?;
        if std::fs::read(&path).is_ok_and(|old| old != desired)
            && rt.active(&root, &runtime::read_state(&root)?).await?
        {
            bail!(
                "provider {} configuration changed while running; use `mise daemons providers restart {}`",
                self.name,
                self.name
            );
        }
        let mut daemon = self.daemon()?;
        let mut env = base_env();
        let mut paths = super::host::provider_tool_paths(&self.name, &self.source, &daemon).await?;
        paths.extend([
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
            PathBuf::from("/usr/sbin"),
            PathBuf::from("/sbin"),
        ]);
        env.insert(
            "PATH".into(),
            std::env::join_paths(paths)?.to_string_lossy().into_owned(),
        );
        let mut commands = IndexMap::new();
        for key in ["run", "ready_cmd", "health_cmd"] {
            if let Some(command) =
                presets::probe_command(&mut daemon.table, key).and_then(|v| v.as_str())
            {
                commands.insert(key.to_string(), command.to_string());
            }
        }
        let manifest = root.join("execution.json");
        let execution = Execution {
            data_dir: daemon.data_dir.clone().expect("provider data"),
            jetstream: self
                .declaration
                .get("options")
                .and_then(|v| v.get("jetstream"))
                .and_then(toml::Value::as_bool)
                .unwrap_or(true),
            preset: daemon.preset.clone().expect("provider preset"),
            port: daemon.port.expect("provider port").port,
            env,
            commands,
            root: root.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&execution)?;
        if std::fs::read(&manifest).is_ok_and(|old| !execution.matches_process(&old))
            && rt.active(&root, &runtime::read_state(&root)?).await?
        {
            bail!(
                "provider {} execution environment changed; restart it explicitly",
                self.name
            );
        }
        if execution.preset == "nats" && !rt.active(&root, &runtime::read_state(&root)?).await? {
            let _resources =
                mise_util::lock_file::LockFile::at(&root.join("resources.lock")).lock()?;
            super::providers_nats::prepare(&execution).await?;
        }
        runtime::write_if_changed(&manifest, &bytes)?;
        for key in execution.commands.keys() {
            let command = presets::probe_command(&mut daemon.table, key)
                .expect("a command read from this table");
            *command = format!(
                "{} daemons __provider-exec {} {}",
                presets::quote(mise_util::env::MISE_BIN.to_string_lossy()),
                presets::quote(manifest.to_string_lossy()),
                key
            )
            .into();
        }
        let set = DaemonSet {
            daemons: IndexMap::from([("server".into(), daemon)]),
            namespaces: IndexMap::from([(root.clone(), format!("mise-provider-{}", self.name))]),
            ..Default::default()
        };
        Box::pin(rt.prepare(&root, &set, force_registration, true, &["server".into()])).await?;
        runtime::write_if_changed(&path, &desired)?;
        Ok(())
    }
}

/// Pitchfork parses the duration; this only refuses what it would reject later
/// with an error that does not name the provider.
fn take_ready_timeout(name: &str, table: &mut toml::Table) -> Result<Option<String>> {
    match table.remove("ready_timeout") {
        None => Ok(None),
        Some(toml::Value::String(duration))
            if duration
                .trim_start()
                .starts_with(|c: char| c.is_ascii_digit()) =>
        {
            Ok(Some(duration))
        }
        Some(other) => bail!(
            "provider {name}: ready_timeout must be a duration string such as \"15m\"; got {other}"
        ),
    }
}

fn supervisor_identity(env: &EnvMap) -> EnvMap {
    let value = |key: &str| {
        env.get(key)
            .cloned()
            .or_else(|| mise_util::env::PRISTINE_ENV.get(key).cloned())
    };
    let home =
        value("HOME").unwrap_or_else(|| mise_util::dirs::HOME.to_string_lossy().into_owned());
    let state = value("PITCHFORK_STATE_DIR").unwrap_or_else(|| {
        let base = value("XDG_STATE_HOME").unwrap_or_else(|| format!("{home}/.local/state"));
        format!("{base}/pitchfork")
    });
    let config =
        value("PITCHFORK_CONFIG_DIR").unwrap_or_else(|| format!("{home}/.config/pitchfork"));
    EnvMap::from_iter([
        ("HOME".into(), home),
        ("PITCHFORK_STATE_DIR".into(), state),
        ("PITCHFORK_CONFIG_DIR".into(), config),
    ])
}

fn base_env() -> EnvMap {
    let mut env = EnvMap::new();
    env.insert(
        "HOME".into(),
        mise_util::dirs::HOME.to_string_lossy().into_owned(),
    );
    env.insert("LANG".into(), "C.UTF-8".into());
    env.insert("MISE_EXPERIMENTAL".into(), "1".into());
    for (key, value) in [
        ("MISE_STATE_DIR", &*mise_util::dirs::STATE),
        ("MISE_DATA_DIR", &*mise_util::dirs::DATA),
        ("MISE_CONFIG_DIR", &*mise_util::dirs::CONFIG),
    ] {
        env.insert(key.into(), value.to_string_lossy().into_owned());
    }
    env
}

#[derive(Serialize, Deserialize)]
pub struct Execution {
    // Older provider manifests still serve process and probe execution.
    #[serde(default)]
    pub preset: String,
    #[serde(default)]
    pub port: u16,
    pub env: EnvMap,
    pub commands: IndexMap<String, String>,
    pub root: PathBuf,
    #[serde(default)]
    pub data_dir: PathBuf,
    #[serde(default)]
    pub jetstream: bool,
}

impl Execution {
    // Resource metadata may grow across releases without changing the server.
    pub fn matches_process(&self, previous: &[u8]) -> bool {
        serde_json::from_slice::<Self>(previous).is_ok_and(|old| {
            self.env == old.env && self.commands == old.commands && self.root == old.root
        })
    }
}

#[derive(Debug, Clone)]
pub struct Binding {
    pub provider: Provider,
    pub resource: String,
}

pub fn validate_resource(resource: &str) -> Result<()> {
    if resource.is_empty()
        || resource.len() > 63
        || !resource.starts_with(|c: char| c.is_ascii_lowercase())
        || !resource
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        bail!(
            "resource names must begin with a lowercase letter and contain at most 63 lowercase letters, digits or underscores"
        );
    }
    Ok(())
}

/// Starts every resource name mise derives, and no name a project may choose.
const GENERATED_PREFIX: &str = "mise_";

fn resource_name(root: &Path, name: &str) -> String {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    format!(
        "{GENERATED_PREFIX}{}",
        mise_util::hash::hash_to_str(&(root, name))
    )
}

/// A database on a shared server that belongs to one checkout, recorded in that
/// checkout's daemon state so `mise daemons prune` can drop it with the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedResource {
    pub provider: String,
    pub resource: String,
}

/// The presets whose resources prune drops. A NATS account is kept, as it
/// always was: removing one means rewriting a running server's accounts.
const DROPPED_BY_PRUNE: [&str; 2] = ["postgres", "cockroachdb"];

/// The resources in `set` that belong to `root` and nothing else.
///
/// Only a name mise derived from `root` qualifies. That name is a hash of the
/// checkout's canonical path, and an explicit `resource` may not use the prefix
/// generated names start with, so no other checkout can be using it. An
/// explicit `resource` is how consumers share a database on purpose, so the
/// checkout that names one does not own it, and neither does a daemon from
/// another root that happens to be in this set.
pub(crate) fn owned_resources(root: &Path, set: &DaemonSet) -> Vec<OwnedResource> {
    set.daemons
        .values()
        .filter_map(|daemon| {
            let binding = daemon.provider.as_ref()?;
            let preset = binding
                .provider
                .declaration
                .get("preset")
                .and_then(toml::Value::as_str)?;
            (DROPPED_BY_PRUNE.contains(&preset)
                && binding.resource == resource_name(root, &daemon.name))
            .then(|| OwnedResource {
                provider: binding.provider.name.clone(),
                resource: binding.resource.clone(),
            })
        })
        .collect()
}

/// Drops a database recorded as an [`OwnedResource`], for `mise daemons prune`.
///
/// Nothing needs dropping when the provider has no state at all: it never ran,
/// or its state directory was removed along with the data in it. Every other
/// case needs the server to answer, and any failure is returned so the caller
/// keeps the record for a later run: a provider that is not running, or a
/// server that refuses because a client is still connected. The server is never
/// started here, and connections are never forced closed.
///
/// `still_gone` is asked last, right before the statement runs, so a checkout
/// restored while prune was stopping its daemons keeps its database.
pub async fn drop_owned(owned: &OwnedResource, still_gone: impl Fn() -> bool) -> Result<()> {
    validate_resource(&owned.resource)?;
    if owned.provider.is_empty()
        || !owned
            .provider
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        bail!("invalid provider name {:?}", owned.provider);
    }
    let root = directory(&owned.provider);
    // Only the provider's whole state directory being gone counts as its data
    // being gone. One that exists without its execution metadata may still
    // hold a server's data, so that is a question for a later run.
    match std::fs::symlink_metadata(&root) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
        Ok(_) => {}
    }
    let start_it = format!(
        "start it with `mise daemons providers start {}`, then prune again",
        owned.provider
    );
    let execution: Execution = match std::fs::read(root.join("execution.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => bail!(
            "provider {} has no execution metadata, so database {} cannot be dropped; {start_it}",
            owned.provider,
            owned.resource
        ),
        Err(err) => return Err(err.into()),
    };
    if !DROPPED_BY_PRUNE.contains(&execution.preset.as_str()) || execution.port == 0 {
        bail!(
            "provider {} has metadata from an older mise; run `mise daemons providers restart {}`, then prune again",
            owned.provider,
            owned.provider
        );
    }
    // Everything from here to the drop happens under the lock that provisioning
    // takes, so waiting for it cannot leave a stale answer behind: each check is
    // made after the wait, as close to the statement as it can be.
    let _lock = mise_util::lock_file::LockFile::at(&root.join("resources.lock")).lock()?;
    // Something answering on the port is not enough: a fixed port is free while
    // its provider is stopped, and another server there would take the drop.
    // The provider's own supervisor saying its server runs is, because that
    // server holds the port for as long as it does.
    let provider = Provider {
        name: owned.provider.clone(),
        source: super::host::global_config_path(),
        declaration: toml::Table::new(),
    };
    let status = match provider.runtime().await {
        Ok(rt) => rt.status(&root, &provider.id()).await,
        Err(err) => Err(err),
    }
    .map_err(|err| {
        jdx_err::err!(
            "cannot tell whether provider {} is running, so database {} was not dropped; {start_it}: {err:#}",
            owned.provider,
            owned.resource
        )
    })?;
    if status["status"].as_str() != Some("running") {
        bail!(
            "provider {} is not running, so database {} cannot be dropped; {start_it}",
            owned.provider,
            owned.resource
        );
    }
    let drop = if execution.preset == "postgres" {
        format!("DROP DATABASE IF EXISTS \"{}\"", owned.resource)
    } else {
        format!("DROP DATABASE IF EXISTS \"{}\" CASCADE", owned.resource)
    };
    let statements = if execution.preset == "postgres" {
        // PostgreSQL can also say which data it serves, and asking on the
        // connection that runs the drop settles whose server takes it: one
        // that replaced the provider on the port would have to be serving the
        // provider's own data directory to get this far.
        vec![postgres_identity_guard(&execution, owned)?, drop]
    } else {
        vec![drop]
    };
    // Last, after every check that waits on another process, so a checkout
    // restored during those waits keeps its database.
    if !still_gone() {
        bail!(
            "its checkout exists again, so database {} on provider {} was kept",
            owned.resource,
            owned.provider
        );
    }
    sql_session(&execution, &statements).await.map_err(|err| {
        err.wrap_err(format!(
            "cannot drop database {} on provider {}",
            owned.resource, owned.provider
        ))
    })?;
    Ok(())
}

/// A statement that fails unless the server running it serves the provider's
/// own data directory, under either spelling of its path: the one mise passed
/// to the server, or the canonical one.
fn postgres_identity_guard(execution: &Execution, owned: &OwnedResource) -> Result<String> {
    if execution.data_dir.as_os_str().is_empty() {
        bail!(
            "provider {} has no recorded data directory, so the server on its port cannot be identified",
            owned.provider
        );
    }
    let literal = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "''"));
    let canonical = execution
        .data_dir
        .canonicalize()
        .unwrap_or_else(|_| execution.data_dir.clone());
    // PostgreSQL reports the path it was started with, cleaned up lexically
    // but with its symlinks left alone; the canonical spelling covers a server
    // started through the resolved path.
    let spellings = [
        literal(&execution.data_dir),
        literal(&lexically_clean(&execution.data_dir)),
        literal(&canonical),
    ]
    .join(", ");
    let body = format!(
        "BEGIN IF current_setting('data_directory') NOT IN ({spellings}) THEN \
         RAISE EXCEPTION 'the server on this port does not serve the data of provider {}'; \
         END IF; END",
        owned.provider
    );
    // A dollar quote ends at the first copy of its delimiter, quoted path or
    // not, so the delimiter has to be one the body does not contain.
    let delimiter = (0..)
        .map(|n| format!("$mise{n}$"))
        .find(|delimiter| !body.contains(delimiter.as_str()))
        .expect("a body of finite length leaves some delimiter unused");
    Ok(format!("DO {delimiter} {body} {delimiter}"))
}

/// A path the way PostgreSQL's `canonicalize_path` writes it: no `.`, no
/// repeated or trailing separators, and each `..` taken out with the component
/// before it, without looking at the filesystem.
fn lexically_clean(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match clean.components().next_back() {
                Some(Component::Normal(_)) => {
                    clean.pop();
                }
                // The parent of the root is the root.
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => clean.push(".."),
            },
            other => clean.push(other.as_os_str()),
        }
    }
    clean
}

/// Runs one statement against a PostgreSQL or CockroachDB provider as its local
/// superuser and returns the rows, one per line.
pub async fn sql(execution: &Execution, query: &str) -> Result<String> {
    sql_session(execution, &[query.to_string()]).await
}

/// Runs statements in order on one connection, each in its own transaction,
/// stopping at the first that fails.
async fn sql_session(execution: &Execution, statements: &[String]) -> Result<String> {
    let postgres = execution.preset == "postgres";
    let port = execution.port.to_string();
    let mut cmd = tokio::process::Command::new(if postgres { "psql" } else { "cockroach" });
    cmd.env_clear()
        .envs(&execution.env)
        .env("PGCONNECT_TIMEOUT", "5")
        .current_dir(&execution.root)
        .kill_on_drop(true);
    if postgres {
        cmd.env("PGOPTIONS", "-c statement_timeout=30000").args([
            "-X",
            "-A",
            "-t",
            "-v",
            "ON_ERROR_STOP=1",
            "-h",
            "127.0.0.1",
            "-p",
            &port,
            "-U",
            "postgres",
            "-d",
            "postgres",
        ]);
        for statement in statements {
            cmd.args(["-c", statement]);
        }
    } else {
        cmd.args([
            "sql",
            "--insecure",
            &format!("--host=127.0.0.1:{port}"),
            "--database=defaultdb",
            "--format=tsv",
        ]);
        for statement in statements {
            cmd.args(["--execute", statement]);
        }
    }
    let output = tokio::time::timeout(std::time::Duration::from_secs(40), cmd.output()).await??;
    if !output.status.success() {
        bail!(
            "{} failed: {}",
            if postgres { "psql" } else { "cockroach sql" },
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let output = String::from_utf8(output.stdout)?;
    // Cockroach's TSV includes a column heading, unlike psql's tuples-only mode.
    Ok(if postgres {
        output
    } else {
        output.lines().skip(1).collect::<Vec<_>>().join("\n")
    })
}

pub fn binding(
    providers: &IndexMap<String, Provider>,
    name: &str,
    mut table: toml::Table,
    source: PathBuf,
    root: PathBuf,
) -> Result<Daemon> {
    let provider_name = super::take_string(&mut table, "provider")?
        .ok_or_else(|| jdx_err::err!("provider must be a string"))?;
    let resource = match super::take_string(&mut table, "resource")? {
        // The prefix belongs to generated names. `mise daemons prune` drops a
        // generated database once its checkout is gone, so one selected here by
        // name would be dropped under the other checkouts sharing it.
        Some(explicit) if explicit.starts_with(GENERATED_PREFIX) => bail!(
            "[daemons.{name}] resource {explicit:?}: names starting with {GENERATED_PREFIX:?} are reserved for the databases mise names after each checkout"
        ),
        Some(explicit) => explicit,
        None => resource_name(&root, name),
    };
    validate_resource(&resource)?;
    if let Some(key) = table.keys().next() {
        bail!(
            "[daemons.{name}] cannot override {key:?} alongside provider; configure the server globally"
        );
    }
    let provider = providers
        .get(&provider_name)
        .ok_or_else(|| {
            jdx_err::err!(
                "unknown daemon provider {provider_name:?}; define it in global [daemon_providers]"
            )
        })?
        .clone();
    let mut export_provider = provider.clone();
    let preset = provider
        .declaration
        .get("preset")
        .and_then(toml::Value::as_str)
        .unwrap_or_default();
    let mut exports = if preset == "nats" {
        export_provider.daemon()?.exports
    } else {
        let options = export_provider
            .declaration
            .entry("options".to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .ok_or_else(|| jdx_err::err!("provider options must be a table"))?;
        options.insert("database".into(), resource.clone().into());
        export_provider.daemon()?.exports
    };
    if preset == "nats" {
        let port = provider.daemon()?.port.expect("provider port").port;
        exports.insert(
            "NATS_URL".into(),
            super::providers_nats::url(&directory(&provider.name), &resource, port)?,
        );
    }
    let command = format!(
        "{} daemons __resource {} {}",
        presets::quote(mise_util::env::MISE_BIN.to_string_lossy()),
        presets::quote(directory(&provider.name).to_string_lossy()),
        presets::quote(&resource)
    );
    Ok(Daemon {
        name: name.into(),
        source,
        root,
        table: toml::toml! { run = command mise = false proxy = false ready_output = { pattern = "mise shared resource ready", timeout = "120s" } },
        preset: Some(preset.into()),
        data_dir: None,
        task: None,
        tool: None,
        provider: Some(Binding { provider, resource }),
        exports,
        imported: false,
        port: None,
        named_ports: Default::default(),
        host: None,
    })
}

pub async fn install_set(set: &DaemonSet) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for binding in set.daemons.values().filter_map(|d| d.provider.as_ref()) {
        if seen.insert(&binding.provider.name) {
            binding.provider.install().await?;
        }
    }
    Ok(())
}

pub async fn prepare_set(
    rt: &runtime::Runtime,
    set: &DaemonSet,
    force_registration: bool,
) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for binding in set.daemons.values().filter_map(|d| d.provider.as_ref()) {
        if seen.insert(&binding.provider.name) {
            Box::pin(binding.provider.prepare(rt, force_registration)).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(name: &str, extra: toml::Table) -> Provider {
        let mut declaration = toml::toml! { preset = "postgres" version = "18" };
        declaration.extend(extra);
        Provider {
            name: name.into(),
            source: crate::host::global_config_path(),
            declaration,
        }
    }

    #[test]
    fn providers_own_their_process_environment_and_lifecycle() {
        let p = provider("test-postgres", toml::Table::new());
        let d = p.daemon().unwrap();
        assert_eq!(d.root, directory("test-postgres"));
        assert_eq!(d.data_dir.unwrap(), directory("test-postgres").join("data"));
        assert_eq!(d.table["mise"].as_bool(), Some(false));
        assert_eq!(d.table["proxy_idle_timeout"].as_bool(), Some(false));
        assert!(d.table["auto"].as_array().unwrap().is_empty());
        assert!(!base_env().contains_key("MISE_ENV"));
        assert!(!base_env().contains_key("DATABASE_URL"));
        assert!(!base_env().contains_key("GITHUB_TOKEN"));
    }

    #[test]
    fn a_provider_sets_only_the_deadline_of_its_readiness_check() {
        let check = |extra| provider("test", extra).daemon().unwrap().table["ready_cmd"].clone();
        let default = check(toml::Table::new());
        let longer = check(toml::toml! { ready_timeout = "15m" });
        assert_eq!(default["timeout"].as_str(), Some("5m"));
        assert_eq!(longer["timeout"].as_str(), Some("15m"));
        assert_eq!(longer["run"], default["run"]);

        for invalid in [toml::Value::from(900), "soon".into()] {
            let p = provider(
                "test",
                toml::Table::from_iter([("ready_timeout".into(), invalid)]),
            );
            let error = p.daemon().unwrap_err().to_string();
            assert!(
                error.contains("ready_timeout must be a duration"),
                "{error}"
            );
        }
    }

    #[test]
    fn provider_options_cannot_override_ownership() {
        for key in [
            "run",
            "depends",
            "auto",
            "env",
            "task",
            "project",
            "proxy_idle_timeout",
        ] {
            let p = provider(
                "test",
                toml::Table::from_iter([(key.into(), "unexpected".into())]),
            );
            assert!(
                p.daemon()
                    .unwrap_err()
                    .to_string()
                    .contains("does not accept")
            );
        }
    }

    #[test]
    fn process_comparison_ignores_metadata_but_protects_execution() {
        let old = serde_json::json!({"env": {"PATH": "/bin"}, "commands": {"run": "postgres"}, "root": "/tmp/provider"});
        let bytes = serde_json::to_vec(&old).unwrap();
        let mut desired: Execution = serde_json::from_value(old).unwrap();
        desired.preset = "postgres".into();
        desired.port = 5432;
        assert!(desired.matches_process(&bytes));
        desired.env.insert("INJECTED".into(), "value".into());
        assert!(!desired.matches_process(&bytes));
        desired.env.remove("INJECTED");
        desired.commands.insert("run".into(), "other".into());
        assert!(!desired.matches_process(&bytes));
        assert!(!desired.matches_process(b"{broken"));
    }

    #[test]
    fn old_manifests_remain_readable_for_processes_and_probes() {
        let execution: Execution = serde_json::from_value(serde_json::json!({
            "env": {"PATH": "/bin"}, "commands": {"ready_cmd": "true"}, "root": "/tmp/provider"
        }))
        .unwrap();
        assert_eq!(execution.commands["ready_cmd"], "true");
        assert_eq!(execution.env["PATH"], "/bin");
        assert_eq!(execution.root, PathBuf::from("/tmp/provider"));
    }

    #[test]
    fn provider_ports_are_stable_and_use_nonzero_slots() {
        let p = provider("stable", toml::Table::new());
        let first = p.daemon().unwrap().port.unwrap();
        assert_eq!(first, p.daemon().unwrap().port.unwrap());
        assert!(first.port > first.base);
    }
    #[test]
    fn resource_identity_is_per_checkout_and_daemon() {
        let root = tempfile::tempdir().unwrap();
        let one = resource_name(root.path(), "db");
        assert_eq!(one, resource_name(root.path(), "db"));
        assert_ne!(one, resource_name(root.path(), "other"));
        assert_ne!(one, resource_name(&root.path().join("other"), "db"));
        validate_resource(&one).unwrap();
        for invalid in ["", "../db", "a'b", "A", "a-b", &"a".repeat(64)] {
            assert!(validate_resource(invalid).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn resource_identity_follows_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        let link = root.path().join("link");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(resource_name(&real, "db"), resource_name(&link, "db"));
    }

    fn consumers(root: &Path, declarations: &[(&str, toml::Table)]) -> DaemonSet {
        let providers = IndexMap::from([
            ("pg".to_string(), provider("pg", toml::Table::new())),
            (
                "crdb".to_string(),
                Provider {
                    name: "crdb".into(),
                    source: crate::host::global_config_path(),
                    declaration: toml::toml! { preset = "cockroachdb" version = "25" },
                },
            ),
            (
                "bus".to_string(),
                Provider {
                    name: "bus".into(),
                    source: crate::host::global_config_path(),
                    declaration: toml::toml! { preset = "nats" version = "2" },
                },
            ),
        ]);
        let daemons = declarations
            .iter()
            .map(|(name, table)| {
                let daemon = binding(
                    &providers,
                    name,
                    table.clone(),
                    root.join("mise.toml"),
                    root.into(),
                )
                .unwrap();
                (name.to_string(), daemon)
            })
            .collect();
        DaemonSet {
            daemons,
            ..Default::default()
        }
    }

    #[test]
    fn a_checkout_owns_only_the_databases_named_after_it() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let mut set = consumers(
            root.path(),
            &[
                ("db", toml::toml! { provider = "pg" }),
                ("analytics", toml::toml! { provider = "crdb" }),
                // Shared on purpose: no single checkout owns it.
                (
                    "shared",
                    toml::toml! { provider = "pg" resource = "shared_app" },
                ),
                // Prune does not remove NATS accounts.
                ("messages", toml::toml! { provider = "bus" }),
            ],
        );
        // A daemon from another root is that root's to clean up.
        set.daemons.extend(
            consumers(
                elsewhere.path(),
                &[("other", toml::toml! { provider = "pg" })],
            )
            .daemons,
        );
        assert_eq!(
            owned_resources(root.path(), &set),
            vec![
                OwnedResource {
                    provider: "pg".into(),
                    resource: resource_name(root.path(), "db"),
                },
                OwnedResource {
                    provider: "crdb".into(),
                    resource: resource_name(root.path(), "analytics"),
                },
            ]
        );
    }

    fn write_execution(name: &str, port: u16, data_dir: &Path) {
        let root = directory(name);
        std::fs::create_dir_all(&root).unwrap();
        let execution = Execution {
            preset: "postgres".into(),
            port,
            env: EnvMap::new(),
            commands: IndexMap::new(),
            root: root.clone(),
            data_dir: data_dir.into(),
            jetstream: false,
        };
        std::fs::write(
            root.join("execution.json"),
            serde_json::to_vec(&execution).unwrap(),
        )
        .unwrap();
    }

    fn owned(provider: &str) -> OwnedResource {
        OwnedResource {
            provider: provider.into(),
            resource: "mise_abc".into(),
        }
    }

    #[tokio::test]
    async fn a_database_whose_provider_never_ran_needs_no_drop() {
        drop_owned(&owned("prune-test-never-ran"), || true)
            .await
            .unwrap();
    }

    #[test]
    fn the_drop_runs_only_on_the_server_serving_the_providers_data() {
        let data = tempfile::tempdir().unwrap();
        let quoted = data.path().join("it's");
        let execution = Execution {
            preset: "postgres".into(),
            port: 1,
            env: EnvMap::new(),
            commands: IndexMap::new(),
            root: data.path().into(),
            data_dir: quoted.clone(),
            jetstream: false,
        };
        let guard = postgres_identity_guard(&execution, &owned("pg")).unwrap();
        assert!(
            guard.contains("current_setting('data_directory') NOT IN"),
            "{guard}"
        );
        assert!(guard.contains("RAISE EXCEPTION"), "{guard}");
        // A quote in the path stays inside its literal.
        assert!(
            guard.contains(&quoted.to_string_lossy().replace('\'', "''")),
            "{guard}"
        );

        // The spelling PostgreSQL reports for a path given with `.`, `..`,
        // and doubled or trailing separators.
        assert_eq!(
            lexically_clean(Path::new("/var/run/./pg//data/../data/")),
            PathBuf::from("/var/run/pg/data")
        );
        assert_eq!(
            lexically_clean(Path::new("../pg/data")),
            PathBuf::from("../pg/data")
        );
        assert_eq!(
            lexically_clean(Path::new("/missing/../../pg")),
            PathBuf::from("/pg")
        );

        // So does a dollar quote: the block's delimiter is one the path lacks.
        let dollars = Execution {
            preset: "postgres".into(),
            port: 1,
            env: EnvMap::new(),
            commands: IndexMap::new(),
            root: data.path().into(),
            data_dir: data.path().join("$mise0$").join("$mise1$"),
            jetstream: false,
        };
        let guard = postgres_identity_guard(&dollars, &owned("pg")).unwrap();
        assert!(guard.starts_with("DO $mise2$ "), "{guard}");
        assert!(guard.ends_with(" $mise2$"), "{guard}");

        let unknown = Execution {
            data_dir: PathBuf::new(),
            ..execution
        };
        assert!(postgres_identity_guard(&unknown, &owned("pg")).is_err());
    }

    #[tokio::test]
    async fn a_provider_directory_without_metadata_keeps_the_record() {
        std::fs::create_dir_all(directory("prune-test-no-metadata")).unwrap();
        let error = drop_owned(&owned("prune-test-no-metadata"), || true)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("no execution metadata"), "{error}");
    }

    #[tokio::test]
    async fn a_database_is_kept_unless_its_provider_says_it_runs() {
        // A missing data directory proves nothing: it may be on a volume that
        // is not mounted. A free port proves nothing either. Both are kept
        // until the provider's own supervisor answers.
        let data = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        for (name, data_dir) in [
            ("prune-test-stopped", data.path().to_path_buf()),
            ("prune-test-data-missing", data.path().join("unmounted")),
        ] {
            write_execution(name, port, &data_dir);
            let error = drop_owned(&owned(name), || true)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("mise daemons providers start {name}")),
                "{error}"
            );
        }
    }

    #[test]
    fn an_explicit_resource_cannot_take_a_generated_name() {
        let root = tempfile::tempdir().unwrap();
        let generated = resource_name(root.path(), "db");
        let providers = IndexMap::from([("pg".to_string(), provider("pg", toml::Table::new()))]);
        let mut table = toml::toml! { provider = "pg" };
        table.insert("resource".into(), generated.into());
        let error = binding(
            &providers,
            "db",
            table,
            root.path().join("mise.toml"),
            root.path().into(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("reserved"), "{error}");
    }

    #[tokio::test]
    async fn a_recorded_name_is_checked_before_it_reaches_a_path_or_statement() {
        for provider in ["", "../pg", "PG"] {
            assert!(
                drop_owned(&owned(provider), || true).await.is_err(),
                "{provider}"
            );
        }
        let injected = OwnedResource {
            provider: "pg".into(),
            resource: "x\"; DROP DATABASE postgres; --".into(),
        };
        assert!(drop_owned(&injected, || true).await.is_err());
    }
}
