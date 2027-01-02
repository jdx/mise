use std::fmt;
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};

use indexmap::{IndexMap, IndexSet};
use jdx_err::{Context, Result, bail, err};

use crate::host::Config;
pub use mise_config::remote::DEFAULT_INSTALL_MISE_PATH;
pub use mise_config::remote::{InstallMiseTomlConfig, RemoteHostTomlConfig, RemoteTomlConfig};
use mise_ui::multi_progress_report::{MultiProgressReport, TerminalLoan, lend_terminal};
use mise_util::http::HTTP;

/// The running mise's version. Not `env!("CARGO_PKG_VERSION")`: that is this crate's version.
static MISE_VERSION: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| mise_util::deprecation::version().to_string());

const RELEASE_BASE_URL: &str = "https://github.com/jdx/mise/releases/download";

#[derive(Clone, Debug)]
pub struct RemoteHost {
    pub name: String,
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<PathBuf>,
    /// Passed to OpenSSH with `-F`, in place of the user's and the system's config
    pub ssh_config: Option<PathBuf>,
    pub source: PathBuf,
    /// `None` leaves environment selection to the host; `Some(vec![])` selects none.
    pub mise_env: Option<Vec<String>>,
    pub copy_links: bool,
    pub copy_link: Vec<PathBuf>,
    pub exclude: Vec<String>,
    pub ssh_options: Vec<String>,
    pub tags: IndexSet<String>,
    /// Values the host's bootstrap templates read as `bootstrap.host.vars`.
    pub vars: IndexMap<String, serde_json::Value>,
    /// Remote path the provisioned executable is installed to, keeping mise on
    /// the host after the staging directory is removed.
    pub install_mise: Option<String>,
    pub mise_bin: Option<PathBuf>,
    pub remote_mise: Option<String>,
    pub bootstrap_command: Option<String>,
    /// This host's own health check for a rolling apply
    pub health_check: Option<mise_config::remote::RemoteHealthCheckTomlConfig>,
}

#[derive(Clone, Debug, Default)]
pub struct RemoteOverrides {
    /// Git onboarding does not use the inventory's archive source.
    pub from_git: bool,
    pub source: Option<PathBuf>,
    pub mise_env: Option<Vec<String>>,
    pub copy_links: bool,
    pub copy_link: Vec<PathBuf>,
    pub port: Option<u16>,
    pub identity_file: Option<PathBuf>,
    /// Passed to OpenSSH with `-F`, in place of the user's and the system's config
    pub ssh_config: Option<PathBuf>,
    pub exclude: Vec<String>,
    pub ssh_options: Vec<String>,
    pub install_mise: Option<String>,
    pub no_install_mise: bool,
    pub mise_bin: Option<PathBuf>,
    pub remote_mise: Option<String>,
    pub bootstrap_command: Option<String>,
}

pub fn staged_project_id() -> Option<String> {
    crate::merge_records::sent_project()
}

pub const CONF_D_PACKAGE: &str = "__MISE_CONF_D_PACKAGE";

pub const CONF_D_PROJECT: &str = "__MISE_CONF_D_PROJECT";

/// Only identifiers for the current project's selected and installed folders are needed.
/// Repository URLs and credentials never have to come back from the host.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct FolderState {
    pub platforms: Vec<String>,
    pub envs: Vec<String>,
    pub selected: std::collections::BTreeSet<String>,
    pub installed: std::collections::BTreeSet<String>,
}

/// Prepared by the controller once the target reports its platform.
#[async_trait::async_trait]
pub trait FolderSource: Send + Sync + std::fmt::Debug {
    async fn archive(&self, state: FolderState) -> Result<tempfile::NamedTempFile>;
}

#[derive(Clone, Debug, Default)]
pub struct RemoteRunOptions {
    /// One archive of selected conf.d trees per inventory host.
    pub conf_d: IndexMap<String, std::sync::Arc<dyn FolderSource>>,
    pub relay: Option<mise_util::github_relay::Scope>,
    pub dry_run: bool,
    pub yes: bool,
    pub update: bool,
    pub prompt_secrets: bool,
    pub force_dotfiles: bool,
    pub force_restart: bool,
    pub skip: Vec<String>,
    pub only: Vec<String>,
    pub keep_staging: bool,
    pub connect_timeout: u16,
    /// Secrets resolved on this machine and handed to each host's bootstrap.
    pub forwarded_secrets: crate::secrets::ForwardedSecrets,
    /// The account a host starts with (`--initial-user`), which creates the
    /// inventory user before the run; see [`super::remote_first_run`].
    pub initial_user: Option<String>,
}

#[derive(Default)]
pub struct RemoteArtifactResolver {
    directory: Option<tempfile::TempDir>,
    manifest: Option<ReleaseManifest>,
    artifacts: IndexMap<String, PathBuf>,
    official_local_verified: bool,
}

