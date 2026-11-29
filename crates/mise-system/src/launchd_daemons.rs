//! macOS system LaunchDaemons for `[bootstrap.macos.launchd.daemons]`.
//!
//! Each entry is rendered to `/Library/LaunchDaemons/dev.mise.<name>.plist`,
//! owned by `root:wheel` with mode `0644`, and loaded into the system domain
//! with `launchctl bootstrap system <plist>`, so it runs at boot without a
//! login. launchd refuses a daemon plist that anyone but root can write.
//!
//! The plist goes through the privileged helper `[bootstrap.files]` uses, and
//! `launchctl` runs elevated, only when something has to change: a loaded
//! daemon whose plist matches is left alone. launchd reads a plist only when a
//! job is loaded, so before a loaded daemon's plist changes, the job is
//! booted out and waited for; the new plist is then bootstrapped.

use std::path::PathBuf;
use std::time::Duration;

use eyre::{Result, bail};
use plist::{Dictionary, Value};

pub use mise_config::launchd::LaunchdDaemonTomlConfig;

use crate::launchd::{self, LaunchdRequest};
use crate::managed_files::SystemFile;
use crate::resources::ResourceAction;

/// Where launchd reads system daemons from.
pub const LAUNCH_DAEMONS_DIR: &str = "/Library/LaunchDaemons";

const PLIST_OWNER: &str = "root";
const PLIST_GROUP: &str = "wheel";
const PLIST_MODE: u32 = 0o644;

/// How long to wait for `launchctl bootout` to finish: it returns before the
/// job is gone, and bootstrapping the same label before then fails.
const BOOTOUT_TIMEOUT: Duration = Duration::from_secs(10);
const BOOTOUT_POLL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, PartialEq)]
pub struct LaunchdDaemonRequest {
    /// The keys a daemon shares with an agent, named and labeled the same way.
    pub job: LaunchdRequest,
    pub user: Option<String>,
    pub group: Option<String>,
    pub requires_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchdDaemonState {
    Loaded,
    Unloaded,
    Differs,
    Missing,
    /// A path in `requires_paths` does not exist yet, so the daemon is left
    /// alone.
    Waiting(PathBuf),
}

impl LaunchdDaemonState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Loaded => "loaded",
            Self::Unloaded => "unloaded",
            Self::Differs => "differs",
            Self::Missing => "missing",
            Self::Waiting(_) => "waiting",
        }
    }

    /// Whether the daemon differs from its declaration. A waiting daemon does
    /// not: holding it back is what the declaration asks for.
    pub fn is_pending(&self) -> bool {
        !matches!(self, Self::Loaded | Self::Waiting(_))
    }
}

