//! `[bootstrap.remote.hooks]`: commands `mise bootstrap remote` runs on this
//! machine, the one the command runs on, around the whole run and around each
//! host's apply. `[bootstrap.hooks]` are a different thing: they run on the
//! hosts, as part of each host's `mise bootstrap`.
//!
//! The `post-*` hooks run however the part they follow ended, so a hook that
//! takes a fleet out of service (such as turning off a CI runner variable) is
//! put back by its `post-*` partner, which reads the outcome from
//! `MISE_BOOTSTRAP_REMOTE_OUTCOME`.

use std::io::Write as _;
use std::path::PathBuf;

use jdx_err::{Result, WrapErr as _, bail, err};
use mise_config::remote::RemoteHooksTomlConfig;

use crate::host::Config;
use crate::remote::RemoteHost;

/// Every variable a hook may get, removed first so a value inherited from
/// this process's environment never stands in for one the phase does not set.
const ENV_NAMES: &[&str] = &[
    "MISE_BOOTSTRAP_REMOTE_PHASE",
    "MISE_BOOTSTRAP_REMOTE_HOSTS",
    "MISE_BOOTSTRAP_REMOTE_HOST",
    "MISE_BOOTSTRAP_REMOTE_DESTINATION",
    "MISE_BOOTSTRAP_REMOTE_TAGS",
    "MISE_BOOTSTRAP_REMOTE_OUTCOME",
    "MISE_BOOTSTRAP_REMOTE_ERROR",
    "MISE_BOOTSTRAP_REMOTE_FAILED_HOSTS",
    "MISE_BOOTSTRAP_REMOTE_SKIPPED_HOSTS",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    PreRun,
    PostRun,
    PreHost,
    PostHost,
}

impl Phase {
    /// The `post-*` phases put back what the run changed, so they still run
    /// after an interrupt.
    fn is_cleanup(self) -> bool {
        matches!(self, Self::PostRun | Self::PostHost)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::PreRun => "pre-run",
            Self::PostRun => "post-run",
            Self::PreHost => "pre-host",
            Self::PostHost => "post-host",
        }
    }
}

#[derive(Clone, Debug)]
struct Hook {
    commands: Vec<String>,
    description: Option<String>,
}

/// How the run ended, for the `post-run` hook.
#[derive(Clone, Debug, Default)]
pub struct RunOutcome {
    pub success: bool,
    /// Hosts that failed, in inventory order
    pub failed: Vec<String>,
    /// Hosts that never started
    pub skipped: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ControllerHooks {
    pre_run: Vec<Hook>,
    post_run: Vec<Hook>,
    pre_host: Vec<Hook>,
    post_host: Vec<Hook>,
    dry_run: bool,
    /// The selected hosts' names, for `MISE_BOOTSTRAP_REMOTE_HOSTS`
    hosts: Vec<String>,
}

impl ControllerHooks {
    /// The hooks of every config file, global config first, so a global
    /// config's hooks run before a project's.
    pub fn from_config(config: &Config) -> Result<Self> {
        let files = config.config_files();
        Self::from_tables(files.iter().rev().filter_map(|(path, cf)| {
            cf.bootstrap_config()
                .map(|bootstrap| (path.clone(), bootstrap.remote.hooks))
        }))
    }

    /// The hooks of these tables, in the order given.
    pub fn from_tables(
        tables: impl IntoIterator<Item = (PathBuf, RemoteHooksTomlConfig)>,
    ) -> Result<Self> {
        let mut hooks = Self::default();
        for (path, table) in tables {
            for (phase, hook, list) in [
                (Phase::PreRun, table.pre_run, &mut hooks.pre_run),
                (Phase::PostRun, table.post_run, &mut hooks.post_run),
                (Phase::PreHost, table.pre_host, &mut hooks.pre_host),
                (Phase::PostHost, table.post_host, &mut hooks.post_host),
            ] {
                let Some(hook) = hook else { continue };
                let (commands, description) = hook.into_parts();
                if commands.is_empty() || commands.iter().any(|c| c.trim().is_empty()) {
                    bail!(
                        "[bootstrap.remote.hooks] {} in {} has an empty command",
                        phase.name(),
                        path.display()
                    );
                }
                list.push(Hook {
                    commands,
                    description,
                });
            }
        }
        Ok(hooks)
    }