#[derive(Clone, Debug)]
struct ReleaseManifest {
    checksums: std::collections::HashMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RemotePlatform {
    os: String,
    arch: String,
    libc: Option<LibcFlavor>,
}

pub fn hosts_from_config(
    config: &Config,
    layered_excludes: &[String],
) -> Result<IndexMap<String, RemoteHost>> {
    let mut hosts = IndexMap::new();
    for cf in config.config_files().values() {
        let Some(bootstrap) = cf.bootstrap_config() else {
            continue;
        };
        let remote = bootstrap.remote;
        let base = cf.get_path().parent().unwrap_or_else(|| Path::new("."));
        let default_source = resolve_local_path(base, remote.source.as_deref())?;
        let default_ssh_config = resolve_local_path(base, remote.ssh_config.as_deref())?;
        let default_mise_env = remote.mise_env;
        let default_install_mise = remote.install_mise.and_then(InstallMiseTomlConfig::path);
        let default_copy_links = remote.copy_links.unwrap_or(false);
        let default_copy_link = remote.copy_link;
        let default_vars = remote.vars;
        for (name, host) in remote.hosts {
            if hosts.contains_key(&name) {
                continue;
            }
            let source = match host.source.as_deref() {
                Some(source) => resolve_local_path(base, Some(source))?
                    .expect("a provided source resolves to a path"),
                None => default_source.clone().unwrap_or(std::env::current_dir()?),
            };
            let identity_file = resolve_local_path(base, host.identity_file.as_deref())?;
            let ssh_config = resolve_local_path(base, host.ssh_config.as_deref())?
                .or_else(|| default_ssh_config.clone());
            let mise_bin = resolve_local_path(base, host.mise_bin.as_deref())?;
            let mut exclude = default_excludes();
            exclude.extend_from_slice(layered_excludes);
            exclude.extend(host.exclude);
            let mut copy_link = default_copy_link.clone();
            copy_link.extend(host.copy_link);
            let mut vars = default_vars.clone();
            vars.extend(host.vars);
            let vars = vars
                .into_iter()
                .map(|(name, value)| (name, toml_to_json(value)))
                .collect();
            let host = RemoteHost {
                name: name.clone(),
                host: host.host,
                user: host.user,
                port: host.port,
                identity_file,
                ssh_config,
                source,
                mise_env: host.mise_env.or_else(|| default_mise_env.clone()),
                copy_links: host.copy_links.unwrap_or(default_copy_links),
                copy_link: dedupe_paths(copy_link),
                exclude: dedupe(exclude),
                ssh_options: dedupe(host.ssh_options),
                tags: host.tags.into_iter().collect(),
                vars,
                install_mise: match host.install_mise {
                    Some(install_mise) => install_mise.path(),
                    None => default_install_mise.clone(),
                },
                mise_bin,
                remote_mise: host.remote_mise,
                bootstrap_command: host.bootstrap_command,
                health_check: host.health_check,
            };
            hosts.insert(name, host);
        }
    }
    Ok(hosts)
}

/// A TOML value as templates see it. Going through serde would turn a
/// datetime into toml's private wrapper table, so it becomes its text instead.
fn toml_to_json(value: toml::Value) -> serde_json::Value {
    match value {
        toml::Value::String(s) => s.into(),
        toml::Value::Integer(i) => i.into(),
        toml::Value::Float(f) => f.into(),
        toml::Value::Boolean(b) => b.into(),
        toml::Value::Datetime(d) => d.to_string().into(),
        toml::Value::Array(values) => values.into_iter().map(toml_to_json).collect(),
        toml::Value::Table(table) => table
            .into_iter()
            .map(|(key, value)| (key, toml_to_json(value)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
    }
}

pub fn excludes_from_config(config: &Config) -> Vec<String> {
    config
        .config_files()
        .values()
        .filter_map(|cf| cf.bootstrap_config())
        .flat_map(|bootstrap| bootstrap.remote.exclude)
        .collect()
}

/// The SSH config of a destination that no inventory entry describes: the most
/// local `[bootstrap.remote] ssh_config`.
pub fn ssh_config_from_config(config: &Config) -> Result<Option<PathBuf>> {
    for cf in config.config_files().values() {
        if let Some(ssh_config) = cf
            .bootstrap_config()
            .and_then(|bootstrap| bootstrap.remote.ssh_config)
        {
            let base = cf.get_path().parent().unwrap_or_else(|| Path::new("."));
            return resolve_local_path(base, Some(&ssh_config));
        }
    }
    Ok(None)
}

pub fn ad_hoc_host(
    destination: &str,
    source: PathBuf,
    config_excludes: &[String],
) -> Result<RemoteHost> {
    let (user, host) = destination
        .rsplit_once('@')
        .map(|(user, host)| (Some(user.to_string()), host.to_string()))
        .unwrap_or((None, destination.to_string()));
    let target = RemoteHost {
        name: destination.to_string(),
        host,
        user,
        port: None,
        identity_file: None,
        ssh_config: None,
        source,
        mise_env: None,
        copy_links: false,
        copy_link: vec![],
        exclude: dedupe(
            default_excludes()
                .into_iter()
                .chain(config_excludes.iter().cloned())
                .collect(),
        ),
        ssh_options: vec![],
        tags: IndexSet::new(),
        vars: IndexMap::new(),
        install_mise: None,
        mise_bin: None,
        remote_mise: None,
        bootstrap_command: None,
        health_check: None,
    };
    target.validate()?;
    Ok(target)
}

impl RemoteHost {
    pub fn apply_overrides(&mut self, overrides: &RemoteOverrides) -> Result<()> {
        if let Some(source) = &overrides.source {
            self.source = absolutize(source)?;
        }
        if let Some(mise_env) = &overrides.mise_env {
            self.mise_env = Some(mise_env.clone());
        }
        if overrides.copy_links {
            self.copy_links = true;
        }
        self.copy_link.extend(overrides.copy_link.clone());
        self.copy_link = dedupe_paths(std::mem::take(&mut self.copy_link));
        if let Some(port) = overrides.port {
            self.port = Some(port);
        }
        if let Some(identity_file) = &overrides.identity_file {
            self.identity_file = Some(absolutize(&mise_util::file::replace_path(identity_file))?);
        }
        if let Some(ssh_config) = &overrides.ssh_config {
            self.ssh_config = Some(absolutize(&mise_util::file::replace_path(ssh_config))?);
        }
        self.exclude.extend(overrides.exclude.clone());
        self.exclude = dedupe(std::mem::take(&mut self.exclude));
        self.ssh_options.extend(overrides.ssh_options.clone());
        self.ssh_options = dedupe(std::mem::take(&mut self.ssh_options));
        if overrides.mise_bin.is_some()
            || overrides.remote_mise.is_some()
            || overrides.bootstrap_command.is_some()
        {
            self.mise_bin = overrides
                .mise_bin
                .as_ref()
                .map(|binary| absolutize(&mise_util::file::replace_path(binary)))
                .transpose()?;
            self.remote_mise.clone_from(&overrides.remote_mise);
            self.bootstrap_command
                .clone_from(&overrides.bootstrap_command);
            // A command-line strategy that provides its own mise replaces a
            // configured install rather than conflicting with it.
            if overrides.remote_mise.is_some() || overrides.bootstrap_command.is_some() {
                self.install_mise = None;
            }
        }
        if let Some(install_mise) = &overrides.install_mise {
            // Both of these provide their own mise, so an explicit install
            // replaces them the same way a command-line strategy would.
            self.remote_mise = None;
            self.bootstrap_command = None;
            self.install_mise = Some(install_mise.clone());
        } else if overrides.no_install_mise {
            self.install_mise = None;
        }
        self.validate_with_source(!overrides.from_git)
    }

    /// The inventory entry sent to the host in [`crate::host_context::ENV_VAR`].
    fn host_context(&self) -> Result<String> {
        let entry = crate::host_context::HostEntry {
            name: self.name.clone(),
            host: self.host.clone(),
            user: self.user.clone(),
            port: self.port,
            tags: self.tags.iter().cloned().collect(),
            vars: self.vars.clone(),
        };
        Ok(serde_json::to_string(&entry)?)
    }

    pub(crate) fn destination(&self) -> String {
        match &self.user {
            Some(user) => format!("{user}@{}", self.host),
            None => self.host.clone(),
        }
    }

    pub(crate) fn validate_ssh_config(&self) -> Result<()> {
        let Some(ssh_config) = &self.ssh_config else {
            return Ok(());
        };
        // not `is_file`: `/dev/null` is how OpenSSH is told to read no config
        if !ssh_config.exists() || ssh_config.is_dir() {
            bail!("SSH config file does not exist: {}", ssh_config.display());
        }
        // the `ssh` arguments are strings, so ssh would be given another name
        if ssh_config.to_str().is_none() {
            bail!(
                "SSH config file path is not valid UTF-8: {}",
                ssh_config.display()
            );
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        self.validate_with_source(true)
    }

    pub(crate) fn validate_with_source(&self, archive: bool) -> Result<()> {
        validate_ssh_atom("host", &self.host)?;
        if let Some(user) = &self.user {
            validate_ssh_atom("user", user)?;
        }
        if self.port == Some(0) {
            bail!("remote host '{}' port must be greater than zero", self.name);
        }
        if archive && !self.source.is_dir() {
            bail!(
                "remote host '{}' source is not a directory: {}",
                self.name,
                self.source.display()
            );
        }
        if archive && !self.copy_links {
            for link in &self.copy_link {
                validate_copy_link(&self.source, link).wrap_err_with(|| {
                    format!("remote host '{}' has invalid copy_link", self.name)
                })?;
            }
        }
        if let Some(identity) = &self.identity_file
            && !identity.is_file()
        {
            bail!(
                "remote host '{}' identity file does not exist: {}",
                self.name,
                identity.display()
            );
        }
        self.validate_ssh_config()
            .wrap_err_with(|| format!("remote host '{}' has an invalid ssh_config", self.name))?;
        if let Some(binary) = &self.mise_bin
            && !binary.is_file()
        {
            bail!(
                "remote host '{}' mise binary does not exist: {}",
                self.name,
                binary.display()
            );
        }
        let provisioning_strategies = [
            self.mise_bin.is_some(),
            self.remote_mise.is_some(),
            self.bootstrap_command.is_some(),
        ]
        .into_iter()
        .filter(|configured| *configured)
        .count();
        if provisioning_strategies > 1 {
            bail!(
                "remote host '{}' must set at most one of mise_bin, remote_mise, or bootstrap_command",
                self.name
            );
        }
        if let Some(install_mise) = &self.install_mise {
            if self.remote_mise.is_some() || self.bootstrap_command.is_some() {
                bail!(
                    "remote host '{}' cannot combine install_mise with remote_mise or bootstrap_command, which already provide mise on the host",
                    self.name
                );
            }
            validate_install_mise_path(install_mise).wrap_err_with(|| {
                format!("remote host '{}' has an invalid install_mise", self.name)
            })?;
        }
        for option in &self.ssh_options {
            validate_value("SSH option", option)?;
        }
        for exclude in &self.exclude {
            validate_value("archive exclude", exclude)?;
        }
        for env in self.mise_env.iter().flatten() {
            validate_value("mise environment", env)?;
            if env.contains(',') {
                bail!("remote mise environment cannot contain a comma: {env}");
            }
        }
        if let Some(remote_mise) = &self.remote_mise {
            validate_remote_executable(remote_mise)?;
        }
        if self
            .bootstrap_command
            .as_ref()
            .is_some_and(|command| command.contains('\0'))
        {
            bail!("remote host '{}' bootstrap command contains NUL", self.name);
        }
        Ok(())
    }
}

/// What one host's run gets besides the shared options, when several hosts run.
#[derive(Debug, Default)]
pub struct HostRun {
    /// Prefix every output line with this, and run without a terminal on the
    /// host: other hosts' output may be on the same screen.
    pub prefix: Option<String>,
    /// The checked sudo password, to answer the host's sudo with
    pub sudo_password: Option<super::remote_sudo::Password>,
    /// Never let SSH prompt (OpenSSH `BatchMode`), even with someone at the
    /// terminal: other hosts' connections may be prompting at the same time
    pub batch_mode: bool,
}

/// Run `mise bootstrap` on `host`. Returns how many resources the run set out
/// to change, when the host's mise records it (see
/// [`super::remote_fleet::last_applied_changes`]).
pub async fn run(
    host: &RemoteHost,
    options: &RemoteRunOptions,
    artifacts: &tokio::sync::Mutex<RemoteArtifactResolver>,
    repository: Option<&super::remote_repository::Source>,
    fleet: HostRun,
) -> Result<Option<u64>> {
    use super::remote_first_run::{FirstRun, hand_over, revoke};
    let grant = match &options.initial_user {
        Some(initial_user) => match hand_over(
            host,
            initial_user,
            options,
            artifacts,
            fleet.prefix.as_deref(),
            fleet.batch_mode,
        )
        .await?
        {
            FirstRun::NotNeeded => None,
            // the inventory user does not exist yet, so there is nothing more
            // a dry run can inspect
            FirstRun::Previewed => return Ok(None),
            FirstRun::HandedOver { grant } => grant,
        },
        None => None,
    };
    let batch_mode = fleet.batch_mode;
    let result = run_inner(host, options, artifacts, repository, fleet, grant.is_some()).await;
    let Some(grant) = grant else {
        return result;
    };
    if options.dry_run {
        // only a grant an earlier run left gets here in a dry run
        miseprintln!("Would then remove {}", super::first_run_grant::PATH);
        return result;
    }
    // also after a failed run: the grant is for this run only
    match revoke(host, options.connect_timeout, batch_mode, &grant).await {
        Ok(()) => result,
        Err(error) if result.is_ok() => Err(error),
        Err(error) => {
            warn!("{error:#}");
            result
        }
    }
}

/// Check one host for `mise bootstrap remote status`: open an SSH session,
/// read the host's mise version and last-applied record, upload the source,
/// and take a plan with the staged mise that never asks for a password.
/// Nothing on the host changes outside the staging directory, which is
/// removed afterwards. Failures are part of the report, except an interrupt.
pub async fn status(
    host: &RemoteHost,
    connect_timeout: u16,
    timeout: std::time::Duration,
    artifacts: &tokio::sync::Mutex<RemoteArtifactResolver>,
) -> Result<super::remote_status::HostStatus> {
    use super::remote_status::{Drift, HostStatus};
    let mut report = HostStatus {
        name: host.name.clone(),
        destination: host.destination(),
        local_mise_version: MISE_VERSION.clone(),
        ..Default::default()
    };
    if let Err(error) = host.validate_ssh_config() {
        report.error = Some(format!("{error:#}"));
        return Ok(report);
    }
    let (Some(ssh), Some(tar)) = (
        mise_util::file::which_spawnable("ssh"),
        mise_util::file::which_spawnable("tar"),
    ) else {
        bail!("`mise bootstrap remote status` needs ssh and tar on PATH");
    };
    let control_directory = if cfg!(unix) {
        Some(
            tempfile::Builder::new()
                .prefix("mise-ssh-")
                .tempdir_in("/tmp")?,
        )
    } else {
        None
    };
    let session = SshSession {
        ssh,
        host,
        relay: false,
        connect_timeout,
        control_path: control_directory
            .as_ref()
            .map(|directory| directory.path().join("control")),
        quiet: true,
        prefix: None,
        batch_mode: false,
    };
    let mut staging = None;
    // a remote command that stalls without output would hold the check
    // forever; dropping it on the deadline kills its ssh
    let result = interruptible(async {
        tokio::time::timeout(timeout, async {
            let path = session
                .output_async(&["sh", "-c", staging_creation_script()])
                .await?
                .trim()
                .to_string();
            validate_staging_path(&path)?;
            staging = Some(path.clone());
            report.reachable = true;
            report.mise_version = installed_mise_version(&session).await;
            let project = format!("{path}/project");
            session
                .status_async(&["mkdir", "-p", &project], false)
                .await?;
            upload_source(&session, &tar, &project).await?;
            let provisioned = provision_mise(&session, &path, &project, true, artifacts).await?;
            let mise = provisioned.path.clone();
            // a configured `remote_mise` is the host's own mise, wherever it
            // lives, and is what the checks below run
            if report.mise_version.is_none() && host.remote_mise.is_some() {
                report.mise_version = mise_version_at(&session, &mise).await;
            }
            report.last_applied = match session
                .output_async(&[
                    &mise,
                    "--no-config",
                    "bootstrap",
                    "status",
                    "--last-applied",
                    "--json",
                ])
                .await
                .and_then(|output| Ok(serde_json::from_str(output.trim())?))
            {
                Ok(record) => record,
                Err(error) => {
                    debug!("no last-applied record from {}: {error:#}", host.name);
                    report.last_applied_error = Some(format!("{error:#}"));
                    None
                }
            };
            let mut argv = bootstrap_env(&session, host, &path, &project, true, &[])?;
            argv.extend(provisioned.durable_env());
            argv.extend([
                mise,
                "--cd".to_string(),
                project,
                "bootstrap".to_string(),
                "plan".to_string(),
                "--json".to_string(),
                "--unprivileged".to_string(),
            ]);
            let argv = argv.iter().map(String::as_str).collect::<Vec<_>>();
            report.drift = Some(
                match session
                    .output_limited_async(&argv, SshSession::PLAN_OUTPUT_LIMIT)
                    .await
                    .and_then(|output| Drift::from_plan_json(&output))
                {
                    Ok(drift) => drift,
                    Err(error) => Drift::failed(format!("{error:#}")),
                },
            );
            Ok(())
        })
        .await
        .unwrap_or_else(|_| bail!("timed out after {}s", timeout.as_secs()))
    })
    .await;
    let checked = result.is_ok();
    let result = finish_session(&session, staging.as_deref(), false, result).await;
    if let Err(error) = result {
        let interrupted = matches!(
            mise_util::exit::requested_exit_code(&error),
            Some(129 | 130 | 143)
        );
        if checked && !interrupted {
            // the check finished; finish_session already warned that the
            // staging directory was left behind, which is not drift
            return Ok(report);
        }
        // only an interrupt ends the whole check; SSH's own 255 is this host's failure
        if interrupted {
            return Err(error);
        }
        report.error = Some(match mise_util::exit::requested_exit_code(&error) {
            Some(255) if !report.reachable => "ssh connection failed".to_string(),
            Some(code) => format!("remote command failed with exit code {code}"),
            None => format!("{error:#}"),
        });
    }
    Ok(report)
}

/// Read a compact snapshot from the installed binary without provisioning a
/// project, forwarding credentials or prompting for input.
pub async fn live_status(host: &RemoteHost) -> Result<String> {
    host.validate_ssh_config()?;
    let session = SshSession {
        ssh: mise_util::file::which_spawnable("ssh").ok_or_else(|| err!("ssh not found"))?,
        host,
        relay: false,
        connect_timeout: 5,
        control_path: None,
        quiet: true,
        prefix: None,
        batch_mode: true,
    };
    // Resolve and execute in one login shell. A second connection would
    // spend another connect timeout on every poll, especially for ~/ paths.
    let lookup = if let Some(path) = host.remote_mise.as_deref().or(host.install_mise.as_deref()) {
        validate_remote_executable(path)?;
        if let Some(suffix) = path.strip_prefix("~/") {
            format!(r#"mise_path="$HOME"/{}"#, shell_quote(suffix))
        } else if path.starts_with('/') {
            format!("mise_path={}", shell_quote(path))
        } else if path.contains('/') {
            bail!("a relative remote_mise needs a staged project");
        } else {
            format!("mise_path=$(command -v {} 2>/dev/null)", shell_quote(path))
        }
    } else {
        remote_mise_find_script().to_string()
    };
    let script = format!(
        r#"{lookup}
case "$mise_path" in /*) ;; *) exit 127 ;; esac
exec "$mise_path" --no-config bootstrap status --live --json"#
    );
    session
        .output_limited_async(&["sh", "-lc", &script], 16384)
        .await
}

/// The version of the mise the host keeps: at its `install_mise` path, or
/// else the first one its login shell finds.
async fn installed_mise_version(session: &SshSession<'_>) -> Option<String> {
    let mut candidates = vec![];
    if let Some(install_mise) = &session.host.install_mise
        && let Ok(path) = resolve_remote_install_path(session, install_mise).await
    {
        candidates.push(path);
    }
    if let Ok(path) = resolve_remote_mise(session).await {
        candidates.push(path);
    }
    for candidate in candidates {
        if let Some(version) = mise_version_at(session, &candidate).await {
            return Some(version);
        }
    }
    None
}

async fn mise_version_at(session: &SshSession<'_>, mise: &str) -> Option<String> {
    let output = session.output_async(&[mise, "--version"]).await.ok()?;
    super::remote_status::parse_mise_version(&output)
}

/// Observe cancellation inside resource ownership, so cleanup can still be awaited.
pub async fn interruptible<T>(
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    #[cfg(unix)]
    {
        mise_util::github_relay::unix::lifecycle(operation).await
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            result = operation => result,
            _ = tokio::signal::ctrl_c() => Err(mise_util::exit::request(130)),
        }
    }
}

async fn run_inner(
    host: &RemoteHost,
    options: &RemoteRunOptions,
    artifacts: &tokio::sync::Mutex<RemoteArtifactResolver>,
    repository: Option<&super::remote_repository::Source>,
    fleet: HostRun,
    first_run_grant: bool,
) -> Result<Option<u64>> {
    let ssh = mise_util::file::which_spawnable("ssh")
        .ok_or_else(|| err!("required command 'ssh' not found"))?;
    let tar = mise_util::file::which_spawnable("tar")
        .ok_or_else(|| err!("required command 'tar' not found"))?;
    let control_directory = if cfg!(unix) {
        Some(
            tempfile::Builder::new()
                .prefix("mise-ssh-")
                .tempdir_in("/tmp")?,
        )
    } else {
        None
    };
    let session = SshSession {
        ssh,
        host,
        relay: options.relay.is_some(),
        connect_timeout: options.connect_timeout,
        control_path: control_directory
            .as_ref()
            .map(|directory| directory.path().join("control")),
        quiet: false,
        prefix: fleet.prefix,
        batch_mode: fleet.batch_mode,
    };
    info!("bootstrap remote {} ({})", host.name, host.destination());
    let mut staging = None;
    // outlives the run, so a Mac stays awake until its staging is removed too
    let mut awake = None;
    let result = interruptible(async {
        let created = create_staging(&session).await?;
        staging = Some(created.path);
        awake = created.awake;
        run_staged(
            &session,
            &tar,
            staging.as_deref().unwrap(),
            options,
            artifacts,
            repository,
            StagedAccess {
                sudo_password: fleet.sudo_password,
                first_run_grant,
            },
        )
        .await
    })
    .await;
    let result = finish_session(&session, staging.as_deref(), options.keep_staging, result).await;
    drop(awake);
    result
}

// Cleanup deliberately lives outside the interruptible future. Two bounded
// attempts handle transient failures without blocking a Tokio worker in Drop.
pub(crate) async fn finish_session<T>(
    session: &SshSession<'_>,
    staging: Option<&str>,
    retain: bool,
    mut result: Result<T>,
) -> Result<T> {
    if let Some(path) = staging {
        if retain {
            warn!("remote staging retained on {}: {path}", session.host.name);
        } else {
            let mut cleanup = Err(err!("remote cleanup not attempted"));
            for _ in 0..2 {
                cleanup = session.cleanup(path).await;
                if cleanup.is_ok() {
                    break;
                }
            }
            if let Err(error) = cleanup {
                warn!(
                    "failed to clean remote staging on {}: {path}: {error:#}",
                    session.host.name
                );
                if result.is_ok() {
                    result = Err(error);
                }
            }
        }
    }
    session.close().await;
    result
}

/// Whether a directory exists on the target (a dry run wrote nothing, so the
/// configuration directory the helper reported may not be there).
async fn remote_directory_exists(session: &SshSession<'_>, path: &str) -> Result<bool> {
    let output = session
        .output_async(&[
            "sh",
            "-c",
            &format!("test -d {} && echo yes || echo no", shell_quote(path)),
        ])
        .await?;
    Ok(output.trim() == "yes")
}

/// Creates the staging directory with `mktemp -d`, so it is mode 0700 and
/// owned by the SSH user. It stays private on purpose: it sits in the target's
/// shared `/tmp` and holds the staged project, the bundle, the relay socket, a
/// setup preview that can hold decrypted configuration, and whatever hooks and
/// tasks write there. A command that a hook or task runs as another account
/// cannot use it as its working directory (on macOS, `getcwd` needs read access
/// to the directory itself, not only search access to its parents), which
/// `docs/bootstrap/remote.md` documents with the workaround.
pub(crate) fn staging_creation_script() -> &'static str {
    r#"set -eu
staging=$(mktemp -d /tmp/mise-bootstrap.XXXXXXXXXX)
case "$staging" in
  /tmp/mise-bootstrap.?*)
    case "$staging" in
      *[[:space:]]*) ;;
      *) printf '%s\n' "$staging"; exit 0 ;;
    esac
    ;;
esac
case "$staging" in /tmp/mise-bootstrap.?*) rmdir "$staging" 2>/dev/null || true ;; esac
printf 'mktemp returned an unsafe staging path: %s\n' "$staging" >&2
exit 1"#
}

/// A new staging directory on a host.
pub(crate) struct Staging {
    pub(crate) path: String,
    /// Keeps a macOS host awake until it is dropped
    pub(crate) awake: Option<KeepAwake>,
}

/// Create the staging directory of a run that applies to the host, or previews
/// that, and keep the host awake from then on if it is a Mac. The host names
/// its OS in the same command, so no other host is asked anything more.
pub(crate) async fn create_staging(session: &SshSession<'_>) -> Result<Staging> {
    let script = format!(
        "set -eu\nuname -s 2>/dev/null || echo\n{}",
        staging_creation_script()
    );
    let output = session.output_async(&["sh", "-c", &script]).await?;
    let (macos, path) = parse_staging(&output);
    let path = path.to_string();
    validate_staging_path(&path)?;
    let awake = macos.then(|| session.keep_awake()).flatten();
    Ok(Staging { path, awake })
}

/// Whether the host is a Mac, and its staging directory: the last two lines of
/// the output, after whatever the login shell's startup files print.
fn parse_staging(output: &str) -> (bool, &str) {
    let mut lines = output.trim().lines().rev().map(str::trim);
    let path = lines.next().unwrap_or_default();
    (lines.next() == Some("Darwin"), path)
}

/// Holds off idle sleep (`-i`, and `-s` on AC power) while its input keeps
/// sending lines. sshd ends the input when the session does. A connection that
/// broke without the host noticing sends nothing more, which ends it as well.
/// Bash is named by its path because macOS always has it and `read -t` is not
/// in POSIX.
const KEEP_AWAKE_ARGV: &[&str] = &[
    "caffeinate",
    "-i",
    "-s",
    "/bin/bash",
    "-c",
    "while IFS= read -r -t 120 _; do :; done",
];

/// Time between the lines [`KEEP_AWAKE_ARGV`] waits for, well below its limit.
const KEEP_AWAKE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// A session that keeps a Mac awake. Dropping it ends the session.
pub(crate) struct KeepAwake(tokio::task::JoinHandle<()>);

impl Drop for KeepAwake {
    fn drop(&mut self) {
        // drops the task's `ssh`, which is killed, and with it the input of
        // the command on the host
        self.0.abort();
    }
}

/// How the bootstrap on the host gets root.
struct StagedAccess {
    /// The checked sudo password, to answer the host's sudo with
    sudo_password: Option<super::remote_sudo::Password>,
    /// The run uses the temporary sudo grant of `--initial-user`
    first_run_grant: bool,
}

pub(crate) async fn stage_folders(
    session: &SshSession<'_>,
    folders: &dyn FolderSource,
    staging: &str,
    project: &str,
    mise: &str,
    argv: &mut Vec<String>,
) -> Result<()> {
    let imports = format!("{staging}/imports");
    let mut probe = argv.to_vec();
    probe.extend([
        mise.into(),
        "--cd".into(),
        project.into(),
        "ssh".into(),
        "--conf-d-state".into(),
    ]);
    let args = probe.iter().map(String::as_str).collect::<Vec<_>>();
    let state = session
        .output_async(&args)
        .await
        .wrap_err("the remote mise needs Git conf.d support")?;
    let archive = folders.archive(serde_json::from_str(&state)?).await?;
    session.output_async(&["mkdir", &imports]).await?;
    session
        .status_with_stdin_async(&["tar", "-xzf", "-", "-C", &imports], archive.reopen()?)
        .await?;
    argv.push(format!("{CONF_D_PACKAGE}={imports}"));
    Ok(())
}

async fn run_staged(
    session: &SshSession<'_>,
    tar: &Path,
    staging: &str,
    options: &RemoteRunOptions,
    artifacts: &tokio::sync::Mutex<RemoteArtifactResolver>,
    repository: Option<&super::remote_repository::Source>,
    access: StagedAccess,
) -> Result<Option<u64>> {
    let StagedAccess {
        sudo_password,
        first_run_grant,
    } = access;
    let project = format!("{staging}/project");
    let preview_setup = options.dry_run
        && match repository {
            Some(repository) => {
                super::remote_repository::history_branch(&repository.bundle, &repository.revision)?
                    .is_some()
            }
            None => false,
        };
    let preview_directory = format!("{staging}/preview");
    session.output_async(&["mkdir", "-p", &project]).await?;
    // read on both sides of the archive, so the record names the commit the
    // host was sent: one that changed while it was archived is unknown
    let local_source = repository
        .is_none()
        .then(|| super::last_applied::Source::local(&session.host.source));
    if repository.is_none() {
        upload_source(session, tar, &project).await?;
    }
    let local_source = local_source.map(|before| {
        let after = super::last_applied::Source::local(&session.host.source);
        before.unless_changed(&after)
    });
    let folders = options.conf_d.get(&session.host.name);
    let provisioned =
        provision_mise(session, staging, &project, options.dry_run, artifacts).await?;
    let mise = provisioned.path.clone();
    #[cfg(unix)]
    let relay = match &options.relay {
        Some(scope) => Some(start_relay(session, staging, scope.clone()).await?),
        None => None,
    };
    // before the repository is installed, which can already need sudo
    #[cfg(unix)]
    let sudo = match sudo_password {
        Some(password) => Some(start_sudo_answers(session, staging, &mise, password).await?),
        None => None,
    };
    #[cfg(not(unix))]
    if sudo_password.is_some() {
        bail!("answering sudo on remote hosts requires Linux or macOS");
    }
    let project = if let Some(repository) = repository {
        let bundle = format!("{staging}/repository.bundle");
        info!("{}: uploading the setup repository", session.host.name);
        session
            .status_with_stdin_async(
                &["sh", "-c", &format!("cat > {}", shell_quote(&bundle))],
                File::open(&repository.bundle)?,
            )
            .await?;
        let mut install = vec![
            mise.as_str(),
            "ssh",
            "--repository-bundle",
            bundle.as_str(),
            "--repository-origin",
            &repository.origin,
            "--repository-revision",
            &repository.revision,
        ];
        if options.update {
            install.push("--repository-update");
        }
        if repository.requested_branch {
            install.push("--repository-require-branch");
        }
        if options.yes {
            install.push("--repository-yes");
        }
        // the whole operation previews: the helper inspects the target and the
        // repository and says what it would write, before the bootstrap preview
        if options.dry_run {
            install.push("--repository-dry-run");
        }
        if preview_setup {
            install.extend(["--repository-preview-directory", &preview_directory]);
        }
        // The helper uses the target's XDG/global-config environment. Only its
        // absolute result, never the staging directory, becomes trusted config.
        let path = session
            .output_async(&[&mise, "ssh", "--global-config-directory"])
            .await?
            .trim()
            .to_string();
        if !path.starts_with('/') || path.contains(['\n', '\r']) {
            bail!("invalid remote global configuration path");
        }
        // installing the repository can already need sudo
        #[cfg(unix)]
        let install = match &sudo {
            Some((_, env)) => ["env"]
                .into_iter()
                .chain(env.iter().map(String::as_str))
                .chain(install)
                .collect(),
            None => install,
        };
        session.status_async(&install, true).await?;
        if options.dry_run && !preview_setup && !remote_directory_exists(session, &path).await? {
            // nothing was written, so there is no configuration to preview the
            // bootstrap against yet
            miseprintln!(
                "Would then run `mise bootstrap --dry-run` in {path} on {} once the configuration exists there",
                session.host.name
            );
            if options.relay.is_some() {
                info!(
                    "borrowed GitHub access has ended; future private updates require remote credentials or another relay-enabled session"
                );
            }
            return Ok(None);
        }
        if preview_setup {
            preview_directory
        } else {
            path
        }
    } else {
        project
    };
    #[cfg(unix)]
    let sudo_env = sudo
        .as_ref()
        .map(|(_, env)| env.as_slice())
        .unwrap_or_default();
    #[cfg(not(unix))]
    let sudo_env: &[String] = &[];
    let mut argv = bootstrap_env(
        session,
        session.host,
        staging,
        &project,
        repository.is_none() || preview_setup,
        sudo_env,
    )?;
    argv.extend(provisioned.durable_env());
    // A host that has the terminal draws its own progress there, around its own
    // prompts. Records sent here would leave it without a display, while the
    // one here is off. A supervisor (`MISE_CLX`) still takes them.
    #[cfg(unix)]
    let host_draws = session.has_terminal() && mise_ui::terminal_host::enabled();
    #[cfg(unix)]
    let progress = if !options.dry_run && !host_draws {
        start_progress(session, staging).await
    } else {
        None
    };
    #[cfg(unix)]
    if progress.is_some() {
        argv.push(format!("__MISE_CLX_SSH={staging}/progress.sock"));
    }
    if first_run_grant {
        // the grant is this run's own, removed after it: the host's bootstrap
        // must not take it for one an earlier run left behind
        argv.push(format!("{}=1", super::first_run_grant::IN_USE_ENV));
    }
    let source = match repository {
        Some(repository) => super::last_applied::Source {
            commit: Some(repository.revision.clone()),
            dirty: None,
            controller: Some(super::last_applied::controller()),
        },
        None => local_source.unwrap_or_default(),
    };
    // a separate leading `env`, so the command the host runs keeps its shape:
    // `env SOURCE=... env -u MISE_ENV ... MISE_ENV=... mise --cd ...`
    let assignments = source.env_assignments();
    if !assignments.is_empty() {
        argv.splice(0..0, std::iter::once("env".to_string()).chain(assignments));
    }
    if preview_setup {
        argv.push(format!("MISE_CONFIG_DIR={project}"));
        if folders.is_none() {
            argv.push(format!("MISE_GLOBAL_CONFIG_FILE={project}/config.toml"));
        }
    }
    if let Some(folders) = folders {
        stage_folders(
            session,
            folders.as_ref(),
            staging,
            &project,
            &mise,
            &mut argv,
        )
        .await?;
    }
    #[cfg(unix)]
    if relay.is_some() {
        argv.extend([
            mise.clone(),
            "ssh".into(),
            "--relay-session".into(),
            format!("{staging}/github.sock"),
            "--".into(),
        ]);
    }
    argv.extend([
        mise.clone(),
        "--cd".to_string(),
        project,
        "bootstrap".to_string(),
    ]);
    if options.dry_run {
        argv.push("--dry-run".to_string());
    }
    if options.yes {
        argv.push("--yes".to_string());
    }
    if options.update {
        argv.push("--update".to_string());
    }
    if options.prompt_secrets {
        argv.push("--prompt-secrets".to_string());
    }
    if options.force_dotfiles {
        argv.push("--force-dotfiles".to_string());
    }
    if options.force_restart {
        argv.push("--force-restart".to_string());
    }
    for part in &options.skip {
        argv.extend(["--skip".to_string(), part.clone()]);
    }
    for part in &options.only {
        argv.extend(["--only".to_string(), part.clone()]);
    }
    // A dry run changes nothing, so it needs no secret: its plan shows what a
    // secret would decide as not inspected.
    if !options.dry_run && !options.forwarded_secrets.is_empty() {
        // A mise from before forwarding would print a forwarded value where a
        // hook shows it. It refuses the flag that names them, so ask it first:
        // no value is resolved or sent unless the host's mise takes the flag.
        let probe_name = options.forwarded_secrets.envs().next().unwrap_or_default();
        session
            .output_async(&[&mise, "bootstrap", "--forwarded-env", probe_name, "-h"])
            .await
            .map_err(|err| {
                // only a refusal of the flag means an older mise; a dropped
                // connection or a broken install keeps its own error
                if format!("{err:#}").contains("--forwarded-env") {
                    jdx_err::err!(
                        "the mise on remote host '{}' ({mise}) is too old to receive forwarded secrets; update it, or set remote_mise, mise_bin, or bootstrap_command to a newer one",
                        session.host.name
                    )
                } else {
                    err.wrap_err(format!(
                        "could not check that the mise on remote host '{}' ({mise}) can receive forwarded secrets",
                        session.host.name
                    ))
                }
            })?;
        let values = options
            .forwarded_secrets
            .resolve(&session.host.name)
            .await?;
        for (name, _) in &values {
            argv.extend(["--forwarded-env".to_string(), name.clone()]);
        }
        let file = format!("{staging}/secrets.env");
        upload_secrets(session, &file, &values).await?;
        // The file is read and removed before mise starts, so only the
        // bootstrap's environment holds the values; the command line holds
        // the file's path alone.
        let mut wrapped = vec![
            "sh".to_string(),
            "-c".to_string(),
            FORWARDED_SECRETS_SCRIPT.to_string(),
            "sh".to_string(),
            file,
        ];
        wrapped.append(&mut argv);
        argv = wrapped;
    }
    let argv = argv.iter().map(String::as_str).collect::<Vec<_>>();
    // a record from an earlier run must not be counted as this one's
    let before = if options.dry_run {
        None
    } else {
        Some(last_applied(session, &mise).await)
    };
    info!("{}: running mise bootstrap", session.host.name);
    let started = std::time::Instant::now();
    let command = session.status_async(&argv, true);
    // A single interactive SSH session owns the terminal, including any
    // prompts and progress bars. Only write updates between plain log lines.
    let result =
        if !options.dry_run && (session.prefix.is_some() || !console::user_attended_stderr()) {
            with_elapsed_updates(command, std::time::Duration::from_secs(60), || {
                info!(
                    "{}: still running mise bootstrap ({})",
                    session.host.name,
                    super::remote_fleet::format_duration(started.elapsed())
                );
            })
            .await
        } else {
            command.await
        };
    #[cfg(unix)]
    if let Some(progress) = progress {
        progress.drain().await;
    }
    if result.is_ok() && !options.dry_run {
        info!(
            "{}: mise bootstrap finished in {}",
            session.host.name,
            super::remote_fleet::format_duration(started.elapsed())
        );
    }
    if options.relay.is_some() {
        info!(
            "borrowed GitHub access has ended; future private updates require remote credentials or another relay-enabled session"
        );
    }
    // after the bootstrap, so a [dotfiles] PATH line it just applied counts
    hint_when_installed_mise_is_off_login_path(session, &provisioned).await;
    result?;
    Ok(match before {
        Some(before) => super::remote_fleet::last_applied_changes(
            before.as_deref(),
            last_applied(session, &mise).await.as_deref(),
        ),
        None => None,
    })
}

async fn with_elapsed_updates<T>(
    command: impl Future<Output = T>,
    interval: std::time::Duration,
    mut update: impl FnMut(),
) -> T {
    tokio::pin!(command);
    loop {
        tokio::select! {
            biased;
            result = &mut command => return result,
            _ = tokio::time::sleep(interval) => update(),
        }
    }
}

/// The host's last-applied record as JSON (`null` when it has none yet), or
/// `None` when its mise cannot say (an older mise has no `--last-applied`) or
/// the query failed.
async fn last_applied(session: &SshSession<'_>, mise: &str) -> Option<String> {
    session
        .output_async(&[
            mise,
            "--no-config",
            "bootstrap",
            "status",
            "--last-applied",
            "--json",
        ])
        .await
        .inspect_err(|error| {
            debug!(
                "no last-applied record from {}: {error:#}",
                session.host.name
            );
        })
        .ok()
}

/// The `env` words that start a bootstrap command in `project` on the host:
/// trust the project, select the host's config environments, and, with
/// `ceiling`, stop config search at the staging directory.
pub(crate) fn bootstrap_env(
    session: &SshSession<'_>,
    context: &RemoteHost,
    staging: &str,
    project: &str,
    ceiling: bool,
    sudo_env: &[String],
) -> Result<Vec<String>> {
    let mut argv = vec!["env".to_string()];
    if session.host.mise_env.is_none() {
        // Clear inherited values, including the aliases mise falls back to, but let the
        // host's own miserc choose. `env` only takes -u before NAME=VALUE words.
        for name in ["MISE_ENV", "MISE_PROFILE", "MISE_ENVIRONMENT"] {
            argv.extend(["-u".to_string(), name.to_string()]);
        }
    }
    argv.push(format!("MISE_TRUSTED_CONFIG_PATHS={project}"));
    if ceiling {
        // the staging directory is new in every run, so what mise records about
        // the project's config files names the project instead
        argv.push(format!(
            "{}={}",
            crate::merge_records::PROJECT_ENV,
            crate::merge_records::project_identity(&session.host.source)
        ));
        argv.push(format!("{CONF_D_PROJECT}={project}"));
    }
    // One `env` word, quoted with the rest of the command, so no value in the
    // inventory entry is ever read by the host's shell.
    argv.push(format!(
        "{}={}",
        crate::host_context::ENV_VAR,
        context.host_context()?
    ));
    argv.extend(sudo_env.iter().cloned());
    if ceiling {
        // The staging directory sits in the target's shared /tmp, so config
        // search stops there: a mise.toml another user left above it is never
        // loaded. A real repository bootstrap runs in the target's own global
        // config directory and keeps the target's own ceiling.
        argv.push(format!("MISE_CEILING_PATHS={staging}"));
    }
    if let Some(mise_env) = &session.host.mise_env {
        // An explicit empty list selects no environments; the empty value masks the aliases.
        argv.push(format!("MISE_ENV={}", mise_env.join(",")));
    }
    Ok(argv)
}

/// Reads the forwarded secrets file named by `$1` into the environment and
/// runs the rest of its arguments. The file is read and removed before any
/// value in it is set, so no value (a `file` or `PATH`, say) can change which
/// file is removed or how, and it needs nothing beyond a POSIX shell, `cat`
/// and `rm`. The variable that holds the text is reserved: no secret can be
/// forwarded in it.
pub(crate) const FORWARDED_SECRETS_SCRIPT: &str = r#"set -eu; __mise_forwarded_secrets=$(cat -- "$1"); rm -f -- "$1"; shift; eval "$__mise_forwarded_secrets"; unset __mise_forwarded_secrets; exec "$@""#;

/// The text of the file [`FORWARDED_SECRETS_SCRIPT`] reads: one
/// `export NAME='value'` line per secret.
pub(crate) fn forwarded_secrets_file(values: &[(String, String)]) -> String {
    crate::sudo::export_lines(values)
}

/// Write `values` to `file` on the host as `export NAME='value'` lines, through
/// SSH's standard input into a file only the SSH user can read.
async fn upload_secrets(
    session: &SshSession<'_>,
    file: &str,
    values: &[(String, String)],
) -> Result<()> {
    let contents = forwarded_secrets_file(values);
    let script = format!(
        "umask 077 && rm -f -- {file} && cat > {file}",
        file = shell_quote(file)
    );
    session
        .status_with_stdin_bytes_async(&["sh", "-c", &script], contents.into_bytes())
        .await
        .wrap_err_with(|| {
            format!(
                "failed to send forwarded bootstrap secrets to {}",
                session.host.name
            )
        })
}

// A refused stream-local forward must never prevent the apply. Both
// endpoints are inside per-run private directories removed with the session.
#[cfg(unix)]
async fn start_progress(
    session: &SshSession<'_>,
    staging: &str,
) -> Option<mise_ui::remote_progress::Receiver> {
    let control = session.control_path.as_ref()?;
    let socket = control.parent()?.join("progress.sock");
    let receiver = mise_ui::remote_progress::Receiver::listen(&socket)?;
    let mut cmd = session.control_command(control);
    cmd.kill_on_drop(true)
        .args(["-O", "forward", "-o", "ExitOnForwardFailure=yes", "-R"])
        .arg(format!("{staging}/progress.sock:{}", socket.display()))
        .arg(session.host.destination())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let status = tokio::time::timeout(std::time::Duration::from_secs(3), cmd.status())
        .await
        .ok()?
        .ok()?;
    status.success().then_some(receiver)
}

#[cfg(unix)]
async fn start_relay(
    session: &SshSession<'_>,
    staging: &str,
    scope: mise_util::github_relay::Scope,
) -> Result<mise_util::github_relay::unix::Relay> {
    let relay = mise_util::github_relay::unix::Relay::start(scope, &session.host.name).await?;
    let control = session
        .control_path
        .as_ref()
        .ok_or_else(|| err!("relay requires an owned SSH control connection"))?;
    let status = session
        .control_command(control)
        .args(["-O", "forward", "-o", "ExitOnForwardFailure=yes", "-R"])
        .arg(format!(
            "{staging}/github.sock:{}",
            relay.socket().display()
        ))
        .arg(session.host.destination())
        .status()
        .await?;
    if !status.success() {
        bail!("GitHub relay socket forwarding failed");
    }
    Ok(relay)
}

/// Set up the host to answer its sudo from `password` for the rest of the
/// run (see [`super::remote_sudo`]): returns the server, which must live as
/// long as the run, and the environment for the bootstrap.
#[cfg(unix)]
async fn start_sudo_answers(
    session: &SshSession<'_>,
    staging: &str,
    mise: &str,
    password: super::remote_sudo::Password,
) -> Result<(super::remote_sudo::PasswordServer, Vec<String>)> {
    use super::remote_sudo;
    let located = session
        .output_async(&["sh", "-c", remote_sudo::LOCATE_SCRIPT])
        .await?;
    let mut lines = located.lines();
    // the password was checked with this host's sudo, so a host where it is
    // not found now fails before anything changes, instead of running on
    // without answers
    let (Some(sudo), path) = (lines.next(), lines.next().unwrap_or_default()) else {
        bail!("sudo was not found on the host's PATH");
    };
    let setup = remote_sudo::remote_setup(staging, mise, sudo, path)?;
    session
        .status_async(&["sh", "-c", &setup.script], false)
        .await?;
    let server = remote_sudo::PasswordServer::start(&session.host.name, password)?;
    let control = session
        .control_path
        .as_ref()
        .ok_or_else(|| err!("answering sudo requires an owned SSH control connection"))?;
    let status = session
        .control_command(control)
        .args(["-O", "forward", "-o", "ExitOnForwardFailure=yes", "-R"])
        .arg(format!("{}:{}", setup.socket, server.socket().display()))
        .arg(session.host.destination())
        .stdout(Stdio::null())
        .status()
        .await?;
    if !status.success() {
        bail!("forwarding the sudo socket to {} failed", session.host.name);
    }
    Ok((server, setup.env))
}

/// Find out what `host`'s sudo needs and get its password up front
/// ([`super::remote_sudo::prepare`]), over a connection of its own.
pub async fn prepare_sudo(
    host: &RemoteHost,
    connect_timeout: u16,
    source: &super::remote_sudo::PasswordSource,
) -> Result<super::remote_sudo::Access> {
    let session = SshSession {
        relay: false,
        ssh: mise_util::file::which_spawnable("ssh")
            .ok_or_else(|| err!("required command 'ssh' not found"))?,
        host,
        connect_timeout,
        control_path: None,
        quiet: false,
        prefix: None,
        batch_mode: false,
    };
    let probe = SshSudoProbe(&session);
    interruptible(super::remote_sudo::prepare(
        &probe,
        &host.name,
        &host.destination(),
        source,
        console::user_attended_stderr(),
    ))
    .await
}

struct SshSudoProbe<'a>(&'a SshSession<'a>);

impl super::remote_sudo::SudoProbe for SshSudoProbe<'_> {
    async fn passwordless(&self) -> Result<bool> {
        let args = self.0.args(
            false,
            &["sh", "-c", super::remote_sudo::PASSWORDLESS_SCRIPT],
        );
        let status = tokio::process::Command::new(&self.0.ssh)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status()
            .await?;
        match status.code() {
            Some(0) => Ok(true),
            Some(255) | None => bail!("could not connect to {}", self.0.host.name),
            Some(_) => Ok(false),
        }
    }

    async fn accepts(&self, password: &str) -> Result<bool> {
        use tokio::io::AsyncWriteExt as _;
        let args = self.0.args(false, super::remote_sudo::CHECK_PASSWORD_ARGV);
        let mut child = tokio::process::Command::new(&self.0.ssh)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        // sudo exits without reading when it is misconfigured; that shows in
        // its status, not here
        let _ = stdin
            .write_all(super::remote_sudo::password_input(password).as_bytes())
            .await;
        drop(stdin);
        let status = child.wait().await?;
        match status.code() {
            Some(0) => Ok(true),
            Some(255) | None => bail!("could not connect to {}", self.0.host.name),
            Some(_) => Ok(false),
        }
    }
}

#[cfg(unix)]
pub async fn ssh(
    host: &RemoteHost,
    scope: mise_util::github_relay::Scope,
    command: &[String],
) -> Result<()> {
    mise_ui::ctrlc::exit_on_ctrl_c(false);
    let directory = tempfile::Builder::new()
        .prefix("mise-ssh-")
        .tempdir_in("/tmp")?;
    let session = SshSession {
        ssh: mise_util::file::which_spawnable("ssh").ok_or_else(|| err!("ssh not found"))?,
        host,
        relay: true,
        connect_timeout: 10,
        control_path: Some(directory.path().join("control")),
        quiet: false,
        prefix: None,
        batch_mode: false,
    };
    let mut staging = None;
    let result = interruptible(async {
        let path = session
            .output_async(&["sh", "-c", staging_creation_script()])
            .await?
            .trim()
            .to_string();
        validate_staging_path(&path)?;
        staging = Some(path);
        let staging = staging.as_deref().unwrap();
        let project = format!("{staging}/project");
        session.output_async(&["mkdir", "-p", &project]).await?;
        let provisioned = provision_mise(
            &session,
            staging,
            &project,
            false,
            &tokio::sync::Mutex::new(RemoteArtifactResolver::default()),
        )
        .await?;
        hint_when_installed_mise_is_off_login_path(&session, &provisioned).await;
        let mise = provisioned.path;
        let _relay = start_relay(&session, staging, scope).await?;
        let mut argv = vec![
            mise,
            "ssh".into(),
            "--relay-session".into(),
            format!("{staging}/github.sock"),
            "--".into(),
        ];
        argv.extend_from_slice(command);
        session
            .status_async(&argv.iter().map(String::as_str).collect::<Vec<_>>(), true)
            .await
    })
    .await;
    let result = finish_session(&session, staging.as_deref(), false, result).await;
    info!(
        "borrowed GitHub access has ended; future private updates require remote credentials or another relay-enabled session"
    );
    result
}

/// Most an archive may hold before `bootstrap remote` stops to ask. A project
/// that needs more passes `--yes`.
const MAX_SOURCE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SOURCE_FILES: u64 = 100_000;

/// Share the source archive's exclusion rules with separately staged trees.
pub fn archive_excludes(patterns: &[String]) -> Result<globset::GlobSet> {
    let mut globs = globset::GlobSetBuilder::new();
    for pattern in patterns {
        // tar wildcards are `*`, `?` and `[..]`; globset also reads braces as
        // alternation, which would skip files tar archives.
        if let Ok(glob) = globset::Glob::new(&literal_braces(pattern)) {
            globs.add(glob);
        }
    }
    Ok(globs.build()?)
}

/// A match on a directory also omits all the files beneath it.
pub fn excluded_path(globs: &globset::GlobSet, path: &Path) -> bool {
    path.ancestors().any(|ancestor| excluded(globs, ancestor))
}

/// Whether `tar --exclude=PATTERN` would skip `relative`. GNU and BSD tar match
/// an exclude against the member name as archived (`./a/b`) and against every
/// trailing run of its components (`a/b`, `b`), and `*` matches `/`.
fn excluded(globs: &globset::GlobSet, relative: &Path) -> bool {
    let parts: Vec<_> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        return false;
    }
    if globs.is_match(format!("./{}", parts.join("/"))) {
        return true;
    }
    (0..parts.len()).any(|start| globs.is_match(parts[start..].join("/")))
}

/// Escape the braces of a tar exclude that sit outside a bracket expression,
/// where they are already literal.
fn literal_braces(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    let mut in_class = false;
    // the first `]` of a class (after an optional `!` or `^`) is a member
    let mut class_start = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                out.push(c);
                if let Some(next) = chars.next() {
                    out.push(next);
                }
                class_start = false;
                continue;
            }
            '[' if !in_class => {
                in_class = true;
                class_start = true;
                out.push(c);
                if matches!(chars.peek(), Some('!' | '^')) {
                    out.extend(chars.next());
                }
                continue;
            }
            ']' if in_class && !class_start => in_class = false,
            '{' if !in_class => {
                out.push_str("[{]");
                continue;
            }
            '}' if !in_class => {
                out.push_str("[}]");
                continue;
            }
            _ => {}
        }
        class_start = false;
        out.push(c);
    }
    out
}

/// Running totals for [`check_source`].
struct SourceTally<'a> {
    bytes: u64,
    files: u64,
    top_level: IndexMap<String, u64>,
    max_bytes: u64,
    max_files: u64,
    globs: &'a globset::GlobSet,
}

impl SourceTally<'_> {
    /// Count what `tar` would archive below `root`, following links when
    /// `follow` is set. `name` is the entry of the source `root` is reported
    /// under, or `None` to name each entry by its own first component.
    fn walk(
        &mut self,
        root: &Path,
        source: &Path,
        name: Option<&str>,
        follow: bool,
    ) -> Result<bool> {
        let base = name.map_or(source, |_| root);
        let archived = |path: &Path| {
            let relative = path.strip_prefix(base).unwrap_or(path);
            match name {
                Some(name) => Path::new(name).join(relative),
                None => relative.to_path_buf(),
            }
        };
        let globs = self.globs;
        let walker = walkdir::WalkDir::new(root)
            .min_depth(1)
            .follow_links(follow)
            .into_iter()
            .filter_entry(|entry| !excluded(globs, &archived(entry.path())));
        for entry in walker {
            let entry = match entry {
                Ok(entry) => entry,
                // walkdir resolves a link before the exclude filter sees it, so
                // an excluded broken link surfaces here; tar skips it
                Err(error)
                    if error
                        .path()
                        .is_some_and(|path| excluded(globs, &archived(path))) =>
                {
                    continue;
                }
                // tar fails on what it cannot read, so the preflight must too
                Err(error) => return Err(error).wrap_err("cannot read the remote source"),
            };
            let metadata = entry
                .metadata()
                .wrap_err_with(|| format!("cannot read {}", entry.path().display()))?;
            if metadata.is_dir() {
                continue;
            }
            let top = match name {
                Some(name) => Some(name.to_string()),
                None => entry
                    .path()
                    .strip_prefix(source)
                    .ok()
                    .and_then(|relative| relative.components().next())
                    .map(|part| part.as_os_str().to_string_lossy().into_owned()),
            };
            if self.count(top, metadata.len(), false) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Count `len` bytes, and a file unless `replaces_link` says the bytes
    /// replace a link the first walk already counted as a file. True once a
    /// limit is passed.
    fn count(&mut self, top: Option<String>, len: u64, replaces_link: bool) -> bool {
        if !replaces_link {
            self.files += 1;
        }
        self.bytes += len;
        if let Some(top) = top {
            *self.top_level.entry(top).or_default() += len;
        }
        self.bytes > self.max_bytes || self.files > self.max_files
    }
}

/// Refuse a source that cannot be a project directory, and one so large the
/// archive would look like a hang. Nothing here reads file contents. It counts
/// what the archive will hold: `copy_links` follows every link and
/// `copy_link` follows the listed ones.
fn check_source(host: &RemoteHost, home: &Path, max_bytes: u64, max_files: u64) -> Result<()> {
    let source = host.source.as_path();
    let canonical = fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
    let home = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    if canonical == home || canonical.parent().is_none() {
        bail!(
            "refusing to send {} to the remote host: it is not a project directory and would include credentials such as ~/.ssh. \
             Run from your project, pass --source <DIR>, or pass --yes to send it anyway",
            canonical.display()
        );
    }
    let globs = archive_excludes(&host.exclude)?;
    let mut tally = SourceTally {
        bytes: 0,
        files: 0,
        top_level: IndexMap::new(),
        max_bytes,
        max_files,
        globs: &globs,
    };
    let mut exceeded = tally.walk(source, source, None, host.copy_links)?;
    if !exceeded && !host.copy_links {
        for link in &host.copy_link {
            // tar skips the link when it, or a directory above it, is excluded
            let mut prefix = PathBuf::new();
            let skipped = link.components().any(|part| {
                prefix.push(part);
                excluded(&globs, &prefix)
            });
            let Ok(target) = fs::canonicalize(source.join(link)) else {
                continue;
            };
            if skipped {
                continue;
            }
            let name = link.to_string_lossy();
            let name = name.trim_start_matches("./");
            exceeded = if target.is_dir() {
                tally.walk(&target, source, Some(name), false)?
            } else {
                let len = fs::metadata(&target).map_or(0, |metadata| metadata.len());
                tally.count(Some(name.to_string()), len, true)
            };
            if exceeded {
                break;
            }
        }
    }
    if exceeded {
        tally.top_level.sort_by(|_, a, _, b| b.cmp(a));
        let largest = tally
            .top_level
            .iter()
            .take(5)
            .map(|(name, size)| format!("  {name} ({})", bytesize::ByteSize(*size)))
            .collect::<Vec<_>>()
            .join("\n");
        bail!(
            "{} holds more than {} or {} files to send to the remote host, which is too large to be a project. \
             Largest entries so far:\n{largest}\n\
             Run from your project, pass --source <DIR>, add `exclude` entries (or --exclude) for what should not be sent, or pass --yes to send it all",
            source.display(),
            bytesize::ByteSize(max_bytes),
            max_files,
        );
    }
    Ok(())
}

impl RemoteHost {
    /// Reject a source `bootstrap remote` should not archive. Callers run this
    /// for every selected host before the first connection, so one bad source
    /// cannot leave other hosts half bootstrapped.
    pub fn check_source(&self) -> Result<()> {
        check_source(
            self,
            &mise_util::dirs::HOME,
            MAX_SOURCE_BYTES,
            MAX_SOURCE_FILES,
        )
    }
}

pub(crate) async fn upload_source(
    session: &SshSession<'_>,
    tar: &Path,
    project: &str,
) -> Result<()> {
    if session.quiet {
        debug!(
            "{}: uploading {}",
            session.host.name,
            session.host.source.display()
        );
    } else {
        info!(
            "{}: uploading {}",
            session.host.name,
            session.host.source.display()
        );
    }
    let temporary = tempfile::tempdir()?;
    let archive = temporary.path().join("source.tar.gz");
    let archive_source = if session.host.copy_links || session.host.copy_link.is_empty() {
        session.host.source.clone()
    } else {
        let source = temporary.path().join("source");
        fs::create_dir(&source)?;
        mise_util::file::copy_dir_all_preserve_symlinks(&session.host.source, &source)?;
        for link in &session.host.copy_link {
            materialize_link(&session.host.source, &source, link)?;
        }
        source
    };
    let status = archive_command(tar, session.host, &archive_source, &archive)
        .status()
        .await?;
    if !status.success() {
        bail!("failed to archive remote source with {status}");
    }
    session
        .status_with_stdin_async(&["tar", "-xzf", "-", "-C", project], File::open(archive)?)
        .await
}

/// The local `tar` command that packs the contents of `source` into `archive`
/// for a host, leaving out its `exclude` patterns and, with `copy_links`,
/// following links.
fn archive_command(
    tar: &Path,
    host: &RemoteHost,
    source: &Path,
    archive: &Path,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(tar);
    command.kill_on_drop(true);
    command.args(["-czf"]);
    command.arg(archive);
    if cfg!(target_os = "macos") {
        // macOS tar records each file's extended attributes twice: as pax
        // headers, which GNU tar on the host warns about once per file, and
        // as an AppleDouble `._<name>` member, which a Linux host unpacks as
        // a file and a Mac host turns back into attributes, quarantine
        // included. `--no-xattrs` drops the headers and COPYFILE_DISABLE the
        // members. `--no-mac-metadata` would also drop the members, but GNU
        // tar rejects it and may be the `tar` on PATH. Other platforms get
        // neither: GNU and BusyBox tar store no attributes unless asked, and
        // BusyBox tar rejects the flag.
        command.env("COPYFILE_DISABLE", "1");
        command.arg("--no-xattrs");
    }
    if host.copy_links {
        command.arg("-h");
    }
    for exclude in &host.exclude {
        command.arg(format!("--exclude={exclude}"));
    }
    command.args(["-C"]).arg(source).arg(".");
    command
}

fn validate_copy_link(source: &Path, link: &Path) -> Result<()> {
    validate_copy_link_path(source, link)?;
    let path = source.join(link);
    fs::metadata(&path)
        .wrap_err_with(|| format!("copy_link target does not exist: {}", link.display()))?;
    Ok(())
}

fn validate_copy_link_path(source: &Path, link: &Path) -> Result<()> {
    if link.as_os_str().is_empty()
        || link.is_absolute()
        || link.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        bail!(
            "copy_link must be a relative path within the source: {}",
            link.display()
        );
    }
    let mut parent = source.to_path_buf();
    for component in link.parent().unwrap_or_else(|| Path::new("")).components() {
        if let Component::Normal(component) = component {
            parent.push(component);
            let metadata = fs::symlink_metadata(&parent).wrap_err_with(|| {
                format!("copy_link parent does not exist: {}", parent.display())
            })?;
            if metadata.file_type().is_symlink() {
                bail!(
                    "copy_link cannot be nested below a symbolic link: {}",
                    link.display()
                );
            }
        }
    }
    let path = source.join(link);
    let metadata = fs::symlink_metadata(&path)
        .wrap_err_with(|| format!("copy_link does not exist: {}", link.display()))?;
    if !metadata.file_type().is_symlink() {
        bail!("copy_link is not a symbolic link: {}", link.display());
    }
    Ok(())
}

fn materialize_link(source: &Path, staged_source: &Path, link: &Path) -> Result<()> {
    validate_copy_link_path(staged_source, link)
        .wrap_err_with(|| format!("staged copy_link is unsafe: {}", link.display()))?;
    let source_link = source.join(link);
    let staged_link = staged_source.join(link);
    let target = fs::canonicalize(&source_link)
        .wrap_err_with(|| format!("failed to resolve copy_link {}", link.display()))?;
    let parent = staged_link
        .parent()
        .expect("a validated copy_link has a staged parent");
    let original_permissions = make_directory_writable(parent)?;
    let result = (|| {
        mise_util::file::remove_file(&staged_link)?;
        if target.is_dir() {
            fs::create_dir(&staged_link)?;
            mise_util::file::copy_dir_all_preserve_symlinks(&target, &staged_link)?;
        } else {
            mise_util::file::copy(&target, &staged_link)?;
        }
        Ok(())
    })();
    if let Some(permissions) = original_permissions {
        fs::set_permissions(parent, permissions).wrap_err_with(|| {
            format!(
                "failed to restore staged directory permissions: {}",
                parent.display()
            )
        })?;
    }
    result
}

fn make_directory_writable(path: &Path) -> Result<Option<fs::Permissions>> {
    let original = fs::metadata(path)?.permissions();
    #[cfg(unix)]
    let made_writable = {
        use std::os::unix::fs::PermissionsExt;
        if original.mode() & 0o200 != 0 {
            return Ok(None);
        }
        let mut writable = original.clone();
        writable.set_mode(original.mode() | 0o200);
        fs::set_permissions(path, writable)
    };
    #[cfg(windows)]
    let made_writable = {
        if !original.readonly() {
            return Ok(None);
        }
        clear_readonly_attribute(path)
    };
    made_writable.wrap_err_with(|| {
        format!(
            "failed to make staged directory writable: {}",
            path.display()
        )
    })?;
    Ok(Some(original))
}

/// Clear only the read-only attribute, which is what `Permissions::set_readonly(false)`
/// does on Windows, without the call that would make a file world-writable on Unix.
#[cfg(windows)]
fn clear_readonly_attribute(path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_READONLY, GetFileAttributesW, INVALID_FILE_ATTRIBUTES, SetFileAttributesW,
    };
    // The canonical form is `\\?\`-prefixed, which lifts MAX_PATH for these calls
    // the way std's own file calls lift it; a staged tree can nest that deep.
    let path = fs::canonicalize(path)?;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attributes == INVALID_FILE_ATTRIBUTES
        || unsafe { SetFileAttributesW(wide.as_ptr(), attributes & !FILE_ATTRIBUTE_READONLY) } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) async fn provision_mise(
    session: &SshSession<'_>,
    staging: &str,
    project: &str,
    dry_run: bool,
    artifacts: &tokio::sync::Mutex<RemoteArtifactResolver>,
) -> Result<ProvisionedMise> {
    if let Some(remote_mise) = &session.host.remote_mise {
        let remote_mise = resolve_configured_remote_mise(session, remote_mise, project)
            .await
            .wrap_err_with(|| {
                format!(
                    "remote host '{}' has an invalid remote_mise value",
                    session.host.name
                )
            })?;
        report_remote_mise_version(session, &remote_mise).await?;
        return Ok(ProvisionedMise::existing(remote_mise));
    }
    if let Some(command) = &session.host.bootstrap_command {
        if dry_run {
            let mise = resolve_remote_mise(session).await.wrap_err_with(|| {
                format!(
                    "remote host '{}' has no existing mise executable; --dry-run does not execute bootstrap_command, so install mise first or set remote_mise or mise_bin",
                    session.host.name
                )
            })?;
            report_remote_mise_version(session, &mise).await?;
            return Ok(ProvisionedMise::existing(mise));
        }
        let before = discover_remote_mise_candidates(session).await?;
        let before_identities = remote_mise_candidate_identities(session, &before).await;
        let candidates_file = format!("{staging}/mise-candidates");
        let lookup = remote_mise_candidate_union_script();
        let script = format!(
            "set -e\n{command}\n{lookup} > {}",
            shell_quote(&candidates_file),
        );
        session.status_async(&["sh", "-lc", &script], true).await?;
        let candidates = session.output_async(&["cat", &candidates_file]).await?;
        let candidates = parse_remote_mise_candidates(&candidates)?;
        let after_identities = remote_mise_candidate_identities(session, &candidates).await;
        let mise =
            select_bootstrapped_mise(&before, &before_identities, &candidates, &after_identities)?;
        report_remote_mise_version(session, &mise).await?;
        return Ok(ProvisionedMise::existing(mise));
    }
    let binary = if let Some(binary) = &session.host.mise_bin {
        binary.clone()
    } else {
        let platform = detect_remote_platform(session).await?;
        let local_os = normalize_os(std::env::consts::OS);
        let local_arch = normalize_arch(std::env::consts::ARCH);
        let local = std::env::current_exe()?;
        let local_incompatibility = if platform.os != local_os || platform.arch != local_arch {
            Some(format!(
                "local mise is {local_os}/{local_arch}, while the remote target is {}",
                platform.description()
            ))
        } else {
            validate_default_binary_compatibility(session, &local, &platform.os)
                .await
                .err()
                .map(|error| format!("{error:#}"))
        };
        if local_incompatibility.is_none() {
            local
        } else {
            // one download serves every host of the platform, so hosts
            // running at the same time wait for the first
            artifacts
                .lock()
                .await
                .resolve(&platform, &local)
                .await
                .wrap_err_with(|| {
                    format!(
                        "local mise could not run on remote host '{}' ({}) because {}; official mise {} artifact fallback also failed",
                        session.host.name,
                        platform.description(),
                        local_incompatibility.expect("incompatibility was identified"),
                        MISE_VERSION.as_str(),
                    )
                })?
        }
    };
    let (remote, installed, durable) = match &session.host.install_mise {
        // A dry run stays inside the staging directory it already cleans up.
        Some(install_mise) if dry_run => {
            let target = resolve_remote_install_path(session, install_mise).await?;
            let expected = mise_util::hash::file_hash_sha256(&binary, None)?;
            if installed_mise_matches(session, &expected, &target).await? {
                if !session.quiet {
                    info!(
                        "{}: mise is already installed at {target}",
                        session.host.name
                    );
                }
                (target, None, None)
            } else {
                if !session.quiet {
                    info!("{}: would install mise to {target}", session.host.name);
                }
                // the staged mise runs the plan, but services are compared
                // with the definitions the installed one would write
                let staged = stage_mise(session, &binary, staging).await?;
                (staged, None, Some(target))
            }
        }
        Some(install_mise) => {
            let target = resolve_remote_install_path(session, install_mise).await?;
            let wrote = install_remote_mise(session, &binary, &target).await?;
            (target, Some(wrote), None)
        }
        None => (stage_mise(session, &binary, staging).await?, None, None),
    };
    report_remote_mise_version(session, &remote).await.wrap_err_with(|| {
        format!(
            "provisioned mise cannot run on remote host '{}'; set mise_bin, remote_mise, or bootstrap_command",
            session.host.name
        )
    })?;
    Ok(ProvisionedMise {
        path: remote,
        installed,
        durable,
    })
}

/// The mise a remote run uses, and whether it came from `install_mise`.
pub(crate) struct ProvisionedMise {
    pub(crate) path: String,
    /// `Some(true)` when this run wrote the `install_mise` executable,
    /// `Some(false)` when an identical one was already there.
    installed: Option<bool>,
    /// The `install_mise` path when a dry run staged a different mise in its
    /// place: the executable service definitions name.
    durable: Option<String>,
}

impl ProvisionedMise {
    /// The env assignment that tells the host's mise where its durable
    /// executable is, for a dry run or a check that runs a staged one.
    fn durable_env(&self) -> Option<String> {
        self.durable
            .as_ref()
            .map(|path| format!("{}={path}", super::user_services::DURABLE_MISE_ENV))
    }
}

impl ProvisionedMise {
    fn existing(path: String) -> Self {
        Self {
            path,
            installed: None,
            durable: None,
        }
    }
}

/// Runs `mise version` on the host, printing the answer as the run's progress
/// line instead of letting the command write it unlabeled.
async fn report_remote_mise_version(session: &SshSession<'_>, mise: &str) -> Result<()> {
    let output = session.output_async(&[mise, "version"]).await?;
    let version = output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    info!("{}: using mise {version}", session.host.name);
    Ok(())
}

async fn stage_mise(session: &SshSession<'_>, binary: &Path, staging: &str) -> Result<String> {
    info!("{}: staging mise", session.host.name);
    let remote = format!("{staging}/mise");
    session.upload_executable(binary, &remote).await?;
    Ok(remote)
}

async fn resolve_remote_install_path(session: &SshSession<'_>, path: &str) -> Result<String> {
    let Some(suffix) = path.strip_prefix("~/") else {
        return Ok(path.to_string());
    };
    let output = session
        .output_async(&["sh", "-lc", "printf '%s\\n' \"$HOME\""])
        .await?;
    let home = validated_absolute_remote_path_output(&output, "remote login home")?;
    let target = format!("{}/{suffix}", home.trim_end_matches('/'));
    validate_install_mise_path(&target)?;
    Ok(target)
}

/// Installs the provisioned executable at a persistent remote path so the host
/// keeps a usable mise once the staging directory is removed.
/// Returns whether it wrote the executable; an identical one is left in place.
async fn install_remote_mise(
    session: &SshSession<'_>,
    binary: &Path,
    target: &str,
) -> Result<bool> {
    let expected = mise_util::hash::file_hash_sha256(binary, None)?;
    if installed_mise_matches(session, &expected, target).await? {
        info!(
            "{}: mise is already installed at {target}",
            session.host.name
        );
        return Ok(false);
    }
    info!("{}: installing mise to {target}", session.host.name);
    let file = File::open(binary)
        .wrap_err_with(|| format!("failed to open mise binary {}", binary.display()))?;
    session
        .status_with_stdin_async(&["sh", "-c", &install_mise_script(target)], file)
        .await?;
    // An install path can be writable by more than the SSH account, so confirm
    // the executable about to run is the one that was just written.
    match remote_executable_sha256(session, target).await? {
        Some(installed) if installed != expected => bail!(
            "{target} on '{}' changed after it was installed; another writer owns that path",
            session.host.name
        ),
        Some(_) => {}
        None => warn!(
            "cannot verify the mise installed at {target} on {}; the host returned no SHA-256 digest",
            session.host.name
        ),
    }
    info!("{}: installed mise to {target}", session.host.name);
    Ok(true)
}

/// Whether `target` on the host already holds an executable with the SHA-256
/// digest `expected`, the check that lets a run, and its dry run, skip the
/// upload.
async fn installed_mise_matches(
    session: &SshSession<'_>,
    expected: &str,
    target: &str,
) -> Result<bool> {
    Ok(remote_executable_sha256(session, target)
        .await?
        .is_some_and(|installed| installed == expected))
}

/// Writes beside the target and renames, so a replaced executable is never
/// truncated in place and a busy binary cannot fail with ETXTBSY. The write
/// goes into a `mktemp -d` directory rather than a named sibling file: that
/// directory is private to the SSH account, so nobody else can swap the path
/// out from under `cat` in a shared writable install directory. A directory at
/// the target is refused before the rename, and again after it in case one
/// appears in between — `mv` would otherwise move the executable inside it and
/// report success.
fn install_mise_script(target: &str) -> String {
    format!(
        r#"set -eu
target={}
directory={}
mkdir -p "$directory"
if [ -d "$target" ]; then
  printf 'mise install path is a directory: %s\n' "$target" >&2
  exit 1
fi
staging=$(mktemp -d "$directory/.mise-install.XXXXXXXXXX")
trap 'rm -rf -- "$staging"' EXIT
temporary="$staging/mise"
cat > "$temporary"
chmod 755 "$temporary"
mv -f "$temporary" "$target"
if [ ! -f "$target" ]; then
  rm -f "$target/mise"
  printf 'mise install path is not a regular file: %s\n' "$target" >&2
  exit 1
fi"#,
        shell_quote(target),
        shell_quote(remote_parent_directory(target)),
    )
}

fn remote_parent_directory(target: &str) -> &str {
    match target.rsplit_once('/') {
        Some(("", _)) | None => "/",
        Some((directory, _)) => directory,
    }
}

/// `None` when the path is missing, is not executable, or the host cannot
/// compute SHA-256, which only costs an upload that would otherwise have been
/// skipped. A matching file without the execute bit cannot run, so it is
/// reported as absent and replaced.
async fn remote_executable_sha256(
    session: &SshSession<'_>,
    target: &str,
) -> Result<Option<String>> {
    let script = format!(
        r#"target={}
if [ ! -f "$target" ] || [ ! -x "$target" ]; then
  exit 0
fi
if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$target" | cut -d' ' -f1
elif command -v shasum >/dev/null 2>&1; then
  shasum -a 256 "$target" | cut -d' ' -f1
fi"#,
        shell_quote(target)
    );
    let digest = session
        .output_async(&["sh", "-c", &script])
        .await?
        .trim()
        .to_string();
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(None);
    }
    Ok(Some(digest.to_ascii_lowercase()))
}

/// An installed executable is only reachable by name when its directory is on
/// the login PATH. The check reads PATH from the account's own login shell, as
/// a new terminal or `ssh host mise` would see it, after the bootstrap has
/// applied any `[dotfiles]` line that adds the directory. mise warns on the run
/// that writes the executable, with the `[dotfiles]` entry that fixes it, and
/// stays quiet on later runs that leave it unchanged.
async fn hint_when_installed_mise_is_off_login_path(
    session: &SshSession<'_>,
    provisioned: &ProvisionedMise,
) {
    let Some(installed) = provisioned.installed else {
        return;
    };
    let directory = remote_parent_directory(&provisioned.path);
    let login = match session
        .output_async(&["sh", "-c", login_shell_path_script()])
        .await
    {
        Ok(output) => parse_login_shell_path(&output),
        Err(error) => {
            debug!(
                "failed to read the login PATH on {}: {error:#}",
                session.host.name
            );
            return;
        }
    };
    let Some(login) = login else {
        debug!("{} did not report its login PATH", session.host.name);
        return;
    };
    if login.contains(directory) {
        return;
    }
    let message = format!(
        "{} is not on {}'s login PATH, so `mise` by name does not find it there",
        provisioned.path, session.host.name
    );
    if installed {
        warn!("{message}; {}", login_path_hint(&login, directory));
    } else {
        debug!("{message}");
    }
}

/// Prints the login shell's name, home and PATH on marked lines, so output a
/// startup file prints cannot be mistaken for them. `printf "%s" "$PATH"`
/// joins PATH with `:` in fish too. HOME and PATH come first, so a shell that
/// stops on an optional variable still reports them. Unknown shells fall back to `sh`.
fn login_shell_path_script() -> &'static str {
    r#"shell=${SHELL:-/bin/sh}
case "${shell##*/}" in
  sh | bash | zsh | dash | ksh | fish) ;;
  *) shell=/bin/sh ;;
esac
printf 'mise-login-shell:%s\n' "${shell##*/}"
# bash reads only the first of these that exists, so name that one
for file in .bash_profile .bash_login .profile; do
  if [ -f "$HOME/$file" ]; then
    printf 'mise-login-bash-file:%s\n' "$file"
    break
  fi
done
# a startup file may `set -u`, so read the optional variables unset-safe;
# fish has no `${NAME:-}`, but an unset variable is empty there
case "${shell##*/}" in
  fish) optional='"$ZDOTDIR"' xdg='"$XDG_CONFIG_HOME"' ;;
  *) optional='"${ZDOTDIR:-}"' xdg='"${XDG_CONFIG_HOME:-}"' ;;
esac
"$shell" -l -c "printf 'mise-login-home:%s\\n' \"\$HOME\"; printf 'mise-login-path:%s\\n' \"\$PATH\"; printf 'mise-login-zdotdir:%s\\n' $optional; printf 'mise-login-xdg-config:%s\\n' $xdg" </dev/null"#
}

#[derive(Debug, PartialEq, Eq)]
struct LoginShellPath {
    shell: String,
    /// The startup file a bash login shell reads, relative to the home directory.
    bash_file: Option<String>,
    /// Where zsh reads its startup files when that is not the home directory.
    zdotdir: Option<String>,
    /// fish's config directory parent when it is not `~/.config`.
    xdg_config_home: Option<String>,
    home: Option<String>,
    path: String,
}

impl LoginShellPath {
    fn contains(&self, directory: &str) -> bool {
        let directory = directory.trim_end_matches('/');
        self.path
            .split(':')
            .any(|entry| !entry.is_empty() && entry.trim_end_matches('/') == directory)
    }
}

fn parse_login_shell_path(output: &str) -> Option<LoginShellPath> {
    let marked = |marker: &str| {
        output
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(marker))
            .map(str::to_string)
    };
    Some(LoginShellPath {
        shell: marked("mise-login-shell:")?,
        bash_file: marked("mise-login-bash-file:"),
        zdotdir: marked("mise-login-zdotdir:").filter(|dir| !dir.is_empty()),
        xdg_config_home: marked("mise-login-xdg-config:").filter(|dir| !dir.is_empty()),
        home: marked("mise-login-home:").filter(|home| home.starts_with('/') && home.len() > 1),
        path: marked("mise-login-path:")?,
    })
}