impl std::fmt::Display for LaunchdDaemonState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Waiting(path) => write!(f, "waiting for {}", path.display()),
            state => f.write_str(state.as_str()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LaunchdDaemonStatus {
    pub request: LaunchdDaemonRequest,
    pub path: PathBuf,
    pub loaded: bool,
    pub state: LaunchdDaemonState,
    file: SystemFile,
}

impl LaunchdDaemonRequest {
    pub(crate) fn from_toml(name: String, config: LaunchdDaemonTomlConfig) -> Result<Self> {
        let job = format!("daemon '{name}'");
        let user = principal(&job, "user", config.user)?;
        let group = principal(&job, "group", config.group)?;
        // An agent's `~` is the home of the user who applies it, which is who
        // it runs as. A daemon runs as root or `user`, so that expansion
        // would point it at the wrong home.
        let paths = [
            ("program", config.job.program.as_deref()),
            ("working_directory", config.job.working_directory.as_deref()),
            ("stdout_path", config.job.stdout_path.as_deref()),
            ("stderr_path", config.job.stderr_path.as_deref()),
        ]
        .into_iter()
        .filter_map(|(field, value)| value.map(|value| (field, value)))
        .chain(
            config
                .job
                .queue_directories
                .iter()
                .map(|dir| ("queue_directories", dir.as_str())),
        );
        for (field, value) in paths {
            if value.trim_start().starts_with('~') {
                bail!(
                    "{job} `{field}` '{value}' must not start with `~`: a daemon does not run \
                     as you, so mise does not expand it; write the absolute path"
                );
            }
            // launchd resolves a relative path against `/`, not the config's
            // directory, so it would not mean what it says
            if !value.starts_with('/') {
                bail!("{job} `{field}` '{value}' must be an absolute path");
            }
        }
        let mut requires_paths = vec![];
        for path in config.requires_paths {
            // checked on the string, not with `Path::is_absolute`, for the same
            // reason as agent queue directories: launchd paths are POSIX paths
            // whatever platform reads the config
            if !path.starts_with('/') {
                bail!("{job} `requires_paths` entry '{path}' must be an absolute path");
            }
            requires_paths.push(PathBuf::from(path));
        }
        let job = LaunchdRequest::from_toml_as("daemon", name, config.job)?;
        Ok(Self {
            job,
            user,
            group,
            requires_paths,
        })
    }

    pub fn name(&self) -> &str {
        &self.job.name
    }

    pub fn label(&self) -> &str {
        &self.job.label
    }

    pub fn plist_path(&self) -> PathBuf {
        plist_path(&self.job.label)
    }

    fn target(&self) -> String {
        format!("system/{}", self.job.label)
    }

    fn system_file(&self) -> Result<SystemFile> {
        Ok(SystemFile::new(
            self.plist_path(),
            String::from_utf8(render_plist(self)?)?,
            PLIST_OWNER,
            PLIST_GROUP,
            PLIST_MODE,
        ))
    }
}

impl std::fmt::Display for LaunchdDaemonRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.job.name, self.job.label)
    }
}

fn principal(job: &str, field: &str, value: Option<String>) -> Result<Option<String>> {
    match value {
        Some(value) if value.trim().is_empty() => bail!("{job} `{field}` must not be empty"),
        Some(value) if value.trim() != value => {
            bail!("{job} `{field}` '{value}' must not have surrounding whitespace")
        }
        value => Ok(value),
    }
}

/// The plist path mise uses for the daemon labeled `label`.
pub fn plist_path(label: &str) -> PathBuf {
    // joined as a string: this is a path on the Mac launchd runs on, which
    // `Path::join` would spell with `\` on Windows
    PathBuf::from(format!("{LAUNCH_DAEMONS_DIR}/{label}.plist"))
}

pub(crate) fn render_plist(request: &LaunchdDaemonRequest) -> Result<Vec<u8>> {
    let mut out = vec![];
    plist::to_writer_xml(&mut out, &plist_value(request))?;
    Ok(out)
}

fn plist_value(request: &LaunchdDaemonRequest) -> Value {
    let mut dict = Dictionary::new();
    for (key, value) in launchd::plist_dictionary(&request.job, None) {
        let label = key == "Label";
        dict.insert(key, value);
        // next to the label, where a reader of the plist looks for who it runs as
        if label {
            if let Some(user) = &request.user {
                dict.insert("UserName".into(), Value::String(user.clone()));
            }
            if let Some(group) = &request.group {
                dict.insert("GroupName".into(), Value::String(group.clone()));
            }
        }
    }
    Value::Dictionary(dict)
}