    pub fn is_empty(&self) -> bool {
        self.pre_run.is_empty()
            && self.post_run.is_empty()
            && self.pre_host.is_empty()
            && self.post_host.is_empty()
    }

    /// Set up for one run: a dry run prints each command instead of running
    /// it, and every hook gets the selected hosts' names.
    pub fn for_run(mut self, dry_run: bool, hosts: Vec<String>) -> Self {
        self.dry_run = dry_run;
        self.hosts = hosts;
        self
    }

    fn hooks(&self, phase: Phase) -> &[Hook] {
        match phase {
            Phase::PreRun => &self.pre_run,
            Phase::PostRun => &self.post_run,
            Phase::PreHost => &self.pre_host,
            Phase::PostHost => &self.post_host,
        }
    }

    pub async fn pre_run(&self) -> Result<()> {
        self.run_phase(Phase::PreRun, None, vec![], None).await
    }

    pub async fn post_run(&self, outcome: &RunOutcome) -> Result<()> {
        let env = vec![
            (
                "MISE_BOOTSTRAP_REMOTE_OUTCOME",
                outcome_name(outcome.success),
            ),
            (
                "MISE_BOOTSTRAP_REMOTE_FAILED_HOSTS",
                outcome.failed.join(" "),
            ),
            (
                "MISE_BOOTSTRAP_REMOTE_SKIPPED_HOSTS",
                outcome.skipped.join(" "),
            ),
        ];
        self.run_phase(Phase::PostRun, None, env, None).await
    }

    /// Run `apply` for `host` between its `pre-host` and `post-host` hooks.
    ///
    /// A failing `pre-host` hook fails the host without applying it. The
    /// `post-host` hook runs either way, with the outcome, and fails a host
    /// whose apply succeeded; for a host that already failed, its failure is
    /// only reported, so the apply's error (an interrupt, say) is the one
    /// returned.
    pub async fn around_host<T>(
        &self,
        host: &RemoteHost,
        prefix: Option<&str>,
        apply: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        // A host the scheduler starts after an interrupt, while another host's
        // post-host hook still runs, never started for the hooks: it gets
        // neither of them.
        if mise_util::cancel::is_cancelled() {
            return Err(mise_util::exit::request(interrupt_code()));
        }
        let result = match self
            .run_phase(Phase::PreHost, Some(host), vec![], prefix)
            .await
        {
            Ok(()) => apply.await,
            Err(error) => Err(error),
        };
        // an interrupted host stops the others before its post-host hook runs:
        // `run_hosts` only sees the interrupt once this returns
        if let Err(error) = &result
            && let Some(code) = interrupt_code_of(error)
        {
            note_interrupt(code);
        }
        if self.post_host.is_empty() {
            return result;
        }
        let mut env = vec![(
            "MISE_BOOTSTRAP_REMOTE_OUTCOME",
            outcome_name(result.is_ok()),
        )];
        if let Err(error) = &result {
            env.push(("MISE_BOOTSTRAP_REMOTE_ERROR", format!("{error:#}")));
        }
        let post = self
            .run_phase(Phase::PostHost, Some(host), env, prefix)
            .await;
        match (result, post) {
            (result, Ok(())) => result,
            (Ok(_), Err(error)) => Err(error),
            // an interrupt wins, so the run stops whichever part saw it
            (Err(error), Err(post)) if !is_interrupt(&error) && is_interrupt(&post) => {
                warn!("{}: {error:#}", host.name);
                Err(post)
            }
            (Err(error), Err(post)) => {
                warn!("{}: {post:#}", host.name);
                Err(error)
            }
        }
    }