/// The `[dotfiles]` line entry, in the startup file the login shell reads,
/// that puts `directory` on PATH. A directory under the home directory is
/// written relative to `$HOME`, so the entry also works for other accounts.
fn login_path_hint(login: &LoginShellPath, directory: &str) -> String {
    let generic = format!("add {directory} to PATH in the login shell's startup file");
    // The line goes inside a TOML literal string and a double-quoted shell
    // word, where a `$` the path already holds would expand.
    if directory.contains(['\'', '"', '`', '\\', '$']) {
        return generic;
    }
    let home = login.home.as_deref().map(|home| home.trim_end_matches('/'));
    // a startup directory the hint cannot name with `~/` gets the plain advice
    let moved = |dir: Option<&str>, default: &str| {
        dir.is_some_and(|dir| {
            Some(dir.trim_end_matches('/').to_string())
                != home.map(|home| format!("{home}{default}"))
        })
    };
    match login.shell.as_str() {
        "zsh" if moved(login.zdotdir.as_deref(), "") => return generic,
        "fish" if moved(login.xdg_config_home.as_deref(), "/.config") => return generic,
        _ => {}
    }
    let in_home = login.home.as_deref().and_then(|home| {
        let rest = directory.strip_prefix(home.trim_end_matches('/'))?;
        rest.starts_with('/').then(|| format!("$HOME{rest}"))
    });
    let shown = in_home.as_deref().unwrap_or(directory);
    let (file, line, position) = match login.shell.as_str() {
        // ~/.zshenv runs before ~/.zprofile and ~/.zshrc, where
        // [bootstrap.mise_shell_activate] calls mise by name
        "zsh" => ("~/.zshenv", format!(r#"export PATH="{shown}:$PATH""#), ""),
        "bash" => (
            match login.bash_file.as_deref() {
                Some(".bash_login") => "~/.bash_login",
                Some(".profile") => "~/.profile",
                _ => "~/.bash_profile",
            },
            format!(r#"export PATH="{shown}:$PATH""#),
            r#", position = "prepend""#,
        ),
        "fish" => (
            "~/.config/fish/config.fish",
            format!(r#"fish_add_path --path "{shown}""#),
            r#", position = "prepend""#,
        ),
        _ => (
            "~/.profile",
            format!(r#"export PATH="{shown}:$PATH""#),
            r#", position = "prepend""#,
        ),
    };
    format!(
        "{generic}, for example with this entry in the bootstrap config:\n[dotfiles]\n\"{file}/mise-path\" = {{ line = '{line}'{position} }}"
    )
}

async fn resolve_remote_mise(session: &SshSession<'_>) -> Result<String> {
    let script = remote_mise_output_script();
    let mise = session.output_async(&["sh", "-lc", &script]).await?;
    validated_remote_command_output(&mise)
}

async fn resolve_configured_remote_mise(
    session: &SshSession<'_>,
    command: &str,
    project: &str,
) -> Result<String> {
    validate_remote_executable(command)?;
    if !command.contains('/') {
        return resolve_login_path_executable(session, command).await;
    }
    let remote_home = if command.starts_with("~/") {
        let output = session
            .output_async(&["sh", "-lc", "printf '%s\\n' \"$HOME\""])
            .await?;
        Some(validated_absolute_remote_path_output(
            &output,
            "remote login home",
        )?)
    } else {
        None
    };
    resolve_remote_mise_path(command, project, remote_home.as_deref())
}

async fn resolve_login_path_executable(session: &SshSession<'_>, command: &str) -> Result<String> {
    let script = format!(
        r#"command_path=$(command -v {} 2>/dev/null || true)
case "$command_path" in
  /*) printf '%s\n' "$command_path" ;;
  *) printf 'executable not found on remote login PATH: %s\n' {} >&2; exit 127 ;;
esac"#,
        shell_quote(command),
        shell_quote(command),
    );
    let output = session.output_async(&["sh", "-lc", &script]).await?;
    validated_absolute_remote_path_output(&output, "remote login executable")
}

fn resolve_remote_mise_path(
    command: &str,
    project: &str,
    remote_home: Option<&str>,
) -> Result<String> {
    if command.starts_with('/') {
        return Ok(command.to_string());
    }
    if let Some(suffix) = command.strip_prefix("~/") {
        if suffix.is_empty() {
            bail!("remote mise path does not name an executable: {command:?}");
        }
        let home = remote_home.ok_or_else(|| err!("remote login home was not resolved"))?;
        return Ok(format!("{}/{suffix}", home.trim_end_matches('/')));
    }

    let mut components = Vec::new();
    for component in command.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if components.pop().is_none() {
                    bail!("relative remote mise path escapes the staged project: {command:?}");
                }
            }
            component => components.push(component),
        }
    }
    if components.is_empty() {
        bail!("relative remote mise path does not name an executable: {command:?}");
    }
    Ok(format!("{project}/{}", components.join("/")))
}

fn remote_mise_find_script() -> &'static str {
    r#"mise_path=$(command -v mise 2>/dev/null || true)
case "$mise_path" in /*) ;; *) mise_path= ;; esac
if [ -z "$mise_path" ]; then
  for candidate in "$HOME/.local/bin/mise" "$HOME/.local/share/mise/bin/mise" "$HOME/.cargo/bin/mise" /usr/local/bin/mise /opt/homebrew/bin/mise; do
    if [ -x "$candidate" ]; then
      mise_path=$candidate
      break
    fi
  done
fi"#
}

fn remote_mise_output_script() -> String {
    format!(
        "{}\nif [ -z \"$mise_path\" ]; then\n  echo \"mise executable not found after bootstrap_command\" >&2\n  exit 127\nfi\nprintf '%s\\n' \"$mise_path\"",
        remote_mise_find_script()
    )
}

async fn discover_remote_mise_candidates(session: &SshSession<'_>) -> Result<Vec<String>> {
    let script = remote_mise_candidate_union_script();
    let output = session.output_async(&["sh", "-lc", &script]).await?;
    parse_remote_mise_candidates(&output)
}

fn remote_mise_candidate_union_script() -> String {
    let lookup = remote_mise_candidates_script();
    let fresh_login_lookup = shell_words::join(["sh", "-lc", lookup]);
    format!("{{\n{lookup}\n{fresh_login_lookup}\n}}")
}

fn remote_mise_candidates_script() -> &'static str {
    r#"set -f
emit_mise_candidate() {
  case "$1" in
    /*) if [ -x "$1" ]; then printf '%s\000' "$1"; fi ;;
  esac
}
old_ifs=$IFS
IFS=:
for directory in $PATH; do
  if [ -z "$directory" ]; then directory=.; fi
  emit_mise_candidate "$directory/mise"
done
IFS=$old_ifs
for candidate in "$HOME/.local/bin/mise" "$HOME/.local/share/mise/bin/mise" "$HOME/.cargo/bin/mise" /usr/local/bin/mise /opt/homebrew/bin/mise; do
  emit_mise_candidate "$candidate"
done"#
}

fn parse_remote_mise_candidates(output: &str) -> Result<Vec<String>> {
    if !output.is_empty() && !output.ends_with('\0') {
        bail!("remote mise candidate discovery returned a truncated response");
    }
    output
        .split_terminator('\0')
        .map(validated_remote_command)
        .collect::<Result<IndexSet<_>>>()
        .map(IndexSet::into_iter)
        .map(Iterator::collect)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RemoteMiseIdentity {
    version: String,
    fingerprint: String,
}

async fn remote_mise_candidate_identities(
    session: &SshSession<'_>,
    candidates: &[String],
) -> IndexMap<String, Option<RemoteMiseIdentity>> {
    let mut identities = IndexMap::new();
    for candidate in candidates {
        let identity: Result<RemoteMiseIdentity> = async {
            let version = session.output_async(&[candidate, "version"]).await?;
            let fingerprint = remote_mise_fingerprint(session, candidate).await?;
            Ok(RemoteMiseIdentity {
                version: version.trim().to_string(),
                fingerprint,
            })
        }
        .await;
        identities.insert(candidate.clone(), identity.ok());
    }
    identities
}

async fn remote_mise_fingerprint(session: &SshSession<'_>, candidate: &str) -> Result<String> {
    let candidate = shell_quote(candidate);
    let script = format!(
        "if command -v sha256sum >/dev/null 2>&1; then sha256sum {candidate}; elif command -v shasum >/dev/null 2>&1; then shasum -a 256 {candidate}; else cksum {candidate}; fi"
    );
    Ok(session
        .output_async(&["sh", "-c", &script])
        .await?
        .trim()
        .to_string())
}

fn select_bootstrapped_mise(
    before: &[String],
    before_identities: &IndexMap<String, Option<RemoteMiseIdentity>>,
    after: &[String],
    after_identities: &IndexMap<String, Option<RemoteMiseIdentity>>,
) -> Result<String> {
    let new_candidates = after
        .iter()
        .filter(|candidate| !before.contains(candidate))
        .collect::<Vec<_>>();
    if let Some(candidate) = select_unique_remote_mise_candidate(new_candidates, "new")? {
        return Ok(candidate);
    }
    let changed_candidates = after
        .iter()
        .filter(|candidate| {
            before_identities.get(*candidate) != after_identities.get(*candidate)
                && after_identities
                    .get(*candidate)
                    .is_some_and(Option::is_some)
        })
        .collect::<Vec<_>>();
    if let Some(candidate) = select_unique_remote_mise_candidate(changed_candidates, "changed")? {
        return Ok(candidate);
    }
    let version_candidates = after
        .iter()
        .filter(|candidate| {
            after_identities
                .get(*candidate)
                .and_then(Option::as_ref)
                .and_then(|identity| identity.version.split_whitespace().next())
                .is_some_and(|version| {
                    version == MISE_VERSION.as_str()
                        || version == format!("{}-DEBUG", MISE_VERSION.as_str())
                })
        })
        .collect::<Vec<_>>();
    if let Some(candidate) =
        select_unique_remote_mise_candidate(version_candidates, "version-matching")?
    {
        return Ok(candidate);
    }
    if let [candidate] = after {
        return Ok(candidate.clone());
    }
    if after.is_empty() {
        bail!("mise executable not found after bootstrap_command");
    }
    bail!(
        "bootstrap_command left multiple unchanged mise executables and the installed path is ambiguous: {}; set remote_mise or mise_bin explicitly",
        after.join(", ")
    )
}

fn select_unique_remote_mise_candidate(
    candidates: Vec<&String>,
    kind: &str,
) -> Result<Option<String>> {
    match candidates.as_slice() {
        [] => Ok(None),
        [candidate] => Ok(Some((*candidate).clone())),
        _ => bail!(
            "bootstrap_command left multiple {kind} mise executables and the installed path is ambiguous: {}; set remote_mise or mise_bin explicitly",
            candidates
                .iter()
                .map(|candidate| candidate.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LibcFlavor {
    Glibc,
    Musl,
}

impl RemotePlatform {
    fn description(&self) -> String {
        match self.libc {
            Some(libc) => format!("{}/{}/{libc}", self.os, self.arch),
            None => format!("{}/{}", self.os, self.arch),
        }
    }

    fn release_asset_name(&self) -> Result<String> {
        release_asset_name(&self.os, &self.arch, self.libc)
    }
}

impl fmt::Display for LibcFlavor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Glibc => f.write_str("glibc"),
            Self::Musl => f.write_str("musl"),
        }
    }
}

impl ReleaseManifest {
    fn verified(contents: &str, signature: &str) -> Result<Self> {
        crate::host::verify_release_signature(contents.as_bytes(), signature)
            .wrap_err("mise release checksum signature is invalid")?;
        let checksums = mise_util::hash::parse_shasums(contents);
        if checksums.is_empty() {
            bail!("signed mise release checksum manifest is empty");
        }
        if checksums.values().any(|checksum| {
            checksum.len() != 64 || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            bail!("signed mise release checksum manifest contains an invalid SHA-256 checksum");
        }
        Ok(Self { checksums })
    }

    fn checksum(&self, asset: &str) -> Result<&str> {
        self.checksums
            .get(asset)
            .map(String::as_str)
            .ok_or_else(|| err!("signed mise release manifest does not contain {asset}"))
    }
}

impl RemoteArtifactResolver {
    async fn resolve(&mut self, platform: &RemotePlatform, local: &Path) -> Result<PathBuf> {
        let asset = platform.release_asset_name()?;
        if let Some(path) = self.artifacts.get(&asset) {
            return Ok(path.clone());
        }
        self.ensure_official_local(local).await?;
        let checksum = self
            .manifest()
            .await?
            .checksum(&asset)
            .wrap_err_with(|| {
                if platform.os == "freebsd" {
                    format!(
                        "FreeBSD builds are best-effort and mise {} shipped without one; set mise_bin, remote_mise, or bootstrap_command",
                        MISE_VERSION.as_str()
                    )
                } else {
                    format!("no official mise release artifact named {asset}")
                }
            })?
            .to_string();
        if self.directory.is_none() {
            self.directory = Some(tempfile::tempdir()?);
        }
        let path = self
            .directory
            .as_ref()
            .expect("artifact directory was initialized")
            .path()
            .join(&asset);
        let progress = MultiProgressReport::get().add("mise bootstrap");
        progress.set_message(format!("downloading {asset}"));
        if let Err(error) = HTTP
            .download_file(release_url(&asset), &path, Some(progress.as_ref()))
            .await
        {
            progress.abandon();
            return Err(error).wrap_err_with(|| {
                format!("failed to download official mise release artifact {asset}")
            });
        }
        progress.set_message(format!("verifying {asset}"));
        if let Err(error) =
            mise_util::hash::ensure_checksum(&path, &checksum, Some(progress.as_ref()), "sha256")
        {
            progress.abandon();
            return Err(error).wrap_err_with(|| {
                format!("official mise release artifact {asset} failed verification")
            });
        }
        progress.finish();
        info!(
            "using signed official mise {} artifact {asset}",
            MISE_VERSION.as_str()
        );
        self.artifacts.insert(asset, path.clone());
        Ok(path)
    }

    async fn ensure_official_local(&mut self, local: &Path) -> Result<()> {
        if self.official_local_verified {
            return Ok(());
        }
        if cfg!(debug_assertions) {
            bail!(
                "automatic cross-platform provisioning is unavailable from a debug mise build; set mise_bin, remote_mise, or bootstrap_command"
            );
        }
        let local_os = normalize_os(std::env::consts::OS);
        let local_arch = normalize_arch(std::env::consts::ARCH);
        let candidates = official_release_assets(&local_os, &local_arch)?;
        let actual = mise_util::hash::file_hash_sha256(local, None)?;
        let manifest = self.manifest().await?;
        let official = candidates.iter().any(|asset| {
            manifest
                .checksum(asset)
                .is_ok_and(|expected| expected.eq_ignore_ascii_case(&actual))
        });
        if !official {
            bail!(
                "automatic cross-platform provisioning refuses to replace a custom mise build with an official binary because {} does not match the signed mise {} release checksums; set mise_bin, remote_mise, or bootstrap_command",
                local.display(),
                MISE_VERSION.as_str()
            );
        }
        self.official_local_verified = true;
        Ok(())
    }

    async fn manifest(&mut self) -> Result<&ReleaseManifest> {
        if self.manifest.is_none() {
            let manifest_url = release_url("SHASUMS256.txt");
            let signature_url = release_url("SHASUMS256.txt.minisig");
            let (contents, signature) = tokio::try_join!(
                HTTP.get_text_cached(&manifest_url),
                HTTP.get_text_cached(&signature_url)
            )
            .wrap_err_with(|| {
                format!(
                    "failed to fetch signed mise {} release checksums",
                    MISE_VERSION.as_str()
                )
            })?;
            self.manifest = Some(ReleaseManifest::verified(&contents, &signature)?);
        }
        Ok(self.manifest.as_ref().expect("release manifest was loaded"))
    }
}

fn release_url(filename: &str) -> String {
    let version = MISE_VERSION.as_str();
    format!("{RELEASE_BASE_URL}/v{version}/{filename}")
}

fn release_asset_name(os: &str, arch: &str, libc: Option<LibcFlavor>) -> Result<String> {
    let release_arch = match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "armv7" => "armv7",
        _ => {
            bail!(
                "mise {} has no official precompiled artifact for {os}/{arch}; set mise_bin, remote_mise, or bootstrap_command",
                MISE_VERSION.as_str()
            )
        }
    };
    let suffix = match os {
        "macos" if matches!(arch, "x86_64" | "aarch64") => {
            if libc.is_some() {
                bail!("macOS release targets cannot declare a libc family");
            }
            format!("macos-{release_arch}")
        }
        "linux" if matches!(arch, "x86_64" | "aarch64" | "armv7") => match libc {
            Some(LibcFlavor::Glibc) => format!("linux-{release_arch}"),
            Some(LibcFlavor::Musl) => format!("linux-{release_arch}-musl"),
            None => bail!("Linux release targets require a detected libc family"),
        },
        // Best-effort release target: only x86_64 is built, and a release
        // whose FreeBSD build failed has no such artifact.
        "freebsd" if arch == "x86_64" => {
            if libc.is_some() {
                bail!("FreeBSD release targets cannot declare a libc family");
            }
            format!("freebsd-{release_arch}")
        }
        _ => {
            bail!(
                "mise {} has no official precompiled artifact for {os}/{arch}; set mise_bin, remote_mise, or bootstrap_command",
                MISE_VERSION.as_str()
            )
        }
    };
    Ok(format!("mise-v{}-{suffix}", MISE_VERSION.as_str()))
}

fn official_release_assets(os: &str, arch: &str) -> Result<Vec<String>> {
    match os {
        "linux" => [LibcFlavor::Glibc, LibcFlavor::Musl]
            .into_iter()
            .map(|libc| release_asset_name(os, arch, Some(libc)))
            .collect(),
        "macos" | "freebsd" => Ok(vec![release_asset_name(os, arch, None)?]),
        "windows" => {
            let release_arch = match arch {
                "x86_64" => "x64",
                "aarch64" => "arm64",
                _ => {
                    bail!(
                        "mise {} has no official precompiled artifact for {os}/{arch}; set mise_bin, remote_mise, or bootstrap_command",
                        MISE_VERSION.as_str()
                    )
                }
            };
            Ok(vec![format!(
                "mise-v{}-windows-{release_arch}.exe",
                MISE_VERSION.as_str()
            )])
        }
        _ => bail!(
            "mise {} has no official precompiled artifact for {os}/{arch}; set mise_bin, remote_mise, or bootstrap_command",
            MISE_VERSION.as_str()
        ),
    }
}

async fn detect_remote_platform(session: &SshSession<'_>) -> Result<RemotePlatform> {
    let output = session
        .output_async(&["sh", "-c", remote_platform_script()])
        .await?;
    parse_remote_platform(&output).wrap_err_with(|| {
        format!(
            "could not detect the platform for remote host '{}'; set mise_bin, remote_mise, or bootstrap_command",
            session.host.name
        )
    })
}

fn remote_platform_script() -> &'static str {
    r#"os=$(uname -s)
arch=$(uname -m)
printf '%s\n%s\n' "$os" "$arch"
case "$os" in
  Linux|linux)
    libc=
    if command -v getconf >/dev/null 2>&1; then
      libc_output=$(getconf GNU_LIBC_VERSION 2>&1 || true)
      case "$libc_output" in *glibc*|*GLIBC*) libc=glibc ;; esac
    fi
    if [ -z "$libc" ] && command -v ldd >/dev/null 2>&1; then
      libc_output=$(ldd --version 2>&1 || true)
      case "$libc_output" in
        *musl*|*MUSL*) libc=musl ;;
        *glibc*|*GLIBC*|*GNU\ libc*|*GNU\ C\ Library*) libc=glibc ;;
      esac
    fi
    if [ -z "$libc" ]; then
      for loader in /lib/ld-musl-*.so.1 /usr/lib/ld-musl-*.so.1; do
        if [ -e "$loader" ]; then libc=musl; break; fi
      done
    fi
    printf '%s\n' "${libc:-unknown}"
    ;;
  *) printf '%s\n' none ;;
esac"#
}

fn parse_remote_platform(output: &str) -> Result<RemotePlatform> {
    let mut lines = output.lines();
    let os = normalize_os(lines.next().unwrap_or_default());
    let arch = normalize_arch(lines.next().unwrap_or_default());
    let libc = match (os.as_str(), lines.next()) {
        ("linux", Some("glibc")) => Some(LibcFlavor::Glibc),
        ("linux", Some("musl")) => Some(LibcFlavor::Musl),
        ("linux", _) => bail!("remote Linux libc family could not be identified"),
        (_, Some("none")) => None,
        _ => bail!("remote platform response is incomplete"),
    };
    if os.is_empty() || arch.is_empty() || lines.next().is_some() {
        bail!("remote platform response is invalid");
    }
    Ok(RemotePlatform { os, arch, libc })
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct AbiVersion(Vec<u32>);

impl fmt::Display for AbiVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            &self
                .0
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join("."),
        )
    }
}

async fn validate_default_binary_compatibility(
    session: &SshSession<'_>,
    binary: &Path,
    remote_os: &str,
) -> Result<()> {
    if remote_os != "linux" {
        return Ok(());
    }
    let binary_bytes = std::fs::read(binary)?;
    let Some(interpreter) = elf_interpreter(&binary_bytes)? else {
        // A static ELF has no runtime loader or libc compatibility constraint.
        return Ok(());
    };
    let local_output = Command::new(&interpreter).arg("--version").output()?;
    let local_libc = parse_libc_flavor(&combined_output(&local_output)).ok_or_else(|| {
        err!(
            "could not identify the libc used by local mise loader {interpreter}; set mise_bin, remote_mise, or bootstrap_command"
        )
    })?;
    let check = format!(
        "if test -x {loader}; then {loader} --version 2>&1 || true; else printf '%s\\n' MISE_LOADER_MISSING; fi",
        loader = shell_quote(&interpreter),
    );
    let remote_output = session.output_async(&["sh", "-c", &check]).await?;
    if remote_output
        .lines()
        .any(|line| line == "MISE_LOADER_MISSING")
    {
        bail!(
            "remote host '{}' does not provide the dynamic loader required by local mise: {interpreter}; set mise_bin, remote_mise, or bootstrap_command",
            session.host.name
        );
    }
    let remote_libc = parse_libc_flavor(&remote_output).ok_or_else(|| {
        err!(
            "could not identify the libc provided by remote loader {interpreter} on '{}'; set mise_bin, remote_mise, or bootstrap_command",
            session.host.name
        )
    })?;
    if local_libc != remote_libc {
        bail!(
            "remote host '{}' libc {remote_libc:?} is incompatible with local mise libc {local_libc:?}; set mise_bin, remote_mise, or bootstrap_command",
            session.host.name
        );
    }
    let required = match local_libc {
        LibcFlavor::Glibc => max_required_glibc_version(&binary_bytes).ok_or_else(|| {
            err!(
                "could not determine the glibc ABI required by local mise; set mise_bin, remote_mise, or bootstrap_command"
            )
        })?,
        LibcFlavor::Musl => parse_musl_runtime_version(&combined_output(&local_output))
            .ok_or_else(|| {
                err!(
                    "could not determine the musl version used by local mise loader {interpreter}; set mise_bin, remote_mise, or bootstrap_command"
                )
            })?,
    };
    let available = match remote_libc {
        LibcFlavor::Glibc => parse_glibc_runtime_version(&remote_output),
        LibcFlavor::Musl => parse_musl_runtime_version(&remote_output),
    }
    .ok_or_else(|| {
        err!(
            "could not determine the {remote_libc:?} version provided by remote loader {interpreter} on '{}'; set mise_bin, remote_mise, or bootstrap_command",
            session.host.name
        )
    })?;
    if available < required {
        bail!(
            "remote host '{}' provides {remote_libc:?} {available}, but local mise requires {remote_libc:?} {required}; set mise_bin, remote_mise, or bootstrap_command",
            session.host.name
        );
    }
    Ok(())
}

fn max_required_glibc_version(bytes: &[u8]) -> Option<AbiVersion> {
    const PREFIX: &[u8] = b"GLIBC_";
    bytes
        .windows(PREFIX.len())
        .enumerate()
        .filter_map(|(offset, window)| {
            (window == PREFIX)
                .then(|| parse_abi_version(&bytes[offset + PREFIX.len()..]))
                .flatten()
        })
        .max()
}

fn parse_glibc_runtime_version(output: &str) -> Option<AbiVersion> {
    let lower = output.to_ascii_lowercase();
    ["glibc", "gnu libc"].into_iter().find_map(|marker| {
        lower.match_indices(marker).find_map(|(offset, _)| {
            let suffix = &output.as_bytes()[offset + marker.len()..];
            let digit = suffix.iter().position(u8::is_ascii_digit)?;
            parse_abi_version(&suffix[digit..])
        })
    })
}

fn parse_musl_runtime_version(output: &str) -> Option<AbiVersion> {
    output.lines().find_map(|line| {
        let line = line.trim();
        let suffix = line
            .get(..7)
            .filter(|prefix| prefix.eq_ignore_ascii_case("version"))
            .and_then(|_| line.get(7..))?;
        if !suffix.starts_with([' ', '\t', ':']) {
            return None;
        }
        let digit = suffix.as_bytes().iter().position(u8::is_ascii_digit)?;
        parse_abi_version(&suffix.as_bytes()[digit..])
    })
}

fn parse_abi_version(bytes: &[u8]) -> Option<AbiVersion> {
    let mut components = Vec::new();
    let mut offset = 0;
    loop {
        let start = offset;
        while bytes.get(offset).is_some_and(u8::is_ascii_digit) {
            offset += 1;
        }
        if start == offset {
            break;
        }
        let component = std::str::from_utf8(&bytes[start..offset])
            .ok()?
            .parse()
            .ok()?;
        components.push(component);
        if bytes.get(offset) != Some(&b'.') {
            break;
        }
        offset += 1;
    }
    (!components.is_empty()).then_some(AbiVersion(components))
}

fn elf_interpreter(bytes: &[u8]) -> Result<Option<String>> {
    const ELF_MAGIC: &[u8] = b"\x7fELF";
    const PT_INTERP: u64 = 3;
    if !bytes.starts_with(ELF_MAGIC) {
        bail!("local mise is not an ELF executable");
    }
    let class = *bytes.get(4).ok_or_else(|| err!("truncated ELF header"))?;
    let little_endian = match bytes.get(5) {
        Some(1) => true,
        Some(2) => false,
        _ => bail!("unsupported ELF byte order"),
    };
    let (program_offset, entry_size, entry_count, offset_field, size_field) = match class {
        1 => (
            read_elf_int(bytes, 28, 4, little_endian)?,
            read_elf_int(bytes, 42, 2, little_endian)?,
            read_elf_int(bytes, 44, 2, little_endian)?,
            4,
            16,
        ),
        2 => (
            read_elf_int(bytes, 32, 8, little_endian)?,
            read_elf_int(bytes, 54, 2, little_endian)?,
            read_elf_int(bytes, 56, 2, little_endian)?,
            8,
            32,
        ),
        _ => bail!("unsupported ELF class"),
    };
    let program_offset = usize::try_from(program_offset)?;
    let entry_size = usize::try_from(entry_size)?;
    let entry_count = usize::try_from(entry_count)?;
    for index in 0..entry_count {
        let start = program_offset
            .checked_add(
                index
                    .checked_mul(entry_size)
                    .ok_or_else(|| err!("invalid ELF program headers"))?,
            )
            .ok_or_else(|| err!("invalid ELF program headers"))?;
        if read_elf_int(bytes, start, 4, little_endian)? != PT_INTERP {
            continue;
        }
        let offset = usize::try_from(read_elf_int(
            bytes,
            start + offset_field,
            if class == 1 { 4 } else { 8 },
            little_endian,
        )?)?;
        let size = usize::try_from(read_elf_int(
            bytes,
            start + size_field,
            if class == 1 { 4 } else { 8 },
            little_endian,
        )?)?;
        let value = bytes
            .get(
                offset
                    ..offset
                        .checked_add(size)
                        .ok_or_else(|| err!("invalid ELF interpreter"))?,
            )
            .ok_or_else(|| err!("truncated ELF interpreter"))?;
        let value = value.strip_suffix(&[0]).unwrap_or(value);
        let interpreter = String::from_utf8(value.to_vec())?;
        if !interpreter.starts_with('/') || interpreter.contains('\0') || interpreter.contains('\n')
        {
            bail!("unsafe ELF interpreter path: {interpreter:?}");
        }
        return Ok(Some(interpreter));
    }
    Ok(None)
}

fn read_elf_int(bytes: &[u8], offset: usize, size: usize, little_endian: bool) -> Result<u64> {
    let value = bytes
        .get(
            offset
                ..offset
                    .checked_add(size)
                    .ok_or_else(|| err!("invalid ELF field"))?,
        )
        .ok_or_else(|| err!("truncated ELF field"))?;
    let mut padded = [0_u8; 8];
    if little_endian {
        padded[..size].copy_from_slice(value);
        Ok(u64::from_le_bytes(padded))
    } else {
        padded[8 - size..].copy_from_slice(value);
        Ok(u64::from_be_bytes(padded))
    }
}

fn combined_output(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn parse_libc_flavor(output: &str) -> Option<LibcFlavor> {
    let lower = output.to_ascii_lowercase();
    if lower.contains("musl") {
        Some(LibcFlavor::Musl)
    } else if lower.contains("glibc") || lower.contains("gnu libc") {
        Some(LibcFlavor::Glibc)
    } else {
        None
    }
}

pub(crate) struct SshSession<'a> {
    pub(crate) relay: bool,
    pub(crate) ssh: PathBuf,
    pub(crate) host: &'a RemoteHost,
    pub(crate) connect_timeout: u16,
    pub(crate) control_path: Option<PathBuf>,
    /// Never prompt (`BatchMode=yes`) and keep the output of remote commands
    /// off this terminal, for `remote status`, which prints only its report.
    pub(crate) quiet: bool,
    /// Prefix every line of a command's output with this, and never give the
    /// host the terminal: other hosts may be writing to it too
    pub(crate) prefix: Option<String>,
    /// OpenSSH `BatchMode` even with someone at the terminal
    pub(crate) batch_mode: bool,
}

impl SshSession<'_> {
    /// Whether commands on the host write straight to this terminal, and may
    /// ask something on it.
    fn has_terminal(&self) -> bool {
        self.prefix.is_none() && !self.quiet && !self.batch_mode && console::user_attended_stderr()
    }

    /// Keep this machine's progress display off the terminal while a command
    /// with inherited streams has it.
    fn lend_terminal(&self) -> Option<TerminalLoan> {
        self.has_terminal().then(lend_terminal)
    }

    /// [`Self::lend_terminal`] for a command whose output is captured. Only
    /// `ssh` itself can then ask something (a passphrase, a new host key), and
    /// only until the control connection is open.
    pub(crate) fn lend_terminal_to_connect(&self) -> Option<TerminalLoan> {
        let connected = self.control_path.as_ref().is_some_and(|path| path.exists());
        let may_ask =
            !connected && !self.quiet && !self.batch_mode && console::user_attended_stderr();
        may_ask.then(lend_terminal)
    }

    pub(crate) async fn status_async(&self, remote_argv: &[&str], tty: bool) -> Result<()> {
        if let Some(prefix) = &self.prefix {
            return self
                .prefixed_status_async(remote_argv, prefix, Stdio::null())
                .await;
        }
        let mut command = tokio::process::Command::new(&self.ssh);
        command.args(self.args(tty, remote_argv)).kill_on_drop(true);
        if self.quiet {
            command.stdin(Stdio::null());
            return self
                .quiet_status(command, || {
                    format!("remote command on '{}' failed", self.host.name)
                })
                .await;
        }
        let _terminal = self.lend_terminal();
        #[cfg(unix)]
        let status = mise_util::github_relay::unix::wait_command(&mut command, None).await?;
        #[cfg(not(unix))]
        let status = command.status().await?;
        if !status.success() {
            return Err(mise_util::exit::request(status.code().unwrap_or(255)));
        }
        Ok(())
    }
    /// [`Self::status_async`] with no terminal and `stdin` as input, each
    /// output line prefixed.
    async fn prefixed_status_async(
        &self,
        remote_argv: &[&str],
        prefix: &str,
        stdin: Stdio,
    ) -> Result<()> {
        use super::remote_fleet::{Stream, copy_prefixed};
        let mut child = tokio::process::Command::new(&self.ssh)
            .args(self.args(false, remote_argv))
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        // the first error returns at once, and dropping the child kills it,
        // so a host whose output cannot be written does not keep its slot
        let ((), (), status) = tokio::try_join!(
            copy_prefixed(stdout, prefix, Stream::Stdout),
            copy_prefixed(stderr, prefix, Stream::Stderr),
            child.wait(),
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            if let Some(signal) = status.signal() {
                return Err(mise_util::exit::request(128 + signal));
            }
        }
        if !status.success() {
            return Err(mise_util::exit::request(status.code().unwrap_or(255)));
        }
        Ok(())
    }

    /// Keep the host, a Mac, from idling to sleep until the returned guard is
    /// dropped. A laptop on battery would otherwise leave the network in the
    /// middle of a long step. This is best effort: a failure is only logged.
    ///
    /// The child is spawned here, not in the task: on macOS a pipe is not
    /// closed on exec until just after it is made, so a process spawned at the
    /// same time as another command could keep that command's output open, and
    /// this one lasts as long as the run.
    fn keep_awake(&self) -> Option<KeepAwake> {
        let mut command = tokio::process::Command::new(&self.ssh);
        command
            // it must not ask for anything where the control connection of the
            // run cannot be shared
            .args(["-o", "BatchMode=yes"])
            .args(self.args(false, KEEP_AWAKE_ARGV))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let name = self.host.name.clone();
        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                debug!("{name}: could not keep the Mac awake: {error}");
                return None;
            }
        };
        Some(KeepAwake(tokio::spawn(async move {
            match hold(child, KEEP_AWAKE_INTERVAL).await {
                Ok(status) => debug!("{name}: keeping the Mac awake ended early: {status}"),
                Err(error) => debug!("{name}: could not keep the Mac awake: {error}"),
            }
        })))
    }

    /// `ssh` for a request to the control connection at `control`.
    fn control_command(&self, control: &Path) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.ssh);
        command.kill_on_drop(true);
        if let Some(ssh_config) = &self.host.ssh_config {
            command.arg("-F").arg(ssh_config);
        }
        command.arg("-S").arg(control);
        command
    }

    pub(crate) fn args(&self, tty: bool, remote_argv: &[&str]) -> Vec<String> {
        self.args_for_command(tty, shell_words::join(remote_argv))
    }

    /// [`Self::args`] with the remote command line already written.
    pub(crate) fn args_for_command(&self, tty: bool, command: String) -> Vec<String> {
        let mut args = vec![
            "-o".to_string(),
            format!("ConnectTimeout={}", self.connect_timeout),
        ];
        if self.relay {
            args.extend([
                "-o".into(),
                "ServerAliveInterval=15".into(),
                "-o".into(),
                "ServerAliveCountMax=2".into(),
            ]);
        }
        if let Some(control_path) = &self.control_path {
            args.extend([
                "-o".to_string(),
                "ControlMaster=auto".to_string(),
                "-o".to_string(),
                "ControlPersist=60".to_string(),
                "-o".to_string(),
                format!("ControlPath={}", control_path.display()),
            ]);
        }
        if self.quiet || self.batch_mode || !console::user_attended_stderr() {
            args.extend(["-o".to_string(), "BatchMode=yes".to_string()]);
        }
        if tty && !self.quiet && console::user_attended_stderr() {
            args.push("-tt".to_string());
        } else {
            // even when the SSH config says `RequestTTY force`: a terminal on
            // the host would merge its output streams
            args.push("-T".to_string());
        }
        if let Some(port) = self.host.port {
            args.extend(["-p".to_string(), port.to_string()]);
        }
        if let Some(identity) = &self.host.identity_file {
            args.push("-i".to_string());
            args.push(identity.to_string_lossy().to_string());
        }
        if let Some(ssh_config) = &self.host.ssh_config {
            args.push("-F".to_string());
            args.push(ssh_config.to_string_lossy().to_string());
        }
        for option in &self.host.ssh_options {
            args.extend(["-o".to_string(), option.clone()]);
        }
        args.push(self.host.destination());
        args.push(command);
        args
    }

    /// Run a remote command and return its stdout. Every caller expects a
    /// short answer (a path, a version, a platform), so each stream is read
    /// only up to [`Self::OUTPUT_LIMIT`]: a host that keeps writing ends the
    /// command with an error instead of filling memory.
    pub(crate) async fn output_async(&self, remote_argv: &[&str]) -> Result<String> {
        self.output_limited_async(remote_argv, Self::OUTPUT_LIMIT)
            .await
    }

    /// [`Self::output_async`] with a larger cap, for an answer that grows
    /// with the config, such as `mise bootstrap plan --json`.
    async fn output_limited_async(&self, remote_argv: &[&str], limit: u64) -> Result<String> {
        let args = self.args(false, remote_argv);
        let shown = self.shown(&args);
        debug!("$ {shown}");
        let _terminal = self.lend_terminal_to_connect();
        let mut child = tokio::process::Command::new(&self.ssh)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        // a stream over the limit fails its reader, which ends the join at
        // once, even while the other stream is still open; returning drops the
        // child, which kills it
        let (stdout, stderr) = tokio::try_join!(
            self.read_limited(stdout, limit),
            self.read_limited(stderr, limit),
        )?;
        let status = child.wait().await?;
        checked_output(
            Output {
                status,
                stdout,
                stderr,
            },
            &self.host.name,
            &shown,
        )
    }

    /// The SSH command line as `-v` prints it. Internal commands are only
    /// shown at debug level, and in the error when one fails.
    fn shown(&self, args: &[String]) -> String {
        format!("{} {}", self.ssh.display(), shell_words::join(args))
    }

    const OUTPUT_LIMIT: u64 = 1024 * 1024;
    /// Pretty-printed plan JSON for a host with thousands of resources.
    const PLAN_OUTPUT_LIMIT: u64 = 64 * 1024 * 1024;

    /// Read `reader` to its end, failing as soon as it has given more than
    /// `limit` bytes.
    async fn read_limited(
        &self,
        reader: impl tokio::io::AsyncRead + Unpin,
        limit: u64,
    ) -> Result<Vec<u8>> {
        use tokio::io::AsyncReadExt as _;
        let mut buf = Vec::new();
        reader.take(limit + 1).read_to_end(&mut buf).await?;
        if buf.len() as u64 > limit {
            bail!(
                "remote command on '{}' wrote more than {limit} bytes of output",
                self.host.name
            );
        }
        Ok(buf)
    }

    pub(crate) async fn status_with_stdin_async(
        &self,
        remote_argv: &[&str],
        input: File,
    ) -> Result<()> {
        let args = self.args(false, remote_argv);
        let shown = self.shown(&args);
        debug!("$ {shown}");
        if let Some(prefix) = &self.prefix {
            // with other hosts on the screen, a remote error (from `tar`, say)
            // must say which host it came from
            return self
                .prefixed_status_async(remote_argv, prefix, Stdio::from(input))
                .await
                .wrap_err_with(|| {
                    format!("remote upload to '{}' failed\n$ {shown}", self.host.name)
                });
        }
        let mut command = tokio::process::Command::new(&self.ssh);
        command
            .args(args)
            .stdin(Stdio::from(input))
            .kill_on_drop(true);
        if self.quiet {
            return self
                .quiet_status(command, || {
                    format!("remote upload to '{}' failed\n$ {shown}", self.host.name)
                })
                .await;
        }
        let _terminal = self.lend_terminal();
        let status = command.status().await?;
        if !status.success() {
            bail!(
                "remote upload to '{}' failed with {status}\n$ {shown}",
                self.host.name
            );
        }
        Ok(())
    }

    /// Run `command` with its output off the terminal, keeping what the host
    /// wrote to stderr for the error, which is all `remote status` reports.
    async fn quiet_status(
        &self,
        mut command: tokio::process::Command,
        context: impl FnOnce() -> String,
    ) -> Result<()> {
        let mut child = command
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = child.stderr.take().expect("stderr is piped");
        let (stderr, status) =
            tokio::join!(self.read_limited(stderr, Self::OUTPUT_LIMIT), child.wait());
        let status = status?;
        if status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&stderr.unwrap_or_default())
            .trim()
            .to_string();
        let context = context();
        if stderr.is_empty() {
            bail!("{context} with {status}");
        }
        bail!("{context} with {status}: {stderr}");
    }

    /// Like [`Self::status_with_stdin_async`], for input held in memory that
    /// must not touch a local file.
    async fn status_with_stdin_bytes_async(
        &self,
        remote_argv: &[&str],
        input: Vec<u8>,
    ) -> Result<()> {
        use tokio::io::AsyncWriteExt as _;
        let args = self.args(false, remote_argv);
        info!("$ {} {}", self.ssh.display(), shell_words::join(&args));
        let mut command = tokio::process::Command::new(&self.ssh);
        command.args(args).stdin(Stdio::piped()).kill_on_drop(true);
        if self.prefix.is_some() {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
        }
        let _terminal = self.lend_terminal();
        let mut child = command.spawn()?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        // a write error is reported after the exit status, which says more
        let feed = async move {
            let written = stdin.write_all(&input).await;
            drop(stdin);
            Ok::<_, std::io::Error>(written)
        };
        let (written, status) = if let Some(prefix) = &self.prefix {
            // with other hosts on the screen, a remote error must say which
            // host it came from
            use super::remote_fleet::{Stream, copy_prefixed};
            let stdout = child.stdout.take().expect("piped stdout");
            let stderr = child.stderr.take().expect("piped stderr");
            let (written, (), (), status) = tokio::try_join!(
                feed,
                copy_prefixed(stdout, prefix, Stream::Stdout),
                copy_prefixed(stderr, prefix, Stream::Stderr),
                child.wait(),
            )?;
            (written, status)
        } else {
            let written = feed.await?;
            (written, child.wait().await?)
        };
        if !status.success() {
            bail!("remote upload to '{}' failed with {status}", self.host.name);
        }
        written?;
        Ok(())
    }

    async fn upload_executable(&self, local: &Path, remote: &str) -> Result<()> {
        let file = File::open(local)
            .wrap_err_with(|| format!("failed to open mise binary {}", local.display()))?;
        self.status_with_stdin_async(
            &[
                "sh",
                "-c",
                &format!(
                    "cat > {} && chmod 700 {}",
                    shell_quote(remote),
                    shell_quote(remote)
                ),
            ],
            file,
        )
        .await
    }

    pub(crate) async fn cleanup(&self, path: &str) -> Result<()> {
        validate_staging_path(path)?;
        let mut command = tokio::process::Command::new(&self.ssh);
        command
            .args(self.args(false, &["rm", "-rf", "--", path]))
            .kill_on_drop(true);
        if self.quiet {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let _terminal = self.lend_terminal();
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), command.status())
            .await
            .map_err(|_| err!("remote cleanup timed out"))??;
        if !status.success() {
            bail!("remote cleanup failed with {status}");
        }
        Ok(())
    }

    pub(crate) async fn close(&self) {
        let Some(control_path) = &self.control_path else {
            return;
        };
        let mut command = self.control_command(control_path);
        command
            .args(["-O", "exit"])
            .arg(self.host.destination())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status =
            tokio::time::timeout(std::time::Duration::from_secs(2), command.status()).await;
        if !matches!(status, Ok(Ok(status)) if status.success()) {
            debug!(
                "SSH control connection for {} did not confirm closure (failed or timed out)",
                self.host.name
            );
        }
    }
}

/// Write a line to `child` every `interval`, until it exits.
async fn hold(
    mut child: tokio::process::Child,
    interval: std::time::Duration,
) -> std::io::Result<std::process::ExitStatus> {
    use tokio::io::AsyncWriteExt as _;
    let mut stdin = child.stdin.take().expect("piped stdin");
    loop {
        tokio::select! {
            status = child.wait() => return status,
            () = tokio::time::sleep(interval) => {
                // a failed write means it is exiting, which the next wait sees
                let _ = stdin.write_all(b"\n").await;
            }
        }
    }
}

fn checked_output(output: Output, name: &str, shown: &str) -> Result<String> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "remote command on '{name}' failed with {}: {}\n$ {shown}",
            output.status,
            stderr.trim()
        );
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn resolve_local_path(base: &Path, path: Option<&Path>) -> Result<Option<PathBuf>> {
    path.map(|path| {
        let path = mise_util::file::replace_path(path);
        let path = if path.is_absolute() {
            path
        } else {
            base.join(path)
        };
        absolutize(&path)
    })
    .transpose()
}

fn absolutize(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

pub(crate) fn validate_ssh_atom(kind: &str, value: &str) -> Result<()> {
    validate_value(kind, value)?;
    if value.starts_with('-') || value.chars().any(char::is_whitespace) {
        bail!("invalid remote {kind}: {value}");
    }
    Ok(())
}

fn validate_value(kind: &str, value: &str) -> Result<()> {
    if value.is_empty() || value.contains('\0') {
        bail!("remote {kind} cannot be empty or contain NUL");
    }
    Ok(())
}

/// The remote host prints the staging directory, and the path then goes into
/// remote shell commands and into the socket paths of OpenSSH's `-R`, which
/// expands `${VAR}` from mise's own environment and `%` tokens. So only the
/// characters `mktemp` writes are accepted after the fixed prefix.
pub(crate) fn validate_staging_path(path: &str) -> Result<()> {
    let plain = path
        .strip_prefix("/tmp/mise-bootstrap.")
        .is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        });
    if !plain {
        bail!("remote mktemp returned an unsafe staging path: {path:?}");
    }
    Ok(())
}

fn validated_remote_command(command: &str) -> Result<String> {
    if !command.starts_with('/') || command.contains(['\0', '\n', '\r']) {
        bail!("bootstrap_command returned an unsafe mise path: {command:?}");
    }
    Ok(command.to_string())
}

fn validated_remote_command_output(output: &str) -> Result<String> {
    validated_remote_command(output.strip_suffix('\n').unwrap_or(output))
}

fn validated_absolute_remote_path_output(output: &str, kind: &str) -> Result<String> {
    let path = output.strip_suffix('\n').unwrap_or(output);
    if !path.starts_with('/') || path.contains(['\0', '\n', '\r']) {
        bail!("{kind} returned an unsafe absolute path: {path:?}");
    }
    Ok(path.to_string())
}

fn validate_install_mise_path(path: &str) -> Result<()> {
    validate_value("mise install path", path)?;
    if path.contains(['\n', '\r']) {
        bail!("install_mise must not contain a newline: {path:?}");
    }
    if !path.starts_with('/') && !path.starts_with("~/") {
        bail!("install_mise must be an absolute path or start with ~/: {path:?}");
    }
    if path.split('/').any(|component| component == "..") {
        bail!("install_mise must not contain '..': {path:?}");
    }
    if matches!(
        path.rsplit('/').next(),
        None | Some("") | Some(".") | Some("~")
    ) {
        bail!("install_mise must name an executable file: {path:?}");
    }
    Ok(())
}

fn validate_remote_executable(command: &str) -> Result<()> {
    validate_value("mise command", command)?;
    let is_path = command.contains('/');
    if command.starts_with('-')
        || command.contains(['\n', '\r'])
        || (!is_path && command.chars().any(char::is_whitespace))
    {
        bail!("remote mise command must be an executable name or path: {command:?}");
    }
    Ok(())
}

pub(crate) fn shell_quote(value: &str) -> String {
    shell_words::join([value])
}

pub(crate) fn normalize_os(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "darwin" | "macos" => "macos".to_string(),
        "linux" => "linux".to_string(),
        other => other.to_string(),
    }
}

pub(crate) fn normalize_arch(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" => "x86_64".to_string(),
        "aarch64" | "arm64" => "aarch64".to_string(),
        "armv7l" | "armv7" => "armv7".to_string(),
        "armv6l" | "armv6" => "armv6".to_string(),
        other => other.to_string(),
    }
}

fn default_excludes() -> Vec<String> {
    vec![
        ".git".to_string(),
        "target".to_string(),
        "node_modules".to_string(),
    ]
}

fn dedupe(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .collect::<IndexSet<_>>()
        .into_iter()
        .collect()
}

fn dedupe_paths(values: Vec<PathBuf>) -> Vec<PathBuf> {
    values
        .into_iter()
        .map(|path| {
            path.components()
                .filter(|component| !matches!(component, Component::CurDir))
                .collect()
        })
        .collect::<IndexSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn elapsed_updates_do_not_restart_the_command_or_hide_failure() {
        let (send, recv) = tokio::sync::oneshot::channel();
        let mut send = Some(send);
        let mut updates = 0;
        let result = with_elapsed_updates(
            async {
                recv.await.unwrap();
                Err::<(), _>("ssh failed")
            },
            std::time::Duration::ZERO,
            || {
                updates += 1;
                if updates == 2 {
                    send.take().unwrap().send(()).unwrap();
                }
            },
        )
        .await;
        assert_eq!(updates, 2);
        assert_eq!(result, Err("ssh failed"));
        with_elapsed_updates(async {}, std::time::Duration::ZERO, || {
            panic!("fast command")
        })
        .await;
    }

    #[test]
    fn login_shell_path_takes_the_last_marked_lines() {
        let output = "motd mise-login-path:/fake\nmise-login-shell:zsh\nmise-login-path:/early\nmise-login-home:/Users/admin\nmise-login-path:/usr/bin:/Users/admin/.local/bin/\n";
        let login = parse_login_shell_path(output).unwrap();
        assert_eq!(login.shell, "zsh");
        assert_eq!(login.home.as_deref(), Some("/Users/admin"));
        assert!(login.contains("/Users/admin/.local/bin"));
        assert!(!login.contains("/Users/admin"));
        assert_eq!(parse_login_shell_path("mise-login-shell:zsh\n"), None);
    }

    #[test]
    fn login_path_hint_names_the_login_shells_startup_file() {
        let login = |shell: &str, bash_file: Option<&str>| LoginShellPath {
            shell: shell.to_string(),
            bash_file: bash_file.map(str::to_string),
            zdotdir: None,
            xdg_config_home: None,
            home: Some("/Users/admin".to_string()),
            path: "/usr/bin:/bin".to_string(),
        };
        let directory = "/Users/admin/.local/bin";
        let zsh = login_path_hint(&login("zsh", None), directory);
        assert!(
            zsh.contains(
                r#""~/.zshenv/mise-path" = { line = 'export PATH="$HOME/.local/bin:$PATH"' }"#
            ),
            "{zsh}"
        );
        let bash = login_path_hint(&login("bash", Some(".profile")), directory);
        assert!(bash.contains(r#""~/.profile/mise-path" = { line = 'export PATH="$HOME/.local/bin:$PATH"', position = "prepend" }"#), "{bash}");
        let bash = login_path_hint(&login("bash", None), directory);
        assert!(bash.contains(r#""~/.bash_profile/mise-path""#), "{bash}");
        let fish = login_path_hint(&login("fish", None), directory);
        assert!(
            fish.contains(r#"line = 'fish_add_path --path "$HOME/.local/bin"'"#),
            "{fish}"
        );
        let outside = login_path_hint(&login("sh", None), "/opt/mise bin");
        assert!(
            outside.contains(
                r#""~/.profile/mise-path" = { line = 'export PATH="/opt/mise bin:$PATH"'"#
            ),
            "{outside}"
        );
        // a value the entry cannot quote gets the plain advice
        let quoted = login_path_hint(&login("zsh", None), "/opt/it's");
        assert_eq!(
            quoted,
            "add /opt/it's to PATH in the login shell's startup file"
        );
    }

    fn source_host(source: &Path, excludes: &[&str]) -> Result<RemoteHost> {
        let excludes: Vec<String> = excludes.iter().map(|e| e.to_string()).collect();
        ad_hoc_host("example.test", source.to_path_buf(), &excludes)
    }

    /// A host that answers a short question with endless output must not
    /// make mise hold all of it; a normal answer still comes through.
    #[cfg(unix)]
    #[tokio::test]
    async fn remote_output_is_read_up_to_a_limit() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let host = source_host(temp.path(), &[])?;
        let ssh = temp.path().join("ssh");
        let session = SshSession {
            relay: false,
            ssh: ssh.clone(),
            host: &host,
            connect_timeout: 5,
            control_path: None,
            quiet: false,
            prefix: None,
            batch_mode: false,
        };
        for (script, limit_hit) in [
            ("head -c 3000000 /dev/zero", true),
            ("head -c 3000000 /dev/zero >&2", true),
            // the other stream stays open: the limit must still end it
            ("head -c 3000000 /dev/zero\nexec sleep 60 >/dev/null", true),
            (
                "head -c 3000000 /dev/zero >&2\nexec sleep 60 2>/dev/null",
                true,
            ),
            ("echo /home/me", false),
        ] {
            fs::write(&ssh, format!("#!/bin/sh\n{script}\n"))?;
            fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                session.output_async(&["true"]),
            )
            .await
            .unwrap_or_else(|_| panic!("{script}: still waiting after the limit"));
            if limit_hit {
                let err = result.expect_err(script).to_string();
                assert!(err.contains("more than 1048576 bytes"), "{script}: {err}");
            } else {
                assert_eq!(result?, "/home/me\n");
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forwarded_secrets_reach_the_environment_unchanged() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let file = directory.path().join("secrets.env");
        let value = "it's \"$(touch pwned)\" `id` $HOME\nsecond line\\";
        let decoy = directory.path().join("decoy");
        fs::write(&decoy, "keep")?;
        fs::write(
            &file,
            forwarded_secrets_file(&[
                ("MISE_TEST_FORWARDED".to_string(), value.to_string()),
                ("MISE_TEST_EMPTY".to_string(), String::new()),
                // a bash `sh` would brace-expand this one unquoted
                ("MISE_TEST_BRACES".to_string(), "abc{1,2}".to_string()),
                // a value named like the wrapper's own state removes nothing else
                ("file".to_string(), decoy.to_string_lossy().to_string()),
            ]),
        )?;
        let output = Command::new("sh")
            .current_dir(directory.path())
            .args(["-c", FORWARDED_SECRETS_SCRIPT, "sh"])
            .arg(&file)
            .args([
                "sh",
                "-c",
                r#"printf '%s|%s|%s' "$MISE_TEST_FORWARDED" "${MISE_TEST_EMPTY-unset}" "$MISE_TEST_BRACES""#,
            ])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout)?,
            format!("{value}||abc{{1,2}}")
        );
        assert!(!file.exists());
        assert!(decoy.exists());
        assert!(!directory.path().join("pwned").exists());
        Ok(())
    }

    #[test]
    fn literal_braces_leaves_bracket_expressions_alone() {
        assert_eq!(literal_braces("{a,b}"), "[{]a,b[}]");
        assert_eq!(literal_braces("[{]cache"), "[{]cache");
        assert_eq!(literal_braces("[!}]x{"), "[!}]x[{]");
        assert_eq!(literal_braces("[]{]{"), "[]{][{]");
        assert_eq!(literal_braces("\\{x"), "\\{x");
        assert_eq!(literal_braces("plain*"), "plain*");
    }

    #[test]
    fn check_source_refuses_home_and_root() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let host = source_host(temp.path(), &[])?;
        let err = check_source(&host, temp.path(), u64::MAX, u64::MAX).unwrap_err();
        assert!(err.to_string().contains("not a project directory"), "{err}");
        let host = source_host(Path::new("/"), &[])?;
        let err = check_source(&host, temp.path(), u64::MAX, u64::MAX).unwrap_err();
        assert!(err.to_string().contains("not a project directory"), "{err}");
        Ok(())
    }

    #[test]
    fn check_source_stops_at_the_size_limit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("cache"))?;
        fs::create_dir_all(source.join("src"))?;
        fs::write(source.join("cache/blob"), vec![0u8; 4096])?;
        fs::write(source.join("src/main.rs"), "fn main() {}")?;

        let host = source_host(&source, &[])?;
        let message = check_source(&host, &home, 1024, 100)
            .unwrap_err()
            .to_string();
        assert!(message.contains("too large"), "{message}");
        assert!(message.contains("cache"), "{message}");
        let err = check_source(&host, &home, u64::MAX, 1).unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
        Ok(())
    }

    #[test]
    fn check_source_excludes_like_tar() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("cache"))?;
        fs::create_dir_all(source.join("vendor/cache"))?;
        fs::write(source.join("cache/blob"), vec![0u8; 4096])?;
        fs::write(source.join("vendor/cache/blob"), vec![0u8; 4096])?;
        fs::write(source.join("main.rs"), "fn main() {}")?;

        // a bare name matches at any depth; `./name` and `a/b` match as tar does
        for excludes in [
            vec!["cache"],
            vec!["./cache", "vendor/cache"],
            vec!["cache/blob"],
            vec!["*/blob", "blob"],
        ] {
            let host = source_host(&source, &excludes)?;
            check_source(&host, &home, 1024, 100)
                .map_err(|err| err!("exclude {excludes:?} was not honored: {err}"))?;
        }
        // braces are literal for tar, so this excludes nothing
        let host = source_host(&source, &["{cache,vendor}"])?;
        assert!(check_source(&host, &home, 1024, 100).is_err());
        // `./cache` is anchored at the source, so the nested copy still counts
        let host = source_host(&source, &["./cache"])?;
        assert!(check_source(&host, &home, 1024, 100).is_err());
        Ok(())
    }

    #[test]
    fn archive_command_asks_only_macos_tar_to_leave_out_attributes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let archive = temp.path().join("source.tar.gz");
        let mut host = source_host(temp.path(), &["*.log"])?;
        host.copy_links = true;
        let command = archive_command(Path::new("tar"), &host, temp.path(), &archive);
        let command = command.as_std();

        let mut expected = vec!["-czf".into(), archive.into_os_string()];
        if cfg!(target_os = "macos") {
            expected.push("--no-xattrs".into());
        }
        expected.push("-h".into());
        assert!(host.exclude.iter().any(|i| i == "*.log"));
        for exclude in &host.exclude {
            expected.push(format!("--exclude={exclude}").into());
        }
        expected.extend(["-C".into(), temp.path().into(), ".".into()]);
        assert_eq!(command.get_args().collect::<Vec<_>>(), expected);

        let copyfile_disabled = command
            .get_envs()
            .any(|(name, value)| name == "COPYFILE_DISABLE" && value.is_some());
        assert_eq!(copyfile_disabled, cfg!(target_os = "macos"));
        Ok(())
    }

    /// macOS tar stores a file's extended attributes as pax headers and again
    /// as an AppleDouble `._<name>` member unless it is told not to.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn the_source_archive_holds_no_extended_attributes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir_all(&source)?;
        fs::write(source.join("mise.toml"), "[tools]\n")?;
        let attribute = "dev.jdx.mise.upload-test";
        let status = std::process::Command::new("/usr/bin/xattr")
            .args(["-w", attribute, "1"])
            .arg(source.join("mise.toml"))
            .status()?;
        assert!(status.success(), "xattr failed with {status}");

        // the system tar is the one that stores them, whichever is on PATH
        let archive = temp.path().join("source.tar.gz");
        let host = source_host(&source, &[])?;
        let status = archive_command(Path::new("/usr/bin/tar"), &host, &source, &archive)
            .status()
            .await?;
        assert!(status.success(), "tar failed with {status}");

        let unpacked = std::process::Command::new("/usr/bin/gzip")
            .arg("-dc")
            .arg(&archive)
            .output()?;
        assert!(unpacked.status.success());
        let holds = |text: &str| {
            unpacked
                .stdout
                .windows(text.len())
                .any(|window| window == text.as_bytes())
        };
        assert!(holds("./mise.toml"));
        assert!(!holds("LIBARCHIVE.xattr"), "a pax header was archived");
        assert!(!holds("._mise.toml"), "an AppleDouble member was archived");
        assert!(!holds(attribute));
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn check_source_counts_linked_directories_the_archive_will_hold() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let source = temp.path().join("source");
        let shared = temp.path().join("shared");
        fs::create_dir_all(&source)?;
        fs::create_dir_all(&shared)?;
        fs::write(shared.join("blob"), vec![0u8; 4096])?;
        fs::write(source.join("main.rs"), "fn main() {}")?;
        symlink(&shared, source.join("shared"))?;

        // an ordinary link is archived as a link
        let host = source_host(&source, &[])?;
        check_source(&host, &home, 1024, 100)?;

        let mut host = source_host(&source, &[])?;
        host.copy_link = vec![PathBuf::from("shared")];
        let message = check_source(&host, &home, 1024, 100)
            .unwrap_err()
            .to_string();
        assert!(message.contains("shared"), "{message}");

        let mut host = source_host(&source, &[])?;
        host.copy_links = true;
        assert!(check_source(&host, &home, 1024, 100).is_err());

        // an exclude of the selected link itself skips it
        let mut host = source_host(&source, &["shared"])?;
        host.copy_link = vec![PathBuf::from("shared")];
        check_source(&host, &home, 1024, 100)?;

        // an exclude still applies to the copied directory
        let mut host = source_host(&source, &["shared"])?;
        host.copy_links = true;
        check_source(&host, &home, 1024, 100)?;

        // a linked file counts too, in place of the link itself
        fs::write(temp.path().join("big.bin"), vec![0u8; 4096])?;
        symlink(temp.path().join("big.bin"), source.join("big"))?;
        // main.rs and the big link are two files; the target replaces the link
        let mut host = source_host(&source, &["shared"])?;
        host.copy_link = vec![PathBuf::from("big")];
        check_source(&host, &home, 1 << 20, 2)?;
        let mut host = source_host(&source, &["shared"])?;
        host.copy_link = vec![PathBuf::from("big")];
        let message = check_source(&host, &home, 1024, 100)
            .unwrap_err()
            .to_string();
        assert!(message.contains("big"), "{message}");

        // an excluded broken link is not an error
        symlink(temp.path().join("missing"), source.join("dead"))?;
        let mut host = source_host(&source, &["shared", "big", "dead"])?;
        host.copy_links = true;
        check_source(&host, &home, 1 << 20, 100)?;
        let mut host = source_host(&source, &["shared", "big"])?;
        host.copy_links = true;
        assert!(check_source(&host, &home, 1 << 20, 100).is_err());
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn materializes_only_the_selected_link() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let staged = temp.path().join("staged");
        let shared = temp.path().join("shared");
        fs::create_dir_all(shared.join("nested"))?;
        fs::write(shared.join("module.toml"), "module")?;
        symlink("../module.toml", shared.join("nested/module-link"))?;
        fs::create_dir_all(&source)?;
        symlink(&shared, source.join("shared"))?;

        fs::create_dir(&staged)?;
        mise_util::file::copy_dir_all_preserve_symlinks(&source, &staged)?;
        materialize_link(&source, &staged, Path::new("shared"))?;

        assert!(staged.join("shared").is_dir());
        assert!(!staged.join("shared").is_symlink());
        assert_eq!(
            fs::read_to_string(staged.join("shared/module.toml"))?,
            "module"
        );
        assert_eq!(
            fs::read_link(staged.join("shared/nested/module-link"))?,
            Path::new("../module.toml")
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn validates_copy_link_paths() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir(&source)?;
        fs::write(temp.path().join("target"), "target")?;
        fs::write(source.join("regular"), "regular")?;
        symlink(temp.path().join("target"), source.join("link"))?;
        symlink("missing", source.join("dangling"))?;

        assert!(validate_copy_link(&source, Path::new("link")).is_ok());
        assert!(validate_copy_link(&source, Path::new("regular")).is_err());
        assert!(validate_copy_link(&source, Path::new("dangling")).is_err());
        assert!(validate_copy_link(&source, Path::new("../target")).is_err());
        assert!(validate_copy_link(&source, &temp.path().join("target")).is_err());
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn rejects_copy_link_below_symlinked_parent() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let outside = temp.path().join("outside");
        fs::create_dir(&source)?;
        fs::create_dir(&outside)?;
        fs::write(temp.path().join("target"), "target")?;
        symlink(temp.path().join("target"), outside.join("child-link"))?;
        symlink(&outside, source.join("linked-parent"))?;

        let error = validate_copy_link(&source, Path::new("linked-parent/child-link"))
            .expect_err("a selected link below a symlinked parent must be rejected");
        assert!(error.to_string().contains("nested below a symbolic link"));
        assert!(outside.join("child-link").is_symlink());
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn rejects_symlinked_parent_introduced_in_staging() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let staged = temp.path().join("staged");
        let outside = temp.path().join("outside");
        fs::create_dir_all(source.join("parent"))?;
        fs::create_dir(&staged)?;
        fs::create_dir(&outside)?;
        fs::write(temp.path().join("target"), "target")?;
        symlink(temp.path().join("target"), source.join("parent/link"))?;
        symlink(temp.path().join("target"), outside.join("link"))?;
        symlink(&outside, staged.join("parent"))?;

        let error = materialize_link(&source, &staged, Path::new("parent/link"))
            .expect_err("a symlinked parent introduced in staging must be rejected");
        assert!(error.to_string().contains("staged copy_link is unsafe"));
        assert!(outside.join("link").is_symlink());
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn materializes_link_below_read_only_directory() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let staged = temp.path().join("staged");
        let parent = source.join("read-only");
        fs::create_dir_all(&parent)?;
        fs::write(temp.path().join("target"), "target")?;
        symlink(temp.path().join("target"), parent.join("link"))?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o555))?;

        fs::create_dir(&staged)?;
        mise_util::file::copy_dir_all_preserve_symlinks(&source, &staged)?;
        materialize_link(&source, &staged, Path::new("read-only/link"))?;

        assert_eq!(fs::read_to_string(staged.join("read-only/link"))?, "target");
        assert_eq!(
            fs::metadata(staged.join("read-only"))?.permissions().mode() & 0o777,
            0o555
        );
        // Otherwise `TempDir` can't delete them.
        for dir in [parent, staged.join("read-only")] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn makes_a_read_only_directory_writable_and_restores_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("read-only");
        fs::create_dir(&dir)?;
        let mut read_only = fs::metadata(&dir)?.permissions();
        read_only.set_readonly(true);
        fs::set_permissions(&dir, read_only)?;

        let original = make_directory_writable(&dir)?.expect("a read-only directory changes");
        assert!(original.readonly());
        assert!(!fs::metadata(&dir)?.permissions().readonly());
        assert!(make_directory_writable(&dir)?.is_none());

        fs::set_permissions(&dir, original)?;
        assert!(fs::metadata(&dir)?.permissions().readonly());
        // Leave it removable for the temporary directory's cleanup.
        make_directory_writable(&dir)?;
        Ok(())
    }

    /// A staged tree can nest past MAX_PATH; std's own calls handle that, so this must too.
    #[test]
    #[cfg(windows)]
    fn makes_a_read_only_directory_writable_past_max_path() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = (0..6).fold(temp.path().to_path_buf(), |p, i| {
            p.join(format!("{i}-{}", "d".repeat(50)))
        });
        assert!(dir.as_os_str().len() > 260, "{}", dir.display());
        fs::create_dir_all(&dir)?;
        let mut read_only = fs::metadata(&dir)?.permissions();
        read_only.set_readonly(true);
        fs::set_permissions(&dir, read_only)?;

        assert!(make_directory_writable(&dir)?.is_some());
        assert!(!fs::metadata(&dir)?.permissions().readonly());
        Ok(())
    }

    #[test]
    fn dedupes_normalized_copy_link_paths() {
        assert_eq!(
            dedupe_paths(vec![
                PathBuf::from("shared/link"),
                PathBuf::from("./shared/link")
            ]),
            vec![PathBuf::from("shared/link")]
        );
    }

    #[test]
    fn vars_keep_toml_datetimes_as_text() {
        let table: toml::Table =
            toml::from_str("day = 2026-11-28\nlist = [1, { at = 07:30:00 }]").unwrap();
        let json = toml_to_json(toml::Value::Table(table));
        assert_eq!(
            json,
            serde_json::json!({ "day": "2026-11-28", "list": [1, { "at": "07:30:00" }] })
        );
    }

    #[test]
    fn parses_ad_hoc_destinations() {
        let source = std::env::current_dir().unwrap();
        let host = ad_hoc_host("ubuntu@example.com", source, &[]).unwrap();
        assert_eq!(host.user.as_deref(), Some("ubuntu"));
        assert_eq!(host.host, "example.com");
        assert_eq!(host.destination(), "ubuntu@example.com");
        assert!(ad_hoc_host("-oProxyCommand=bad", std::env::current_dir().unwrap(), &[]).is_err());
    }

    #[test]
    fn ssh_config_must_be_a_readable_name() {
        let temp = tempfile::tempdir().unwrap();
        let mut host = ad_hoc_host("devbox", temp.path().into(), &[]).unwrap();
        let config = temp.path().join("config");
        host.ssh_config = Some(config.clone());
        assert!(host.validate().is_err());
        fs::write(&config, "").unwrap();
        host.validate().unwrap();
        host.ssh_config = Some(temp.path().into());
        assert!(host.validate().is_err());
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let config = temp.path().join(std::ffi::OsStr::from_bytes(b"conf\xff"));
            fs::write(&config, "").unwrap();
            host.ssh_config = Some(config);
            let error = format!("{:#}", host.validate().unwrap_err());
            assert!(error.contains("not valid UTF-8"), "{error}");
        }
    }

    #[test]
    fn git_onboarding_ignores_archive_source_but_validates_ssh() {
        let temp = tempfile::tempdir().unwrap();
        let mut host = ad_hoc_host("devbox", temp.path().into(), &[]).unwrap();
        host.source = temp.path().join("absent");
        host.copy_link.push(PathBuf::from("absent-link"));
        assert!(host.apply_overrides(&RemoteOverrides::default()).is_err());
        let overrides = RemoteOverrides {
            from_git: true,
            ..Default::default()
        };
        host.apply_overrides(&overrides).unwrap();
        host.port = Some(0);
        assert!(host.apply_overrides(&overrides).is_err());
    }

    #[test]
    fn validates_remote_staging_paths() {
        assert!(validate_staging_path("/tmp/mise-bootstrap.abc123").is_ok());
        assert!(validate_staging_path("/tmp/mise-bootstrap.").is_err());
        assert!(validate_staging_path("/tmp/other").is_err());
        assert!(validate_staging_path("/tmp/mise-bootstrap.a b").is_err());
        assert!(validate_staging_path("/tmp/mise-bootstrap.Ab-1_2.x").is_ok());
        // ssh expands these in a forwarded socket path, the shell in commands.
        for suffix in [
            "${GITHUB_TOKEN}",
            "$HOME",
            "%d",
            "a%%b",
            "a:b",
            "a\\b",
            "[a]",
            "a/../b",
            "a\nb",
            "a;b",
            "a'b",
        ] {
            let path = format!("/tmp/mise-bootstrap.{suffix}");
            assert!(validate_staging_path(&path).is_err(), "{path:?}");
        }
    }

    /// Runs the real script: the staging directory, which is the working
    /// directory of every hook and task, must be private to the SSH user.
    #[test]
    #[cfg(unix)]
    fn staging_directory_is_private_to_the_ssh_user() -> Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let output = Command::new("sh")
            .arg("-c")
            .arg(staging_creation_script())
            .output()?;
        assert!(output.status.success(), "{}", combined_output(&output));
        let staging = String::from_utf8(output.stdout)?.trim().to_string();
        validate_staging_path(&staging)?;
        let metadata = fs::metadata(&staging);
        fs::remove_dir(&staging)?;
        let metadata = metadata?;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        let own = tempfile::NamedTempFile::new()?;
        assert_eq!(metadata.uid(), own.as_file().metadata()?.uid());
        Ok(())
    }

    /// Whatever ends the connection ends the input, and `caffeinate` with it.
    #[cfg(target_os = "macos")]
    #[test]
    fn keeping_a_mac_awake_ends_with_its_input() -> Result<()> {
        let mut child = std::process::Command::new(KEEP_AWAKE_ARGV[0])
            .args(&KEEP_AWAKE_ARGV[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().unwrap();
        std::io::Write::write_all(&mut stdin, b"\n")?;
        assert!(child.try_wait()?.is_none());
        drop(stdin);
        // the shell holds stdout too, so its end means neither is left
        let output = child.wait_with_output()?;
        assert!(output.status.success());
        Ok(())
    }

    /// An input that stays open but sends nothing, as after a connection broke
    /// unnoticed, ends it too.
    #[cfg(target_os = "macos")]
    #[test]
    fn keeping_a_mac_awake_ends_without_lines() -> Result<()> {
        let mut argv = KEEP_AWAKE_ARGV.to_vec();
        let script = argv.pop().unwrap().replace("-t 120", "-t 1");
        let mut child = std::process::Command::new(argv[0])
            .args(&argv[1..])
            .arg(&script)
            .stdin(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take();
        assert!(child.wait()?.success());
        drop(stdin);
        Ok(())
    }

    #[test]
    fn staging_output_names_the_os_and_the_directory() {
        let path = "/tmp/mise-bootstrap.x";
        assert_eq!(parse_staging(&format!("Darwin\n{path}\n")), (true, path));
        assert_eq!(
            parse_staging(&format!("welcome\nDarwin\n{path}\n")),
            (true, path)
        );
        assert_eq!(parse_staging(&format!("Linux\n{path}\n")), (false, path));
        assert_eq!(parse_staging(&format!("{path}\n")), (false, path));
        assert_eq!(parse_staging(""), (false, ""));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hold_keeps_sending_lines() -> Result<()> {
        let child = tokio::process::Command::new("sh")
            .args(["-c", "read -r a && read -r b && read -r c"])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        // it exits by itself only after three lines
        let status = hold(child, std::time::Duration::from_millis(10)).await?;
        assert!(status.success());
        Ok(())
    }

    #[test]
    fn normalizes_platform_names() {
        assert_eq!(normalize_os("Darwin"), "macos");
        assert_eq!(normalize_arch("amd64"), "x86_64");
        assert_eq!(normalize_arch("arm64"), "aarch64");
    }

    #[test]
    fn provisioning_override_replaces_inventory_strategy() {
        let mut host = ad_hoc_host("example.com", std::env::current_dir().unwrap(), &[]).unwrap();
        host.remote_mise = Some("mise".to_string());
        host.apply_overrides(&RemoteOverrides {
            mise_bin: Some(std::env::current_exe().unwrap()),
            ..Default::default()
        })
        .unwrap();
        assert!(host.mise_bin.is_some());
        assert!(host.remote_mise.is_none());
        assert!(host.bootstrap_command.is_none());

        host.bootstrap_command = Some("install-mise".to_string());
        assert!(host.validate().is_err());
    }

    #[test]
    fn parses_install_mise_as_a_flag_or_a_path() {
        let enabled: RemoteTomlConfig = toml::from_str("install_mise = true").unwrap();
        assert_eq!(
            enabled.install_mise.unwrap().path().as_deref(),
            Some(DEFAULT_INSTALL_MISE_PATH)
        );
        let disabled: RemoteTomlConfig = toml::from_str("install_mise = false").unwrap();
        assert!(disabled.install_mise.unwrap().path().is_none());
        let path: RemoteTomlConfig =
            toml::from_str(r#"install_mise = "/usr/local/bin/mise""#).unwrap();
        assert_eq!(
            path.install_mise.unwrap().path().as_deref(),
            Some("/usr/local/bin/mise")
        );
    }

    #[test]
    fn validates_install_mise_paths() {
        assert!(validate_install_mise_path("~/.local/bin/mise").is_ok());
        assert!(validate_install_mise_path("/usr/local/bin/mise").is_ok());
        assert!(validate_install_mise_path("bin/mise").is_err());
        assert!(validate_install_mise_path("./mise").is_err());
        assert!(validate_install_mise_path("~/bin/../../mise").is_err());
        assert!(validate_install_mise_path("~/.local/bin/").is_err());
        assert!(validate_install_mise_path("~/").is_err());
        assert!(validate_install_mise_path("/usr/local/bin/mise\nrm -rf /").is_err());
        assert!(validate_install_mise_path("").is_err());
    }

    #[test]
    fn install_mise_composes_only_with_an_uploaded_binary() {
        let mut host = ad_hoc_host("example.com", std::env::current_dir().unwrap(), &[]).unwrap();
        host.install_mise = Some(DEFAULT_INSTALL_MISE_PATH.to_string());
        host.validate().unwrap();

        host.mise_bin = Some(std::env::current_exe().unwrap());
        host.validate().unwrap();

        host.mise_bin = None;
        host.remote_mise = Some("mise".to_string());
        assert!(host.validate().is_err());

        host.remote_mise = None;
        host.bootstrap_command = Some("curl https://mise.run | sh".to_string());
        assert!(host.validate().is_err());
    }

    #[test]
    fn install_mise_overrides_replace_and_clear_the_configured_path() {
        let mut host = ad_hoc_host("example.com", std::env::current_dir().unwrap(), &[]).unwrap();
        host.install_mise = Some(DEFAULT_INSTALL_MISE_PATH.to_string());
        host.apply_overrides(&RemoteOverrides {
            install_mise: Some("/usr/local/bin/mise".to_string()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(host.install_mise.as_deref(), Some("/usr/local/bin/mise"));

        host.apply_overrides(&RemoteOverrides {
            no_install_mise: true,
            ..Default::default()
        })
        .unwrap();
        assert!(host.install_mise.is_none());

        host.install_mise = Some(DEFAULT_INSTALL_MISE_PATH.to_string());
        host.apply_overrides(&RemoteOverrides {
            remote_mise: Some("mise".to_string()),
            ..Default::default()
        })
        .unwrap();
        assert!(host.install_mise.is_none());
        assert_eq!(host.remote_mise.as_deref(), Some("mise"));

        host.apply_overrides(&RemoteOverrides {
            install_mise: Some(DEFAULT_INSTALL_MISE_PATH.to_string()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            host.install_mise.as_deref(),
            Some(DEFAULT_INSTALL_MISE_PATH)
        );
        assert!(host.remote_mise.is_none());

        host.bootstrap_command = Some("curl https://mise.run | sh".to_string());
        host.install_mise = None;
        host.apply_overrides(&RemoteOverrides {
            install_mise: Some(DEFAULT_INSTALL_MISE_PATH.to_string()),
            ..Default::default()
        })
        .unwrap();
        assert!(host.bootstrap_command.is_none());
    }

    /// Runs the real script rather than asserting on its text, so the install,
    /// replace, and refuse-a-directory paths are covered end to end.
    #[test]
    #[cfg(unix)]
    fn install_script_installs_replaces_and_refuses_a_directory() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("bin");
        let target = directory.join("mise");
        let payload = temp.path().join("payload");
        let install = |target: &Path, contents: &str| -> Result<Output> {
            fs::write(&payload, contents)?;
            Ok(Command::new("sh")
                .arg("-c")
                .arg(install_mise_script(
                    target.to_str().expect("a utf-8 temporary path"),
                ))
                .stdin(Stdio::from(File::open(&payload)?))
                .output()?)
        };

        // `sh -n` parses every branch, including the post-rename guard that a
        // deterministic test cannot reach.
        let script = install_mise_script(target.to_str().expect("a utf-8 temporary path"));
        assert!(
            Command::new("sh")
                .args(["-n", "-c", &script])
                .output()?
                .status
                .success()
        );

        assert!(install(&target, "first")?.status.success());
        assert_eq!(fs::read_to_string(&target)?, "first");
        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o755);

        assert!(install(&target, "second")?.status.success());
        assert_eq!(fs::read_to_string(&target)?, "second");
        assert_eq!(fs::read_dir(&directory)?.count(), 1);

        let occupied = directory.join("occupied");
        fs::create_dir(&occupied)?;
        let refused = install(&occupied, "third")?;
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("is a directory"));
        assert_eq!(fs::read_dir(&occupied)?.count(), 0);
        Ok(())
    }

    #[test]
    fn install_script_quotes_the_target_and_renames_into_place() {
        let script = install_mise_script("/home/deploy dir/.local/bin/mise");
        assert!(script.contains("target='/home/deploy dir/.local/bin/mise'"));
        assert!(script.contains("directory='/home/deploy dir/.local/bin'"));
        assert!(script.contains(r#"staging=$(mktemp -d "$directory/.mise-install.XXXXXXXXXX")"#));
        assert!(script.contains(r#"if [ -d "$target" ]; then"#));
        assert_eq!(remote_parent_directory("/mise"), "/");
        assert!(script.contains(r#"mv -f "$temporary" "$target""#));
    }

    #[test]
    fn reads_dynamic_loader_from_elf() {
        let interpreter = b"/lib64/ld-linux-x86-64.so.2\0";
        let mut elf = vec![0_u8; 256];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[32..40].copy_from_slice(&64_u64.to_le_bytes());
        elf[54..56].copy_from_slice(&56_u16.to_le_bytes());
        elf[56..58].copy_from_slice(&1_u16.to_le_bytes());
        elf[64..68].copy_from_slice(&3_u32.to_le_bytes());
        elf[72..80].copy_from_slice(&128_u64.to_le_bytes());
        elf[96..104].copy_from_slice(&(interpreter.len() as u64).to_le_bytes());
        elf[128..128 + interpreter.len()].copy_from_slice(interpreter);
        assert_eq!(
            elf_interpreter(&elf).unwrap().as_deref(),
            Some("/lib64/ld-linux-x86-64.so.2")
        );
        elf[64..68].copy_from_slice(&1_u32.to_le_bytes());
        assert_eq!(elf_interpreter(&elf).unwrap(), None);
    }

    #[test]
    fn identifies_libc_flavors_without_assuming_binary_requirements() {
        assert_eq!(
            parse_libc_flavor("ld.so (Debian GLIBC 2.36) stable release version 2.36."),
            Some(LibcFlavor::Glibc)
        );
        assert_eq!(
            parse_libc_flavor("musl libc\nVersion 1.2.5"),
            Some(LibcFlavor::Musl)
        );
        assert_eq!(parse_libc_flavor("unknown loader"), None);
    }

    #[test]
    fn maps_every_supported_remote_release_target() {
        let version = MISE_VERSION.as_str();
        assert_eq!(
            release_asset_name("linux", "x86_64", Some(LibcFlavor::Glibc)).unwrap(),
            format!("mise-v{version}-linux-x64")
        );
        assert_eq!(
            release_asset_name("linux", "x86_64", Some(LibcFlavor::Musl)).unwrap(),
            format!("mise-v{version}-linux-x64-musl")
        );
        assert_eq!(
            release_asset_name("linux", "aarch64", Some(LibcFlavor::Glibc)).unwrap(),
            format!("mise-v{version}-linux-arm64")
        );
        assert_eq!(
            release_asset_name("linux", "aarch64", Some(LibcFlavor::Musl)).unwrap(),
            format!("mise-v{version}-linux-arm64-musl")
        );
        assert_eq!(
            release_asset_name("linux", "armv7", Some(LibcFlavor::Glibc)).unwrap(),
            format!("mise-v{version}-linux-armv7")
        );
        assert_eq!(
            release_asset_name("linux", "armv7", Some(LibcFlavor::Musl)).unwrap(),
            format!("mise-v{version}-linux-armv7-musl")
        );
        assert_eq!(
            release_asset_name("macos", "x86_64", None).unwrap(),
            format!("mise-v{version}-macos-x64")
        );
        assert_eq!(
            release_asset_name("macos", "aarch64", None).unwrap(),
            format!("mise-v{version}-macos-arm64")
        );
        assert!(release_asset_name("linux", "riscv64", Some(LibcFlavor::Glibc)).is_err());
        assert_eq!(
            release_asset_name("freebsd", "x86_64", None).unwrap(),
            format!("mise-v{version}-freebsd-x64")
        );
        assert!(release_asset_name("freebsd", "aarch64", None).is_err());
        assert!(release_asset_name("freebsd", "x86_64", Some(LibcFlavor::Glibc)).is_err());
        assert!(release_asset_name("linux", "x86_64", None).is_err());
    }

    #[test]
    fn maps_official_local_release_executables_for_provenance() {
        let version = MISE_VERSION.as_str();
        assert_eq!(
            official_release_assets("windows", "x86_64").unwrap(),
            vec![format!("mise-v{version}-windows-x64.exe")]
        );
        assert_eq!(
            official_release_assets("windows", "aarch64").unwrap(),
            vec![format!("mise-v{version}-windows-arm64.exe")]
        );
        assert!(official_release_assets("windows", "x86").is_err());
    }

    #[test]
    fn parses_remote_release_platforms_and_requires_linux_libc() {
        assert_eq!(
            parse_remote_platform("Linux\nx86_64\nglibc\n").unwrap(),
            RemotePlatform {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                libc: Some(LibcFlavor::Glibc),
            }
        );
        assert_eq!(
            parse_remote_platform("linux\naarch64\nmusl\n").unwrap(),
            RemotePlatform {
                os: "linux".to_string(),
                arch: "aarch64".to_string(),
                libc: Some(LibcFlavor::Musl),
            }
        );
        assert_eq!(
            parse_remote_platform("Darwin\narm64\nnone\n").unwrap(),
            RemotePlatform {
                os: "macos".to_string(),
                arch: "aarch64".to_string(),
                libc: None,
            }
        );
        assert!(parse_remote_platform("Linux\nx86_64\nunknown\n").is_err());
        assert_eq!(
            parse_remote_platform("FreeBSD\namd64\nnone\n").unwrap(),
            RemotePlatform {
                os: "freebsd".to_string(),
                arch: "x86_64".to_string(),
                libc: None,
            }
        );
        assert!(parse_remote_platform("Linux\nx86_64\n").is_err());
        assert!(parse_remote_platform("Darwin\narm64\nnone\nextra\n").is_err());
    }

    #[test]
    fn verifies_real_signed_release_manifest_before_lookup() {
        let contents = include_str!("remote_testdata/mise-v2026.8.1-SHASUMS256.txt");
        let signature = include_str!("remote_testdata/mise-v2026.8.1-SHASUMS256.txt.minisig");
        let manifest = ReleaseManifest::verified(contents, signature).unwrap();
        assert_eq!(
            manifest.checksum("mise-v2026.8.1-linux-x64-musl").unwrap(),
            "522fd15a3b0748d8a240bdf06cd45f679f759a097e2f49b436363e92c48fdbdc"
        );
        assert!(manifest.checksum("missing-asset").is_err());

        let tampered = contents.replacen("522fd15", "022fd15", 1);
        assert!(ReleaseManifest::verified(&tampered, signature).is_err());
    }

    #[test]
    fn compares_required_glibc_symbol_versions_with_remote_runtime() {
        assert_eq!(
            max_required_glibc_version(b"GLIBC_PRIVATE\0GLIBC_2.3.4\0GLIBC_2.17\0GLIBC_2.34\0"),
            Some(AbiVersion(vec![2, 34]))
        );
        assert_eq!(
            parse_glibc_runtime_version(
                "ld.so (Debian GLIBC 2.36-9+deb12u13) stable release version 2.36"
            ),
            Some(AbiVersion(vec![2, 36]))
        );
        assert_eq!(
            parse_glibc_runtime_version("ldd (GNU libc) 2.17"),
            Some(AbiVersion(vec![2, 17]))
        );
        assert!(AbiVersion(vec![2, 17]) < AbiVersion(vec![2, 34]));
    }

    #[test]
    fn compares_musl_loader_versions() {
        assert_eq!(
            parse_musl_runtime_version("musl libc (x86_64)\nVersion 1.2.5\nDynamic Program Loader"),
            Some(AbiVersion(vec![1, 2, 5]))
        );
        assert_eq!(
            parse_musl_runtime_version("musl libc\nversion: 1.1.24\n"),
            Some(AbiVersion(vec![1, 1, 24]))
        );
        assert!(parse_musl_runtime_version("musl libc (x86_64)").is_none());
        assert!(AbiVersion(vec![1, 2, 4]) < AbiVersion(vec![1, 2, 5]));
    }

    #[test]
    fn accepts_quoted_absolute_remote_paths() {
        assert_eq!(
            validated_remote_command_output("/tmp/mise install/bin/mise\n").unwrap(),
            "/tmp/mise install/bin/mise"
        );
        assert!(validated_remote_command("relative/mise").is_err());
        assert!(validated_remote_command("/tmp/mise\nother").is_err());
        assert!(validate_remote_executable("/tmp/mise install/bin/mise").is_ok());
        assert!(validate_remote_executable("./bin with space/mise").is_ok());
        assert!(validate_remote_executable("mise command").is_err());
        assert!(validate_remote_executable("/tmp/mise\ncommand").is_err());
        assert!(validate_remote_executable("-mise").is_err());
    }

    #[test]
    fn snapshots_the_same_candidate_scopes_before_and_after_installation() {
        let union = remote_mise_candidate_union_script();
        let lookup = remote_mise_candidates_script();
        assert!(union.starts_with("{\n"));
        assert!(union.contains(lookup));
        assert!(union.contains(&shell_words::join(["sh", "-lc", lookup])));
    }

    #[test]
    fn resolves_relative_remote_mise_inside_staged_project() {
        let project = "/tmp/mise-bootstrap.abc/project";
        assert_eq!(
            resolve_remote_mise_path("./bin/mise", project, None).unwrap(),
            "/tmp/mise-bootstrap.abc/project/bin/mise"
        );
        assert_eq!(
            resolve_remote_mise_path("bin/../tools/mise", project, None).unwrap(),
            "/tmp/mise-bootstrap.abc/project/tools/mise"
        );
        assert_eq!(
            resolve_remote_mise_path("~/.local/bin/mise", project, Some("/home/test user"))
                .unwrap(),
            "/home/test user/.local/bin/mise"
        );
        assert_eq!(
            resolve_remote_mise_path("/opt/mise/bin/mise", project, None).unwrap(),
            "/opt/mise/bin/mise"
        );
        assert!(resolve_remote_mise_path("../mise", project, None).is_err());
        assert!(resolve_remote_mise_path("bin/../../mise", project, None).is_err());
        assert!(resolve_remote_mise_path("~/mise", project, None).is_err());
    }

    #[test]
    fn selects_new_changed_or_matching_bootstrapped_mise() {
        let identity = |version: &str, checksum: &str| {
            Some(RemoteMiseIdentity {
                version: version.to_string(),
                fingerprint: checksum.to_string(),
            })
        };
        let old = "/opt/old/mise".to_string();
        let installed = "/opt/new/mise".to_string();
        let before = vec![old.clone()];
        let before_identities = IndexMap::from([(old.clone(), identity("1.0.0", "100 10"))]);
        let after = vec![old.clone(), installed.clone()];
        let after_identities = IndexMap::from([
            (old.clone(), identity("1.0.0", "100 10")),
            (installed.clone(), identity("2.0.0", "200 20")),
        ]);
        assert_eq!(
            select_bootstrapped_mise(&before, &before_identities, &after, &after_identities)
                .unwrap(),
            installed
        );

        let after = vec![old.clone()];
        let changed = IndexMap::from([(old.clone(), identity("1.0.0", "300 30"))]);
        assert_eq!(
            select_bootstrapped_mise(&before, &before_identities, &after, &changed).unwrap(),
            old
        );

        let stale = "/opt/stale/mise".to_string();
        let overwritten = "/opt/overwritten/mise".to_string();
        let same_paths = vec![stale.clone(), overwritten.clone()];
        let before_same_version = IndexMap::from([
            (stale.clone(), identity("1.0.0", "100 10")),
            (overwritten.clone(), identity("2.0.0", "200 20")),
        ]);
        let after_same_version = IndexMap::from([
            (stale, identity("1.0.0", "100 10")),
            (overwritten.clone(), identity("2.0.0", "300 30")),
        ]);
        assert_eq!(
            select_bootstrapped_mise(
                &same_paths,
                &before_same_version,
                &same_paths,
                &after_same_version,
            )
            .unwrap(),
            overwritten
        );

        let current = "/opt/current/mise".to_string();
        let candidates = vec!["/opt/stale/mise".to_string(), current.clone()];
        let identities = IndexMap::from([
            (candidates[0].clone(), identity("0.0.1", "100 10")),
            (
                current.clone(),
                identity(&format!("{} linux-x64", MISE_VERSION.as_str()), "200 20"),
            ),
        ]);
        assert_eq!(
            select_bootstrapped_mise(&candidates, &identities, &candidates, &identities).unwrap(),
            current
        );
    }

    #[test]
    fn rejects_ambiguous_bootstrapped_mise_candidates() {
        let candidates = vec!["/opt/one/mise".to_string(), "/opt/two/mise".to_string()];
        let identities = IndexMap::from([
            (
                candidates[0].clone(),
                Some(RemoteMiseIdentity {
                    version: "1.0.0".to_string(),
                    fingerprint: "100 10".to_string(),
                }),
            ),
            (
                candidates[1].clone(),
                Some(RemoteMiseIdentity {
                    version: "2.0.0".to_string(),
                    fingerprint: "200 20".to_string(),
                }),
            ),
        ]);
        assert!(
            select_bootstrapped_mise(&candidates, &identities, &candidates, &identities).is_err()
        );
        let current_version = format!("{} linux-x64", MISE_VERSION.as_str());
        let matching_identities = IndexMap::from([
            (
                candidates[0].clone(),
                Some(RemoteMiseIdentity {
                    version: current_version.clone(),
                    fingerprint: "100 10".to_string(),
                }),
            ),
            (
                candidates[1].clone(),
                Some(RemoteMiseIdentity {
                    version: current_version,
                    fingerprint: "200 20".to_string(),
                }),
            ),
        ]);
        assert!(
            select_bootstrapped_mise(
                &candidates,
                &matching_identities,
                &candidates,
                &matching_identities,
            )
            .unwrap_err()
            .to_string()
            .contains("multiple version-matching mise executables")
        );
        assert!(parse_remote_mise_candidates("/opt/mise").is_err());
        assert_eq!(
            parse_remote_mise_candidates("/opt/one\0/opt/one\0/opt/two\0").unwrap(),
            vec!["/opt/one".to_string(), "/opt/two".to_string()]
        );
    }
}