/// Check that each daemon's `user` and `group` exist, or, with
/// `allow_pending_accounts`, that `[bootstrap.users]` and `[bootstrap.groups]`
/// declare them and this run creates them first, as for file owners.
#[cfg(unix)]
pub fn validate_principals(
    requests: &[LaunchdDaemonRequest],
    accounts: Option<&crate::accounts::AccountRequests>,
    allow_pending_accounts: bool,
) -> Result<()> {
    for request in requests {
        if let Some(user) = &request.user {
            crate::managed_files::validate_user(
                &format!("LaunchDaemon '{}' runs as user", request.name()),
                user,
                accounts,
                allow_pending_accounts,
            )?;
        }
        if let Some(group) = &request.group {
            crate::managed_files::validate_group(
                &format!("LaunchDaemon '{}' runs as group", request.name()),
                group,
                accounts,
                allow_pending_accounts,
            )?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn validate_principals(
    _requests: &[LaunchdDaemonRequest],
    _accounts: Option<&crate::accounts::AccountRequests>,
    _allow_pending_accounts: bool,
) -> Result<()> {
    Ok(())
}

pub async fn status(requests: &[LaunchdDaemonRequest]) -> Result<Vec<LaunchdDaemonStatus>> {
    let mut out = vec![];
    for request in requests {
        let loaded = launchd::target_is_loaded(&request.target()).await?;
        let mut file = request.system_file()?;
        let state = daemon_state(request, &mut file, loaded)?;
        out.push(LaunchdDaemonStatus {
            path: request.plist_path(),
            request: request.clone(),
            loaded,
            state,
            file,
        });
    }
    Ok(out)
}

/// The state of a daemon whose plist is `file`, given whether it is loaded.
fn daemon_state(
    request: &LaunchdDaemonRequest,
    file: &mut SystemFile,
    loaded: bool,
) -> Result<LaunchdDaemonState> {
    Ok(match file_state(file.inspect()?, loaded) {
        // A daemon that already matches is current whatever its
        // `requires_paths` hold, which only gates loading it; checking
        // them first could ask for sudo when nothing has to change.
        LaunchdDaemonState::Loaded => LaunchdDaemonState::Loaded,
        state => match missing_required_path(request)? {
            Some(path) => LaunchdDaemonState::Waiting(path),
            None => state,
        },
    })
}

fn file_state(action: ResourceAction, loaded: bool) -> LaunchdDaemonState {
    match action {
        ResourceAction::Noop if loaded => LaunchdDaemonState::Loaded,
        ResourceAction::Noop => LaunchdDaemonState::Unloaded,
        ResourceAction::Create => LaunchdDaemonState::Missing,
        // `Unknown` is something other than a file at the plist path. Apply
        // refuses to replace it, with the reason.
        _ => LaunchdDaemonState::Differs,
    }
}

/// The first path in `requires_paths` that does not exist. A path the
/// current user cannot see into is checked as root.
fn missing_required_path(request: &LaunchdDaemonRequest) -> Result<Option<PathBuf>> {
    for path in &request.requires_paths {
        let exists = match std::fs::metadata(path) {
            Ok(_) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                crate::sudo::output("test", &["-e".into(), path.display().to_string()], &[])?
                    .status
                    .success()
            }
            Err(err) => return Err(err.into()),
        };
        if !exists {
            return Ok(Some(path.clone()));
        }
    }
    Ok(None)
}

/// One change apply makes to a daemon, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    WritePlist,
    Bootout,
    WaitUnloaded,
    Enable,
    Bootstrap,
    Kickstart,
}

/// What apply does for a daemon in `state`. A loaded daemon whose plist
/// matches is left alone, and so is one that is waiting for a path.
pub(crate) fn steps(state: &LaunchdDaemonState, loaded: bool, kickstart: bool) -> Vec<Step> {
    let write = match state {
        LaunchdDaemonState::Loaded | LaunchdDaemonState::Waiting(_) => return vec![],
        LaunchdDaemonState::Unloaded => false,
        LaunchdDaemonState::Missing | LaunchdDaemonState::Differs => true,
    };
    let mut steps = vec![];
    // launchd keeps running the plist it loaded, so a new one takes effect
    // only after the old job is gone. Unload it before the plist changes:
    // were the plist written first and the run then stopped, the next run
    // would find a matching plist and a loaded job, and never reload it. This
    // way an interrupted run leaves the daemon unloaded, which the next run
    // sees and loads.
    if loaded {
        steps.extend([Step::Bootout, Step::WaitUnloaded]);
    }
    if write {
        steps.push(Step::WritePlist);
    }
    // `enable` first: launchd refuses to bootstrap a disabled service
    steps.extend([Step::Enable, Step::Bootstrap]);
    if kickstart {
        steps.push(Step::Kickstart);
    }
    steps
}

fn launchctl_args(step: Step, request: &LaunchdDaemonRequest) -> Option<Vec<String>> {
    let target = request.target();
    Some(match step {
        Step::WritePlist | Step::WaitUnloaded => return None,
        Step::Bootout => vec!["bootout".into(), target],
        Step::Enable => vec!["enable".into(), target],
        Step::Bootstrap => vec![
            "bootstrap".into(),
            "system".into(),
            request.plist_path().display().to_string(),
        ],
        // bootstrap just loaded the new definition. Do not kill a process
        // RunAtLoad/KeepAlive already started, as for agents.
        Step::Kickstart => vec!["kickstart".into(), target],
    })
}

/// How `--dry-run` prints `step`.
pub(crate) fn describe(step: Step, request: &LaunchdDaemonRequest) -> String {
    match step {
        Step::WritePlist => format!(
            "write {} ({PLIST_OWNER}:{PLIST_GROUP} {PLIST_MODE:04o})",
            shell_words::quote(&request.plist_path().display().to_string())
        ),
        Step::WaitUnloaded => format!("wait for {} to unload", request.target()),
        _ => {
            let args = launchctl_args(step, request).unwrap_or_default();
            shell_words::join(crate::sudo::argv("launchctl", &args))
        }
    }
}

/// Apply each daemon's [`steps`]; with `dry_run`, print them instead. A
/// daemon with `restart_when` whose running process the steps would stop is
/// changed only once its check passes; the result names the daemons a
/// timed-out check left as they were.
pub async fn apply(
    statuses: Vec<LaunchdDaemonStatus>,
    dry_run: bool,
) -> Result<crate::restart_gate::Outcome> {
    let mut gated = vec![];
    for status in statuses {
        if let Some(status) = apply_one(status, dry_run, false).await?
            && let Some(check) = status.request.job.restart_when.clone()
        {
            gated.push(crate::restart_gate::Gated {
                name: status.request.to_string(),
                check,
                item: status,
            });
        }
    }
    crate::restart_gate::apply_when_ready("launchd", gated, dry_run, |status| async move {
        apply_one(status, dry_run, true).await.map(|_| ())
    })
    .await
}

/// Apply one daemon's [`steps`]. Unless `checked`, a daemon with
/// `restart_when` whose steps would stop its running process is handed back
/// unchanged to wait for its check. That is decided here, on the state
/// worked out again just before the change, because the state `status` saw
/// may be out of date: a `requires_paths` file that appeared since makes a
/// waiting daemon one that has to be reloaded.
async fn apply_one(
    mut status: LaunchdDaemonStatus,
    dry_run: bool,
    checked: bool,
) -> Result<Option<LaunchdDaemonStatus>> {
    {
        if !dry_run {
            refresh(&mut status).await?;
        }
        if !checked
            && status.request.job.restart_when.is_some()
            && steps(&status.state, status.loaded, false).contains(&Step::Bootout)
            && launchd::target_is_running(&status.request.target()).await?
        {
            return Ok(Some(status));
        }
        let request = &status.request;
        let steps = steps(&status.state, status.loaded, request.job.kickstart);
        // Refuse before unloading: something other than a file at the plist
        // path would stop the write after the running daemon was stopped, and
        // every retry would stop there too.
        if steps.contains(&Step::WritePlist) {
            status.file.check_writable()?;
        }
        for step in steps {
            if dry_run {
                miseprintln!("{}", describe(step, request));
                continue;
            }
            match step {
                Step::WritePlist => {
                    status.file.write()?;
                }
                Step::WaitUnloaded => wait_unloaded(&request.target()).await?,
                Step::Bootout => bootout(request)?,
                Step::Bootstrap => {
                    let args = launchctl_args(step, request).unwrap_or_default();
                    if let Err(err) = launchctl_elevated(&args) {
                        // Something loaded the label after `refresh` looked,
                        // so it runs a definition other than the plist just
                        // written. Replace it with this one.
                        if !launchd::target_is_loaded(&request.target()).await? {
                            return Err(err);
                        }
                        // Replacing it stops it, which waits for its check.
                        if !checked
                            && request.job.restart_when.is_some()
                            && launchd::target_is_running(&request.target()).await?
                        {
                            bail!(
                                "{err}\n{} was loaded by something else while it was applied, and \
                                 is running; it is not replaced before its restart_when check \
                                 passes, so apply again",
                                request.target()
                            );
                        }
                        unload(request).await?;
                        launchctl_elevated(&args)?;
                    }
                }
                Step::Kickstart => {
                    let args = launchctl_args(step, request).unwrap_or_default();
                    if let Err(err) = launchctl_elevated(&args) {
                        // A retry would find the daemon loaded with a
                        // matching plist and skip it, never starting it.
                        // Unload it so the next run loads and starts it again.
                        if let Err(unload_err) = unload(request).await {
                            bail!(
                                "{err}\n{} stays loaded without being started, so the next run \
                                 will not start it either ({unload_err}); run `{}` and apply again",
                                request.target(),
                                describe(Step::Bootout, request)
                            );
                        }
                        return Err(err);
                    }
                }
                _ => launchctl_elevated(&launchctl_args(step, request).unwrap_or_default())?,
            }
        }
    }
    Ok(None)
}

/// Work out the daemon's state again just before changing it: time passes
/// between `status` and `apply` (a prompt, other parts of bootstrap). A
/// daemon loaded meanwhile must be unloaded before its plist is replaced, or
/// it would keep running the old one; one unloaded meanwhile must not be
/// loaded while a path in `requires_paths` is missing.
async fn refresh(status: &mut LaunchdDaemonStatus) -> Result<()> {
    status.loaded = launchd::target_is_loaded(&status.request.target()).await?;
    status.state = daemon_state(&status.request, &mut status.file, status.loaded)?;
    Ok(())
}

fn bootout(request: &LaunchdDaemonRequest) -> Result<()> {
    let args = launchctl_args(Step::Bootout, request).unwrap_or_default();
    match launchctl_elevated(&args) {
        Ok(()) => Ok(()),
        Err(err) if launchd::bootout_missing_error(&err.to_string()) => Ok(()),
        Err(err) => Err(err),
    }
}

/// Boot the daemon out and wait until launchd has let it go.
async fn unload(request: &LaunchdDaemonRequest) -> Result<()> {
    bootout(request)?;
    wait_unloaded(&request.target()).await
}

async fn wait_unloaded(target: &str) -> Result<()> {
    let deadline = std::time::Instant::now() + BOOTOUT_TIMEOUT;
    while launchd::target_is_loaded(target).await? {
        if std::time::Instant::now() >= deadline {
            bail!(
                "{target} was still loaded {}s after `launchctl bootout`",
                BOOTOUT_TIMEOUT.as_secs()
            );
        }
        tokio::time::sleep(BOOTOUT_POLL).await;
    }
    Ok(())
}

fn launchctl_elevated(args: &[String]) -> Result<()> {
    let output = crate::sudo::output("launchctl", args, &[])?;
    if !output.status.success() {
        bail!(
            "`{}` failed: {}",
            shell_words::join(crate::sudo::argv("launchctl", args)),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daemon(toml: &str) -> Result<LaunchdDaemonRequest> {
        LaunchdDaemonRequest::from_toml("ci.runner".into(), toml::from_str(toml).unwrap())
    }

    fn plist(request: &LaunchdDaemonRequest) -> Dictionary {
        let Value::Dictionary(dict) = plist_value(request) else {
            panic!("a daemon plist is a dictionary");
        };
        dict
    }

    #[test]
    fn a_daemon_loaded_after_status_is_unloaded_before_its_plist_is_written() {
        let state = file_state(ResourceAction::Create, true);
        assert_eq!(
            steps(&state, true, false),
            [
                Step::Bootout,
                Step::WaitUnloaded,
                Step::WritePlist,
                Step::Enable,
                Step::Bootstrap
            ]
        );
    }

    /// `refresh` goes through the same check as `status`, so a daemon that
    /// is not loaded with a matching plist waits for its `requires_paths`.
    #[cfg(unix)]
    #[test]
    fn an_unloaded_daemon_waits_for_a_missing_required_path() {
        let request = daemon(
            r#"
            program = "/opt/app/run"
            requires_paths = ["/nonexistent/mise-test/ready"]
            "#,
        )
        .unwrap();
        let mut file = request.system_file().unwrap();
        for loaded in [false, true] {
            assert_eq!(
                daemon_state(&request, &mut file, loaded).unwrap(),
                LaunchdDaemonState::Waiting(PathBuf::from("/nonexistent/mise-test/ready"))
            );
        }
    }

    #[test]
    fn renders_the_daemon_keys_next_to_the_label() {
        let request = daemon(
            r#"
            user = "mise-ci"
            group = "staff"
            program = "/opt/mise-ci/actions-runner/run.sh"
            args = ["--once"]
            working_directory = "/opt/mise-ci/actions-runner"
            environment = { HOME = "/opt/mise-ci/home" }
            run_at_load = true
            keep_alive = true
            stdout_path = "/opt/mise-ci/log/runner.log"
            stderr_path = "/opt/mise-ci/log/runner.err.log"
            "#,
        )
        .unwrap();
        assert_eq!(request.label(), "dev.mise.ci.runner");
        assert_eq!(
            request.plist_path(),
            PathBuf::from("/Library/LaunchDaemons/dev.mise.ci.runner.plist")
        );
        let dict = plist(&request);
        assert_eq!(
            dict.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "Label",
                "UserName",
                "GroupName",
                "ProgramArguments",
                "RunAtLoad",
                "KeepAlive",
                "EnvironmentVariables",
                "WorkingDirectory",
                "StandardOutPath",
                "StandardErrorPath",
            ]
        );
        assert_eq!(dict["UserName"], Value::String("mise-ci".into()));
        assert_eq!(dict["GroupName"], Value::String("staff".into()));
        assert_eq!(
            dict["ProgramArguments"],
            Value::Array(vec![
                Value::String("/opt/mise-ci/actions-runner/run.sh".into()),
                Value::String("--once".into()),
            ])
        );
        let rendered = String::from_utf8(render_plist(&request).unwrap()).unwrap();
        assert!(rendered.contains("<key>UserName</key>"), "{rendered}");
    }

    #[test]
    fn a_daemon_without_a_user_runs_as_root() {
        let dict = plist(&daemon(r#"program = "/usr/local/bin/x""#).unwrap());
        assert!(!dict.contains_key("UserName"));
        assert!(!dict.contains_key("GroupName"));
    }

    #[test]
    fn rejects_home_relative_paths() {
        for toml in [
            r#"program = "~/bin/x""#,
            r#"program = "/bin/x"
               working_directory = "~""#,
            r#"program = "/bin/x"
               stdout_path = "~/log""#,
            r#"program = "/bin/x"
               queue_directories = ["~/q"]"#,
        ] {
            let err = daemon(toml).unwrap_err().to_string();
            assert!(err.contains("must not start with `~`"), "{toml}: {err}");
        }
    }

    #[test]
    fn rejects_relative_paths() {
        for toml in [
            r#"program = "bin/x""#,
            r#"program = "/bin/x"
               working_directory = "opt""#,
            r#"program = "/bin/x"
               stdout_path = "log/out""#,
            r#"program = "/bin/x"
               stderr_path = "err.log""#,
        ] {
            let err = daemon(toml).unwrap_err().to_string();
            assert!(err.contains("must be an absolute path"), "{toml}: {err}");
        }
    }

    #[test]
    fn validates_like_an_agent_but_names_a_daemon() {
        let err = daemon(r#"args = ["x"]"#).unwrap_err().to_string();
        assert_eq!(err, "daemon 'ci.runner' must set `program`");
        let err = daemon(
            r#"program = "/bin/x"
               keep_alive = true
               keep_alive_on_failure = true"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with("daemon 'ci.runner' cannot set both"),
            "{err}"
        );
        assert!(
            LaunchdDaemonRequest::from_toml(
                "bad name".into(),
                toml::from_str(r#"program = "/bin/x""#).unwrap()
            )
            .unwrap_err()
            .to_string()
            .starts_with("daemon name 'bad name'")
        );
    }

    #[test]
    fn validates_user_group_and_required_paths() {
        for (toml, expected) in [
            (
                r#"program = "/bin/x"
                   user = """#,
                "`user` must not be empty",
            ),
            (
                r#"program = "/bin/x"
                   group = " staff""#,
                "must not have surrounding whitespace",
            ),
            (
                r#"program = "/bin/x"
                   requires_paths = ["opt/x"]"#,
                "must be an absolute path",
            ),
        ] {
            let err = daemon(toml).unwrap_err().to_string();
            assert!(err.contains(expected), "{toml}: {err}");
        }
        let request = daemon(
            r#"program = "/bin/x"
               requires_paths = ["/opt/mise-ci/actions-runner/.runner"]"#,
        )
        .unwrap();
        assert_eq!(
            request.requires_paths,
            [PathBuf::from("/opt/mise-ci/actions-runner/.runner")]
        );
        // a hold is mise's, not launchd's: nothing about it reaches the plist
        assert!(!plist(&request).keys().any(|key| key.contains("Path")));
    }

    #[test]
    fn missing_required_paths_hold_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let present = dir.path().join("present");
        std::fs::write(&present, "").unwrap();
        let absent = dir.path().join("absent");
        let mut request = daemon(r#"program = "/bin/x""#).unwrap();
        request.requires_paths = vec![present.clone()];
        assert_eq!(missing_required_path(&request).unwrap(), None);
        request.requires_paths = vec![present, absent.clone()];
        assert_eq!(missing_required_path(&request).unwrap(), Some(absent));
    }

    /// The account checks file owners use: an existing user passes, a
    /// missing one names the daemon, and one `[bootstrap.users]` declares
    /// absent is refused even when pending accounts are allowed.
    #[cfg(unix)]
    #[test]
    fn checks_the_user_like_a_file_owner() {
        use crate::accounts::{AccountRequests, UserRequest};
        let me = nix::unistd::User::from_uid(nix::unistd::geteuid())
            .unwrap()
            .unwrap()
            .name;
        let mut request = daemon(r#"program = "/bin/x""#).unwrap();
        request.user = Some(me);
        validate_principals(std::slice::from_ref(&request), None, false).unwrap();

        request.user = Some("mise-no-such-user".into());
        let err = validate_principals(std::slice::from_ref(&request), None, false).unwrap_err();
        assert_eq!(
            err.to_string(),
            "LaunchDaemon 'ci.runner' runs as user 'mise-no-such-user'"
        );

        let accounts = AccountRequests {
            groups: vec![],
            users: vec![UserRequest::absent("mise-no-such-user")],
        };
        let err = validate_principals(std::slice::from_ref(&request), Some(&accounts), true)
            .unwrap_err()
            .to_string();
        assert!(err.ends_with("but that bootstrap user is absent"), "{err}");
    }

    /// The check apply runs before unloading a daemon whose plist it must
    /// rewrite: a directory where the plist goes is refused up front.
    #[cfg(unix)]
    #[test]
    fn a_directory_at_the_plist_path_is_refused_before_anything_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dev.mise.x.plist");
        std::fs::create_dir(&path).unwrap();
        let me = nix::unistd::User::from_uid(nix::unistd::geteuid())
            .unwrap()
            .unwrap();
        let group = nix::unistd::Group::from_gid(me.gid).unwrap().unwrap();
        let mut file = SystemFile::new(path.clone(), "x".into(), &me.name, &group.name, 0o644);
        assert_eq!(file.inspect().unwrap(), ResourceAction::Unknown);
        let err = file.check_writable().unwrap_err().to_string();
        assert!(err.contains("refusing to replace non-file path"), "{err}");
        assert!(path.is_dir());
    }

    #[test]
    fn file_state_follows_the_plist_and_the_job() {
        use LaunchdDaemonState::*;
        assert_eq!(file_state(ResourceAction::Noop, true), Loaded);
        assert_eq!(file_state(ResourceAction::Noop, false), Unloaded);
        assert_eq!(file_state(ResourceAction::Create, false), Missing);
        assert_eq!(file_state(ResourceAction::Update, true), Differs);
        assert_eq!(file_state(ResourceAction::Unknown, false), Differs);
    }

    #[test]
    fn plans_only_what_has_to_change() {
        use LaunchdDaemonState::*;
        use Step::*;
        // a loaded daemon with a matching plist is left alone, even with kickstart
        assert_eq!(steps(&Loaded, true, true), []);
        assert_eq!(steps(&Waiting(PathBuf::from("/x")), false, false), []);
        assert_eq!(steps(&Waiting(PathBuf::from("/x")), true, false), []);
        assert_eq!(steps(&Unloaded, false, false), [Enable, Bootstrap]);
        assert_eq!(
            steps(&Missing, false, false),
            [WritePlist, Enable, Bootstrap]
        );
        assert_eq!(
            steps(&Missing, false, true),
            [WritePlist, Enable, Bootstrap, Kickstart]
        );
        // a changed plist is reloaded, since launchd reads it only at load, and
        // the old job is unloaded before the plist changes, so a run that
        // stops partway leaves the daemon unloaded rather than looking current
        assert_eq!(
            steps(&Differs, true, false),
            [Bootout, WaitUnloaded, WritePlist, Enable, Bootstrap]
        );
        // a loaded job whose plist was deleted is reloaded the same way
        assert_eq!(
            steps(&Missing, true, false),
            [Bootout, WaitUnloaded, WritePlist, Enable, Bootstrap]
        );
        assert_eq!(
            steps(&Differs, false, false),
            [WritePlist, Enable, Bootstrap]
        );
    }

    #[test]
    fn describes_the_system_domain_commands() {
        let request = daemon(r#"program = "/bin/x""#).unwrap();
        assert_eq!(
            describe(Step::WritePlist, &request),
            "write /Library/LaunchDaemons/dev.mise.ci.runner.plist (root:wheel 0644)"
        );
        assert_eq!(
            describe(Step::WaitUnloaded, &request),
            "wait for system/dev.mise.ci.runner to unload"
        );
        for (step, expected) in [
            (Step::Bootout, "launchctl bootout system/dev.mise.ci.runner"),
            (Step::Enable, "launchctl enable system/dev.mise.ci.runner"),
            (
                Step::Bootstrap,
                "launchctl bootstrap system /Library/LaunchDaemons/dev.mise.ci.runner.plist",
            ),
            (
                Step::Kickstart,
                "launchctl kickstart system/dev.mise.ci.runner",
            ),
        ] {
            let described = describe(step, &request);
            // elevated with sudo unless the tests run as root
            assert!(described.ends_with(expected), "{described}");
        }
    }
}