    async fn run_phase(
        &self,
        phase: Phase,
        host: Option<&RemoteHost>,
        extra: Vec<(&'static str, String)>,
        prefix: Option<&str>,
    ) -> Result<()> {
        let hooks = self.hooks(phase);
        if hooks.is_empty() {
            return Ok(());
        }
        let mut env = vec![
            ("MISE_BOOTSTRAP_REMOTE_PHASE", phase.name().to_string()),
            ("MISE_BOOTSTRAP_REMOTE_HOSTS", self.hosts.join(" ")),
        ];
        if let Some(host) = host {
            env.push(("MISE_BOOTSTRAP_REMOTE_HOST", host.name.clone()));
            env.push(("MISE_BOOTSTRAP_REMOTE_DESTINATION", host.destination()));
            env.push((
                "MISE_BOOTSTRAP_REMOTE_TAGS",
                host.tags.iter().cloned().collect::<Vec<_>>().join(" "),
            ));
        }
        env.extend(extra);
        // without a prefix, name the host in the line; with one, it is the prefix
        let label = match host {
            Some(host) if prefix.is_none() => format!("{} hook for {}", phase.name(), host.name),
            _ => format!("{} hook", phase.name()),
        };
        for hook in hooks {
            if self.dry_run {
                for command in &hook.commands {
                    write_line(
                        Out::Stdout,
                        prefix,
                        &format!("would run {label} on this machine: {command}"),
                    );
                }
                continue;
            }
            if let Some(description) = &hook.description {
                write_line(Out::Stderr, prefix, &format!("{label}: {description}"));
            }
            for command in &hook.commands {
                if hook.description.is_none() {
                    let first = command.lines().next().unwrap_or_default();
                    write_line(Out::Stderr, prefix, &format!("{label}: $ {first}"));
                }
                // context, not a new error, so an interrupt stays one
                run_command(command, &env, prefix, phase.is_cleanup())
                    .await
                    .wrap_err_with(|| format!("{label} failed"))?;
            }
        }
        Ok(())
    }
}

/// Whether `error` is an interrupt, by the codes the fleet stops for. A remote
/// apply also returns an exit request for an ordinary failed command, such as
/// `ssh` exiting with 1, and that one must not stop the other hosts.
fn is_interrupt(error: &jdx_err::Report) -> bool {
    interrupt_code_of(error).is_some()
}

fn interrupt_code_of(error: &jdx_err::Report) -> Option<i32> {
    mise_util::exit::requested_exit_code(error).filter(|code| matches!(code, 129 | 130 | 143))
}

/// The exit code of the first interrupt the hooks saw, so a host refused
/// after it reports the same one: a SIGTERM run ends with 143, not 130.
pub(crate) static INTERRUPT_CODE: std::sync::atomic::AtomicI32 =
    std::sync::atomic::AtomicI32::new(0);

/// Stop the run: no host or `pre-*` hook starts after this.
pub(crate) fn note_interrupt(code: i32) {
    use std::sync::atomic::Ordering;
    let _ = INTERRUPT_CODE.compare_exchange(0, code, Ordering::SeqCst, Ordering::SeqCst);
    mise_util::cancel::note_signal();
}

/// The code to stop with once the run is cancelled; 130 when mise's own Ctrl-C
/// handler, not a hook, saw the interrupt.
pub(crate) fn interrupt_code() -> i32 {
    match INTERRUPT_CODE.load(std::sync::atomic::Ordering::SeqCst) {
        0 => 130,
        code => code,
    }
}

fn outcome_name(success: bool) -> String {
    if success { "success" } else { "failure" }.to_string()
}

#[derive(Clone, Copy)]
enum Out {
    Stdout,
    Stderr,
}

fn write_line(out: Out, prefix: Option<&str>, line: &str) {
    let line = crate::remote_fleet::prefixed_line(prefix.unwrap_or_default(), line.as_bytes());
    // like calm_io: a closed pipe is no reason to fail the run
    let _ = match out {
        Out::Stdout => std::io::stdout().lock().write_all(&line),
        Out::Stderr => std::io::stderr().lock().write_all(&line),
    };
}

/// Run one hook command with the default inline shell, in the current
/// directory. Without a prefix it has the terminal; with one, other hosts may
/// be writing too, so it gets no input and its lines are prefixed.
///
/// An interrupt while it runs kills it and returns the interrupt, so
/// `run_hosts` stops starting hosts. Only a `cleanup` hook starts once the run
/// has been interrupted.
async fn run_command(
    command: &str,
    env: &[(&'static str, String)],
    prefix: Option<&str>,
    cleanup: bool,
) -> Result<()> {
    use std::process::Stdio;
    if !cleanup && mise_util::cancel::is_cancelled() {
        return Err(mise_util::exit::request(interrupt_code()));
    }
    let shell = mise_util::shells::default_inline_shell(&mise_settings::Settings::get())?;
    let Some((program, shell_args)) = shell.split_first() else {
        bail!("default inline shell args must not be empty");
    };
    let mut cmd = std::process::Command::new(program);
    cmd.args(shell_args).arg(command);
    for name in ENV_NAMES {
        cmd.env_remove(name);
    }
    cmd.envs(crate::host::mise_env_for_child());
    cmd.envs(env.iter().map(|(name, value)| (name, value)));
    if prefix.is_some() {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }
    // Isolated the way mise isolates task commands: a hook without the
    // terminal gets a process group of its own, so an interrupt reaches, and
    // waits for, every command it started, unless an outer mise already
    // manages the group (then its signals reach the hook). A hook with the
    // terminal stays in the foreground group to read from it; a Ctrl-C there
    // reaches its commands anyway.
    mise_util::cmd::prepare_task_child(&mut cmd);
    let mut child = tokio::process::Command::from(cmd)
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| err!("failed to run it with {program}: {err}"))?;
    let pid = child.id();
    let _tracked = mise_util::cmd::RunningPidGuard::new(pid);
    // whether the hook leads a process group of its own
    #[cfg(unix)]
    let grouped = pid.is_some_and(|pid| {
        let pid = nix::unistd::Pid::from_raw(pid as i32);
        nix::unistd::getpgid(Some(pid)) == Ok(pid)
    });
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let (code, stopped) = {
        let wait = async {
            let copy = async {
                use crate::remote_fleet::{Stream, copy_prefixed};
                if let (Some(prefix), Some(stdout), Some(stderr)) = (prefix, stdout, stderr) {
                    let (out, err) = tokio::join!(
                        copy_prefixed(stdout, prefix, Stream::Stdout),
                        copy_prefixed(stderr, prefix, Stream::Stderr),
                    );
                    out?;
                    err?;
                }
                std::io::Result::Ok(())
            };
            let (status, copied) = tokio::join!(child.wait(), copy);
            copied?;
            status
        };
        tokio::pin!(wait);
        let code = tokio::select! {
            biased;
            code = next_signal() => code?,
            status = &mut wait => return check_status(command, status?),
        };
        // other hosts must not start while this one's cleanup runs
        note_interrupt(code);
        let deadline = tokio::time::Instant::now() + INTERRUPT_GRACE;
        // SIGTERM and SIGHUP are passed on (to the hook's group, when it has
        // one). SIGINT is not: mise's Ctrl-C handler already passes it to
        // every tracked child, this hook included, or knows the terminal's
        // Ctrl-C reached it, and a second one can cut short its shutdown.
        // Then the hook gets time to stop, with its commands, before a cleanup
        // hook can start changing the same things.
        #[cfg(unix)]
        if let Some(pid) = pid {
            use nix::sys::signal::Signal;
            let signal = match code {
                129 => Some(Signal::SIGHUP),
                143 => Some(Signal::SIGTERM),
                _ => None,
            };
            if let Some(signal) = signal {
                mise_util::cmd::signal_child_tree(pid, signal);
            }
        }
        let stopped = tokio::time::timeout_at(deadline, &mut wait).await.is_ok();
        // the shell can exit before the commands it started
        #[cfg(unix)]
        let stopped = match pid {
            Some(pid) if stopped && grouped => tokio::time::timeout_at(deadline, group_gone(pid))
                .await
                .is_ok(),
            _ => stopped,
        };
        (code, stopped)
    };
    if !stopped {
        warn!(
            "a hook did not stop within {}s of the interrupt; killing it",
            INTERRUPT_GRACE.as_secs()
        );
        #[cfg(unix)]
        if grouped && let Some(pid) = pid {
            mise_util::cmd::signal_child_tree(pid, nix::sys::signal::Signal::SIGKILL);
        }
        let _ = child.kill().await;
    }
    Err(mise_util::exit::request(code))
}

/// Returns once no process is left in the process group `pgid`.
#[cfg(unix)]
async fn group_gone(pgid: u32) {
    let pgid = nix::unistd::Pid::from_raw(pgid as i32);
    while nix::sys::signal::killpg(pgid, None) != Err(nix::errno::Errno::ESRCH) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// How long an interrupted hook gets to stop before it is killed.
const INTERRUPT_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

fn check_status(command: &str, status: std::process::ExitStatus) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        let code = match status.signal() {
            Some(1) => Some(129),
            Some(2) => Some(130),
            Some(15) => Some(143),
            _ => None,
        };
        if let Some(code) = code {
            note_interrupt(code);
            return Err(mise_util::exit::request(code));
        }
    }
    if !status.success() {
        // a shell that caught the interrupt exits with 128 plus the signal,
        // and may do so before this process has seen the signal itself
        let code = status
            .code()
            .filter(|code| matches!(code, 129 | 130 | 143))
            .or_else(|| mise_util::cancel::is_cancelled().then(interrupt_code));
        if let Some(code) = code {
            note_interrupt(code);
            return Err(mise_util::exit::request(code));
        }
        let first = command.lines().next().unwrap_or_default();
        bail!("`{first}` exited with {status}");
    }
    Ok(())
}

/// The exit code for the next interrupting signal: SIGINT, SIGTERM or SIGHUP.
/// Unlike `remote::interruptible`, it does not fail at once in a run that was
/// already interrupted, which would keep the cleanup hooks from running.
async fn next_signal() -> Result<i32> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        Ok(tokio::select! {
            _ = interrupt.recv() => 130,
            _ = terminate.recv() => 143,
            _ = hangup.recv() => 129,
        })
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
        Ok(130)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn accepts_every_shape_and_keeps_file_order() {
        let global: RemoteHooksTomlConfig = toml::from_str(
            r#"
            pre-run = "echo global"
            "#,
        )
        .unwrap();
        let project: RemoteHooksTomlConfig = toml::from_str(
            r#"
            pre-run = ["echo one", "echo two"]
            [post-run]
            run = "echo after"
            description = "turn the runners back on"
            "#,
        )
        .unwrap();
        let hooks = ControllerHooks::from_tables([
            (PathBuf::from("global.toml"), global),
            (PathBuf::from("mise.toml"), project),
        ])
        .unwrap();
        let commands = |phase| {
            hooks
                .hooks(phase)
                .iter()
                .flat_map(|hook| hook.commands.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            commands(Phase::PreRun),
            ["echo global", "echo one", "echo two"]
        );
        assert_eq!(commands(Phase::PostRun), ["echo after"]);
        assert_eq!(
            hooks.post_run[0].description.as_deref(),
            Some("turn the runners back on")
        );
        assert!(hooks.pre_host.is_empty() && hooks.post_host.is_empty());
    }

    #[test]
    fn rejects_empty_commands_and_unknown_table_keys() {
        let table: RemoteHooksTomlConfig = toml::from_str(r#"pre-host = " ""#).unwrap();
        let error = ControllerHooks::from_tables([(PathBuf::from("mise.toml"), table)])
            .unwrap_err()
            .to_string();
        assert!(error.contains("pre-host"), "{error}");
        assert!(
            toml::from_str::<RemoteHooksTomlConfig>("[post-run]\ncommand = \"echo\"\n").is_err()
        );
    }

    #[test]
    fn included_hooks_run_first() {
        let mut own: RemoteHooksTomlConfig =
            toml::from_str("[post-run]\nrun = \"echo own\"\ndescription = \"own\"\n").unwrap();
        let shared: RemoteHooksTomlConfig =
            toml::from_str("post-run = \"echo shared\"\npre-run = \"echo pre\"\n").unwrap();
        own.merge_below(shared);
        let (commands, description) = own.post_run.unwrap().into_parts();
        assert_eq!(commands, ["echo shared", "echo own"]);
        assert_eq!(description, None);
        assert_eq!(own.pre_run.unwrap().into_parts().0, ["echo pre"]);
    }

    #[cfg(unix)]
    pub(crate) mod run {
        use super::*;

        fn hooks(toml: &str) -> ControllerHooks {
            let table: RemoteHooksTomlConfig = toml::from_str(toml).unwrap();
            ControllerHooks::from_tables([(PathBuf::from("mise.toml"), table)]).unwrap()
        }

        fn host(name: &str) -> RemoteHost {
            RemoteHost {
                name: name.to_string(),
                host: format!("{name}.local"),
                user: Some("admin".to_string()),
                port: None,
                identity_file: None,
                ssh_config: None,
                source: PathBuf::from("."),
                mise_env: None,
                copy_links: false,
                copy_link: vec![],
                exclude: vec![],
                ssh_options: vec![],
                tags: ["mac", "ci"].into_iter().map(String::from).collect(),
                vars: Default::default(),
                install_mise: None,
                mise_bin: None,
                remote_mise: None,
                bootstrap_command: None,
                health_check: None,
            }
        }

        /// An interrupt marks the whole process cancelled, which would stop
        /// the other tests' hooks, so these tests take turns.
        // also held by remote_rollout's tests that cancel the run
        pub(crate) static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

        fn log_hooks(dir: &std::path::Path) -> ControllerHooks {
            let log = dir.join("log");
            let log = log.display();
            hooks(&format!(
                r#"
                pre-host = 'echo "pre $MISE_BOOTSTRAP_REMOTE_HOST $MISE_BOOTSTRAP_REMOTE_DESTINATION $MISE_BOOTSTRAP_REMOTE_TAGS" >> {log}; test "$MISE_BOOTSTRAP_REMOTE_HOST" != bad'
                post-host = 'echo "post $MISE_BOOTSTRAP_REMOTE_HOST $MISE_BOOTSTRAP_REMOTE_OUTCOME $MISE_BOOTSTRAP_REMOTE_ERROR" >> {log}'
                post-run = 'echo "run $MISE_BOOTSTRAP_REMOTE_OUTCOME $MISE_BOOTSTRAP_REMOTE_HOSTS failed=$MISE_BOOTSTRAP_REMOTE_FAILED_HOSTS" >> {log}'
                "#
            ))
            .for_run(false, vec!["good".into(), "bad".into()])
        }

        pub(crate) fn reset_interrupt() {
            mise_util::cancel::reset();
            INTERRUPT_CODE.store(0, std::sync::atomic::Ordering::SeqCst);
        }

        fn hooks_with(toml: &str) -> ControllerHooks {
            hooks(toml).for_run(false, vec!["good".into()])
        }

        fn read_log(dir: &std::path::Path) -> String {
            std::fs::read_to_string(dir.join("log")).unwrap_or_default()
        }

        #[tokio::test]
        async fn post_host_sees_success_and_failure() {
            let _turn = TURN.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let hooks = log_hooks(dir.path());
            let ok = hooks
                .around_host(&host("good"), None, async { Ok(1) })
                .await
                .unwrap();
            assert_eq!(ok, 1);
            let failed = hooks
                .around_host(&host("good"), Some("good | "), async {
                    Err::<(), _>(err!("apply broke"))
                })
                .await
                .unwrap_err();
            assert_eq!(failed.to_string(), "apply broke");
            assert_eq!(
                read_log(dir.path()),
                "pre good admin@good.local mac ci\npost good success \npre good admin@good.local mac ci\npost good failure apply broke\n"
            );
        }

        #[tokio::test]
        async fn failing_pre_host_skips_the_apply_but_not_post_host() {
            let _turn = TURN.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let hooks = log_hooks(dir.path());
            let applied = std::sync::atomic::AtomicBool::new(false);
            let error = hooks
                .around_host(&host("bad"), None, async {
                    applied.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
                .await
                .unwrap_err();
            assert!(!applied.load(std::sync::atomic::Ordering::SeqCst));
            assert!(
                error.to_string().contains("pre-host hook for bad failed"),
                "{error}"
            );
            let log = read_log(dir.path());
            assert!(
                log.contains("post bad failure pre-host hook for bad failed"),
                "{log}"
            );
        }

        #[tokio::test]
        async fn failing_post_host_fails_a_good_host() {
            let _turn = TURN.lock().await;
            let hooks = hooks("post-host = \"exit 3\"").for_run(false, vec!["good".into()]);
            let error = hooks
                .around_host(&host("good"), None, async { Ok(()) })
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("post-host hook for good failed"),
                "{error}"
            );
        }

        #[tokio::test]
        async fn an_interrupted_hook_is_an_interrupt() {
            let _turn = TURN.lock().await;
            let hooks = hooks("pre-host = \"kill -INT $$\"").for_run(false, vec!["good".into()]);
            let error = hooks
                .around_host(&host("good"), None, async { Ok(()) })
                .await
                .unwrap_err();
            assert_eq!(
                mise_util::exit::requested_exit_code(&error),
                Some(130),
                "{error:#}"
            );
            assert!(mise_util::cancel::is_cancelled());
            reset_interrupt();
        }

        #[tokio::test]
        async fn an_interrupt_in_post_host_wins_over_a_failed_apply() {
            let _turn = TURN.lock().await;
            let hooks = hooks("post-host = \"exit 130\"").for_run(false, vec!["good".into()]);
            let error = hooks
                .around_host(&host("good"), None, async {
                    Err::<(), _>(err!("apply broke"))
                })
                .await
                .unwrap_err();
            assert_eq!(
                mise_util::exit::requested_exit_code(&error),
                Some(130),
                "{error:#}"
            );
            assert!(mise_util::cancel::is_cancelled());
            reset_interrupt();
        }

        /// With two hosts at a time, a queued host can start while an
        /// interrupted host's post-host hook is still running; it must get no
        /// hooks.
        #[tokio::test]
        async fn a_host_started_after_an_interrupt_gets_no_hooks() {
            let _turn = TURN.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("log");
            let hooks = hooks(&format!(
                r#"
                pre-host = 'echo "pre $MISE_BOOTSTRAP_REMOTE_HOST" >> {log}'
                post-host = 'echo "post $MISE_BOOTSTRAP_REMOTE_HOST" >> {log}; if [ "$MISE_BOOTSTRAP_REMOTE_HOST" = a ]; then sleep 0.5; fi'
                "#,
                log = log.display()
            ))
            .for_run(false, vec!["a".into(), "b".into(), "c".into()]);
            let names = vec!["a".to_string(), "b".to_string(), "c".to_string()];
            let schedule = crate::remote_fleet::Schedule {
                parallel: 2,
                max_failures: None,
            };
            let fatal =
                |error: &jdx_err::Report| mise_util::exit::requested_exit_code(error).is_some();
            let result = crate::remote_fleet::run_hosts(&names, schedule, fatal, |index| {
                let hooks = &hooks;
                let name = names[index].clone();
                async move {
                    let host = host(&name);
                    hooks
                        .around_host(&host, None, async {
                            match index {
                                // interrupted early; its post-host takes a while
                                0 => {
                                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                    Err(mise_util::exit::request(143))
                                }
                                // finishes while a's post-host runs, freeing a slot for c
                                _ => {
                                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                                    Ok(())
                                }
                            }
                        })
                        .await
                }
            })
            .await;
            reset_interrupt();
            // c was refused with a's code, not a generic Ctrl-C
            let error = result.unwrap_err();
            assert_eq!(
                mise_util::exit::requested_exit_code(&error),
                Some(143),
                "{error:#}"
            );
            let log = std::fs::read_to_string(&log).unwrap();
            assert!(log.contains("post a") && log.contains("post b"), "{log}");
            assert!(!log.contains(" c"), "{log}");
        }

        #[tokio::test]
        async fn a_failed_remote_command_is_not_an_interrupt() {
            let _turn = TURN.lock().await;
            let hooks = hooks("post-host = \"true\"").for_run(false, vec!["good".into()]);
            let error = hooks
                .around_host(&host("good"), None, async {
                    Err::<(), _>(mise_util::exit::request(1))
                })
                .await
                .unwrap_err();
            assert_eq!(mise_util::exit::requested_exit_code(&error), Some(1));
            assert!(!mise_util::cancel::is_cancelled());
            // and a post-host interrupt still wins over it
            let hooks = hooks_with("post-host = \"exit 130\"");
            let error = hooks
                .around_host(&host("good"), None, async {
                    Err::<(), _>(mise_util::exit::request(1))
                })
                .await
                .unwrap_err();
            assert_eq!(mise_util::exit::requested_exit_code(&error), Some(130));
            reset_interrupt();
        }

        #[tokio::test]
        async fn an_interrupt_waits_for_the_commands_a_hook_started() {
            let _turn = TURN.lock().await;
            // under an outer mise task the hook shares its group, as it should
            if std::env::var_os("MISE_TASK_PGID_MANAGED").is_some() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("drained");
            // the shell exits at once on SIGTERM; the command it started takes a moment
            let hooks = hooks_with(&format!(
                "pre-host = '(trap \"sleep 0.3; touch {}\" TERM; sleep 5 & wait) & wait'",
                marker.display()
            ));
            let good = host("good");
            let run = hooks.around_host(&good, Some("good | "), async { Ok(()) });
            let signal = async {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                nix::sys::signal::raise(nix::sys::signal::Signal::SIGTERM).unwrap();
            };
            let (result, ()) = tokio::join!(run, signal);
            reset_interrupt();
            let error = result.unwrap_err();
            assert_eq!(
                mise_util::exit::requested_exit_code(&error),
                Some(143),
                "{error:#}"
            );
            assert!(
                marker.exists(),
                "returned before the hook's command stopped"
            );
        }

        #[tokio::test]
        async fn post_run_gets_the_outcome() {
            let _turn = TURN.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let hooks = log_hooks(dir.path());
            hooks
                .post_run(&RunOutcome {
                    success: false,
                    failed: vec!["bad".into()],
                    skipped: vec![],
                })
                .await
                .unwrap();
            assert_eq!(read_log(dir.path()), "run failure good bad failed=bad\n");
        }

        #[tokio::test]
        async fn dry_run_runs_nothing() {
            let _turn = TURN.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let hooks = log_hooks(dir.path()).for_run(true, vec!["bad".into()]);
            hooks
                .around_host(&host("bad"), None, async { Ok(()) })
                .await
                .unwrap();
            hooks.post_run(&RunOutcome::default()).await.unwrap();
            assert_eq!(read_log(dir.path()), "");
        }
    }
}
