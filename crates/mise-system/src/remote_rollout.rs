//! Rolling applies for `mise bootstrap remote`: the selected hosts go in
//! batches, and the next batch starts only once every host of the current one
//! applied and passed its health check. A batch with a failure ends the
//! rollout, so a bad change reaches one batch, not the whole fleet.
//!
//! The health check is a shell command that runs either on this machine (for
//! a check that asks another service, such as whether the host's CI runners
//! are online again) or on the host over SSH. It is retried every `interval`
//! until it exits 0 or `timeout` has passed.

use std::ops::Range;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use jdx_err::{Report, Result, bail, err};
pub use mise_config::remote::{RemoteHealthCheckTomlConfig, RemoteRolloutTomlConfig};

use crate::host::Config;
use crate::remote::{RemoteHost, SshSession};
use crate::remote_fleet::{HostOutcome, HostResult, Schedule, format_duration, run_hosts};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(10);
/// The longest timeout or interval a health check accepts.
const MAX_DURATION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Lines of a failing check's output kept for the error message.
const OUTPUT_LINES: usize = 20;

/// `[bootstrap.remote.rollout]` across config files, key by key, the most
/// local file's value first. `None` when no file has the table.
pub fn rollout_from_config(config: &Config) -> Option<RemoteRolloutTomlConfig> {
    merge_rollouts(
        config
            .config_files()
            .values()
            .filter_map(|cf| cf.bootstrap_config())
            .filter_map(|bootstrap| bootstrap.remote.rollout),
    )
}

/// The rollout tables of several files, most local first, merged key by key.
fn merge_rollouts(
    tables: impl IntoIterator<Item = RemoteRolloutTomlConfig>,
) -> Option<RemoteRolloutTomlConfig> {
    tables.into_iter().fold(None, |merged, next| {
        RemoteRolloutTomlConfig::merged(merged, Some(next))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckLocation {
    /// On the machine running `mise bootstrap remote`
    Local,
    /// On the host, over SSH
    Host,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthCheck {
    pub location: CheckLocation,
    pub command: String,
    pub timeout: Duration,
    pub interval: Duration,
}

impl HealthCheck {
    /// The check one host gets: `cli` (from the command line) replaces the
    /// host's own `health_check`, which replaces the rollout's. A timeout or
    /// interval given on the command line applies to whichever check that is;
    /// one it leaves out comes from the configured check, even when the
    /// command line replaces that check's command.
    pub fn resolve(
        cli: &RemoteHealthCheckTomlConfig,
        host: Option<&RemoteHealthCheckTomlConfig>,
        rollout: Option<&RemoteHealthCheckTomlConfig>,
    ) -> Result<Option<Self>> {
        let configured = host.or(rollout);
        let base = if cli.local.is_some() || cli.host.is_some() {
            Some(cli)
        } else {
            configured
        };
        let Some(base) = base else {
            return Ok(None);
        };
        let (location, command) = match (&base.local, &base.host) {
            (Some(command), None) => (CheckLocation::Local, command),
            (None, Some(command)) => (CheckLocation::Host, command),
            (Some(_), Some(_)) => {
                bail!("a health check runs either `local` or on the `host`, not both")
            }
            (None, None) => bail!("a health check needs a `local` or a `host` command"),
        };
        if command.trim().is_empty() {
            bail!("the health check command is empty");
        }
        let duration = |value: Option<&String>, name: &str, default: Duration| match value {
            Some(value) => parse_check_duration(value, name),
            None => Ok(default),
        };
        Ok(Some(Self {
            location,
            command: command.clone(),
            timeout: duration(
                cli.timeout
                    .as_ref()
                    .or(base.timeout.as_ref())
                    .or(configured.and_then(|check| check.timeout.as_ref())),
                "timeout",
                DEFAULT_TIMEOUT,
            )?,
            interval: duration(
                cli.interval
                    .as_ref()
                    .or(base.interval.as_ref())
                    .or(configured.and_then(|check| check.interval.as_ref())),
                "interval",
                DEFAULT_INTERVAL,
            )?,
        }))
    }

    /// Each host's check, from its name and own `health_check`, in order. A
    /// timeout or interval on the command line is checked even where no host
    /// has a check, and is refused then: it would change nothing.
    pub fn resolve_all<'a>(
        cli: &RemoteHealthCheckTomlConfig,
        hosts: impl IntoIterator<Item = (&'a str, Option<&'a RemoteHealthCheckTomlConfig>)>,
        rollout: Option<&RemoteHealthCheckTomlConfig>,
    ) -> Result<Vec<Option<Self>>> {
        if let Some(timeout) = &cli.timeout {
            parse_check_duration(timeout, "timeout")?;
        }
        if let Some(interval) = &cli.interval {
            parse_check_duration(interval, "interval")?;
        }
        let checks = hosts
            .into_iter()
            .map(|(name, own)| {
                Self::resolve(cli, own, rollout).map_err(|error| err!("{name}: {error:#}"))
            })
            .collect::<Result<Vec<_>>>()?;
        if (cli.timeout.is_some() || cli.interval.is_some()) && checks.iter().all(Option::is_none) {
            bail!(
                "--health-check-timeout and --health-check-interval need a health check, and none of the selected hosts has one: add --health-check-local or --health-check-host"
            );
        }
        Ok(checks)
    }

    /// Where the check runs, as the rollout plan says it.
    pub fn describe(&self, host: &str) -> String {
        let place = match self.location {
            CheckLocation::Local => "here".to_string(),
            CheckLocation::Host => format!("on {host}"),
        };
        format!(
            "health check {place}: {} (timeout {}, every {})",
            self.command,
            format_duration(self.timeout),
            format_duration(self.interval)
        )
    }
}

fn parse_check_duration(value: &str, name: &str) -> Result<Duration> {
    let duration = mise_util::duration::parse_duration(value)
        .map_err(|error| err!("invalid health check {name} {value:?}: {error}"))?;
    if duration.is_zero() {
        bail!("the health check {name} must be greater than zero");
    }
    // keeps the deadline arithmetic representable
    if duration > MAX_DURATION {
        bail!("the health check {name} must be at most 7 days");
    }
    Ok(duration)
}

/// The batches of `len` hosts, `size` at a time, in order.
pub fn batches(len: usize, size: usize) -> Vec<Range<usize>> {
    let size = size.max(1);
    (0..len)
        .step_by(size)
        .map(|start| start..(start + size).min(len))
        .collect()
}

/// The rollout order, one line per batch, with each host's health check.
pub fn plan_lines(
    names: &[String],
    batch_size: usize,
    checks: &[Option<HealthCheck>],
) -> Vec<String> {
    let batches = batches(names.len(), batch_size);
    let total = batches.len();
    let mut lines = vec![format!(
        "rolling apply: {} host(s) in {total} batch(es) of up to {}",
        names.len(),
        batch_size.max(1)
    )];
    for (number, batch) in batches.into_iter().enumerate() {
        let hosts = batch
            .map(|index| match &checks[index] {
                Some(check) => format!("{} ({})", names[index], check.describe(&names[index])),
                None => format!("{} (no health check)", names[index]),
            })
            .collect::<Vec<_>>();
        lines.push(format!(
            "  batch {}/{total}: {}",
            number + 1,
            hosts.join(", ")
        ));
    }
    lines
}

/// What a host's job in a rollout reports: its apply's report, and whether
/// its health check passed afterwards (`Err` holds why not).
pub struct Checked<T> {
    pub report: T,
    pub health: std::result::Result<(), String>,
}

pub struct Rolled<T> {
    /// One per host, in the order given
    pub outcomes: Vec<HostOutcome<T>>,
    pub batches: usize,
    /// The batch (counted from 1) whose failure stopped the rollout
    pub stopped_after: Option<usize>,
}

/// Run `job(index)` for each of `names` in batches of `batch_size`, every host
/// of a batch at the same time. After a batch where a host failed or came back
/// unhealthy, no later batch starts, unless `keep_going` (a dry run, which
/// changes nothing). An error for which `fatal` is true (an interrupt) ends
/// the rollout at once and is returned instead.
pub async fn run_rollout<T, F, Fut>(
    names: &[String],
    batch_size: usize,
    keep_going: bool,
    fatal: impl Fn(&Report) -> bool,
    job: F,
) -> Result<Rolled<T>>
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = Result<Checked<T>>>,
{
    let batches = batches(names.len(), batch_size);
    let total = batches.len();
    let fleet = crate::remote_fleet::FleetProgress::new(names.len(), batch_size);
    let mut outcomes = Vec::with_capacity(names.len());
    let mut stopped_after = None;
    for (number, batch) in batches.into_iter().enumerate() {
        if stopped_after.is_some() {
            outcomes.extend(batch.map(|index| HostOutcome {
                name: names[index].clone(),
                result: HostResult::Skipped,
                duration: Duration::ZERO,
                report: None,
            }));
            continue;
        }
        if total > 1 {
            info!(
                "bootstrap remote batch [{}/{total}]: {}",
                number + 1,
                names[batch.clone()].join(", ")
            );
        }
        let start = batch.start;
        let schedule = Schedule {
            parallel: batch.len(),
            max_failures: None,
        };
        let ran = run_hosts(&names[batch], schedule, &fatal, |index| {
            fleet.track(
                &names[start + index],
                Some((number + 1, total)),
                // The SSH apply and health-check futures are large in debug
                // builds. Keep them out of the buffered scheduler stack.
                Box::pin(job(start + index)),
                |result| result.as_ref().is_ok_and(|checked| checked.health.is_ok()),
            )
        })
        .await?;
        let mut failed = false;
        for outcome in ran {
            let outcome = match outcome.report {
                Some(Checked {
                    report,
                    health: Err(why),
                }) => HostOutcome {
                    name: outcome.name,
                    result: HostResult::Unhealthy(why),
                    duration: outcome.duration,
                    report: Some(report),
                },
                report => HostOutcome {
                    name: outcome.name,
                    result: outcome.result,
                    duration: outcome.duration,
                    report: report.map(|checked| checked.report),
                },
            };
            failed |= outcome.result != HostResult::Ok;
            outcomes.push(outcome);
        }
        if failed && !keep_going {
            stopped_after = Some(number + 1);
        }
    }
    fleet.finish(outcomes.iter().all(|host| host.result == HostResult::Ok));
    Ok(Rolled {
        outcomes,
        batches: total,
        stopped_after,
    })
}

/// Why a stopped rollout stopped, and which hosts it applied, failed, or never
/// started.
pub fn stopped_message<T>(rolled: &Rolled<T>) -> Option<String> {
    let stopped_after = rolled.stopped_after?;
    let mut done = vec![];
    let mut failed = vec![];
    let mut untouched = vec![];
    for outcome in &rolled.outcomes {
        match &outcome.result {
            HostResult::Ok => done.push(outcome.name.clone()),
            HostResult::Failed(why) => {
                failed.push(format!("{} (apply failed: {why})", outcome.name))
            }
            HostResult::Unhealthy(why) => failed.push(format!("{} ({why})", outcome.name)),
            HostResult::Skipped => untouched.push(outcome.name.clone()),
        }
    }
    let list = |names: Vec<String>| {
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        }
    };
    Some(format!(
        "rolling apply stopped after batch {stopped_after} of {}\n  done: {}\n  failed: {}\n  not started: {}",
        rolled.batches,
        list(done),
        list(failed),
        list(untouched)
    ))
}

/// Run `check` for `host` until it passes or its timeout has passed. `Ok(Err)`
/// is an unhealthy host, with why; `Err` is an interrupt. `batch_mode` keeps
/// SSH from prompting, as for the apply: hosts of a batch check at once.
pub async fn wait_healthy(
    host: &RemoteHost,
    check: &HealthCheck,
    connect_timeout: u16,
    batch_mode: bool,
) -> Result<std::result::Result<(), String>> {
    // the wrapper would say 130 for a run already cancelled; a hook that
    // cancelled it recorded its own code. A signal while it runs keeps its own.
    if mise_util::cancel::is_cancelled() {
        return Err(mise_util::exit::request(
            crate::remote_hooks::interrupt_code(),
        ));
    }
    crate::remote::interruptible(async {
        // a hook that cancels the run only sets a flag, which no signal wakes
        tokio::select! {
            result = wait_healthy_inner(host, check, connect_timeout, batch_mode) => Ok(result),
            () = cancelled() => Err(mise_util::exit::request(crate::remote_hooks::interrupt_code())),
        }
    })
    .await
}

/// Resolves once the run is cancelled, even by a flag no signal came with.
async fn cancelled() {
    while !mise_util::cancel::is_cancelled() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_healthy_inner(
    host: &RemoteHost,
    check: &HealthCheck,
    connect_timeout: u16,
    batch_mode: bool,
) -> std::result::Result<(), String> {
    info!("{}: running the health check", host.name);
    let started = Instant::now();
    let deadline = started + check.timeout;
    let mut attempt = 0;
    loop {
        attempt += 1;
        // the attempt after the last wait starts at the deadline: it still
        // gets a moment to run, so a check is never given up on unattempted
        let limit = deadline
            .saturating_duration_since(Instant::now())
            .max(MIN_ATTEMPT.min(check.timeout));
        // kept outside the attempt, so a timed-out one still has its output
        let tails = Tails::default();
        let failure = match tokio::time::timeout(
            limit,
            attempt_once(host, check, connect_timeout, batch_mode, &tails),
        )
        .await
        {
            Ok(Ok(None)) => {
                info!(
                    "{}: health check passed (attempt {attempt}, {})",
                    host.name,
                    format_duration(started.elapsed())
                );
                return Ok(());
            }
            Ok(Ok(Some(status))) => failure_text(&status, &tails.text()),
            Ok(Err(error)) => format!("{error:#}"),
            Err(_) => failure_text("the attempt did not finish in time", &tails.text()),
        };
        // the last wait is cut short at the deadline, where one more attempt runs
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "health check `{}` did not pass within {} ({attempt} attempt(s)): {failure}",
                check.command,
                format_duration(check.timeout)
            ));
        }
        let wait = check.interval.min(remaining);
        info!(
            "{}: health check not passing yet (attempt {attempt}); retrying in {}",
            host.name,
            format_duration(wait)
        );
        debug!("{}: health check attempt {attempt}: {failure}", host.name);
        tokio::time::sleep(wait).await;
    }
}

/// The least time an attempt gets, even one that starts at the deadline.
const MIN_ATTEMPT: Duration = Duration::from_secs(1);

/// Most bytes kept of each output stream of one attempt: the end of it.
const OUTPUT_BYTES: usize = 16 * 1024;

/// The end of each output stream of one attempt.
#[derive(Default)]
struct Tails {
    stdout: Mutex<Vec<u8>>,
    stderr: Mutex<Vec<u8>>,
}

impl Tails {
    fn text(&self) -> String {
        let mut text =
            String::from_utf8_lossy(&self.stdout.lock().unwrap()).replacen(CONNECTED, "", 1);
        text.push('\n');
        text.push_str(&String::from_utf8_lossy(&self.stderr.lock().unwrap()));
        text
    }
}

/// What a host writes before its check when `ssh` may ask something first. Its
/// arrival says that the questions are over. Never part of the check's output.
const CONNECTED: &str = "mise: connected for the health check\n";

/// Writes `$1` and runs the check in `$2` in place of itself.
const CONNECTED_SCRIPT: &str = r#"printf %s "$1"; exec sh -c "$2""#;

/// One attempt: `None` when it passed, or how it ended. Its output goes to
/// `tails`.
async fn attempt_once(
    host: &RemoteHost,
    check: &HealthCheck,
    connect_timeout: u16,
    batch_mode: bool,
    tails: &Tails,
) -> Result<Option<String>> {
    let local = check.location == CheckLocation::Local;
    // lent to `ssh` until the host's first output: the check itself asks nothing
    let mut terminal = None;
    let mut command = match check.location {
        CheckLocation::Local => local_command(&check.command),
        CheckLocation::Host => {
            let ssh = mise_util::file::which_spawnable("ssh")
                .ok_or_else(|| err!("required command 'ssh' not found"))?;
            let session = SshSession {
                relay: false,
                ssh,
                host,
                connect_timeout,
                control_path: None,
                quiet: false,
                prefix: None,
                batch_mode,
            };
            terminal = session.lend_terminal_to_connect();
            let variable = format!("MISE_REMOTE_HOST={}", host.name);
            let mut argv = vec!["env", &variable, "sh", "-c"];
            if terminal.is_some() {
                argv.extend([CONNECTED_SCRIPT, "sh", CONNECTED]);
            }
            argv.push(&check.command);
            let args = session.args(false, &argv);
            let mut command = tokio::process::Command::new(&session.ssh);
            command.args(args);
            command
        }
    };
    command
        .env("MISE_REMOTE_HOST", &host.name)
        .env("MISE_REMOTE_DESTINATION", host.destination())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // A local check runs in a process group (a job object on Windows) of its
    // own, so a timeout or an interrupt stops everything it started, not only
    // its shell. `ssh` stays in this one: it may need the terminal for a
    // passphrase, and ending it ends the command on the host.
    #[cfg(unix)]
    if local {
        command.process_group(0);
    }
    #[cfg(windows)]
    if local {
        // put in its job before it can start anything the job would miss
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED);
    }
    let mut child = command
        .spawn()
        .map_err(|error| err!("could not run the health check: {error}"))?;
    let tree = if local {
        TreeKill::new(&child)?
    } else {
        TreeKill::default()
    };
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    // read while the shell runs, so a full pipe never blocks it
    let drain = async {
        tokio::try_join!(
            output_tail(stdout, &tails.stdout, || drop(terminal.take())),
            output_tail(stderr, &tails.stderr, || ())
        )
        .map(|_| ())
    };
    tokio::pin!(drain);
    let mut drained = false;
    let status = loop {
        tokio::select! {
            result = &mut drain, if !drained => {
                result?;
                drained = true;
            }
            status = child.wait() => break status?,
        }
    };
    // nothing the check started outlives it, so retries never pile up
    drop(tree);
    if status.success() {
        // what it started may hold the pipes open, but the verdict is in
        return Ok(None);
    }
    if !drained {
        // the output is only for the error: take what arrives soon
        if let Ok(Err(error)) = tokio::time::timeout(PIPE_GRACE, &mut drain).await {
            debug!("{}: reading the health check output: {error}", host.name);
        }
    }
    Ok(Some(status.to_string()))
}

/// How long a failed check's output is still read once its shell exited: a
/// process it left running may keep the pipes open.
const PIPE_GRACE: Duration = Duration::from_millis(200);

/// Ends a local check's process tree when dropped: when its shell exits, and
/// when an attempt is dropped before that (a timeout, an interrupt).
#[derive(Default)]
struct TreeKill {
    /// The process group, 0 for none
    #[cfg(unix)]
    group: u32,
    #[cfg(windows)]
    job: Option<mise_util::windows_job::Job>,
}

impl TreeKill {
    #[cfg(unix)]
    fn new(child: &tokio::process::Child) -> Result<Self> {
        Ok(Self {
            group: child.id().unwrap_or(0),
        })
    }

    /// Put the suspended `child` in a job of its own, then let it run.
    #[cfg(windows)]
    fn new(child: &tokio::process::Child) -> Result<Self> {
        use mise_util::windows_job::{Job, resume};
        let (Some(pid), Some(handle)) = (child.id(), child.raw_handle()) else {
            return Ok(Self::default());
        };
        // A check that could outlive its timeout is not run: an error drops
        // the suspended `child`, which kills it (`kill_on_drop`).
        // SAFETY: `child` owns `handle`, which stays open for the call.
        let job = Job::tracking()
            .and_then(|job| unsafe { job.assign(handle) }.map(|()| job))
            .map_err(|error| err!("could not track the health check's processes: {error:#}"))?;
        resume(pid)?;
        Ok(Self { job: Some(job) })
    }

    #[cfg(not(any(unix, windows)))]
    fn new(_child: &tokio::process::Child) -> Result<Self> {
        Ok(Self::default())
    }
}

impl Drop for TreeKill {
    fn drop(&mut self) {
        // Once the shell is reaped, the group's id is still reserved while
        // anything it started runs; with nothing left, this finds no group.
        #[cfg(unix)]
        if let Ok(pid) = i32::try_from(self.group)
            && pid > 0
        {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.kill();
        }
    }
}

/// Read `reader` to its end, keeping at most the last [`OUTPUT_BYTES`] in
/// `tail`. `on_output` is called each time some of it arrives.
async fn output_tail(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    tail: &Mutex<Vec<u8>>,
    mut on_output: impl FnMut(),
) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt as _;
    let mut buffer = [0; 8192];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        on_output();
        let mut tail = tail.lock().unwrap();
        tail.extend_from_slice(&buffer[..read]);
        if tail.len() > OUTPUT_BYTES {
            let excess = tail.len() - OUTPUT_BYTES;
            tail.drain(..excess);
        }
    }
}

#[cfg(unix)]
fn local_command(script: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("sh");
    command.args(["-c", script]);
    command
}

#[cfg(windows)]
fn local_command(script: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("cmd");
    // as typed: argument escaping would turn its quotes into `\"`, which cmd
    // does not read as an escape. The outer quotes are the pair `/C` strips.
    command.arg("/C").raw_arg(format!("\"{script}\""));
    command
}

/// A failed attempt's status and the last lines of its output.
fn failure_text(status: &str, output: &str) -> String {
    let lines = output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    let tail = &lines[lines.len().saturating_sub(OUTPUT_LINES)..];
    if tail.is_empty() {
        status.to_string()
    } else {
        format!("{status}; output:\n    {}", tail.join("\n    "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn check(local: Option<&str>, host: Option<&str>) -> RemoteHealthCheckTomlConfig {
        RemoteHealthCheckTomlConfig {
            local: local.map(str::to_string),
            host: host.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn batches_split_hosts_in_order() {
        assert_eq!(batches(5, 2), vec![0..2, 2..4, 4..5]);
        assert_eq!(batches(2, 1), vec![0..1, 1..2]);
        assert_eq!(batches(2, 5), vec![0..2]);
        assert_eq!(batches(0, 1), Vec::<Range<usize>>::new());
    }

    #[test]
    fn a_more_local_rollout_wins_key_by_key() {
        let local = RemoteRolloutTomlConfig {
            batch_size: None,
            health_check: Some(check(Some("true"), None)),
        };
        let global = RemoteRolloutTomlConfig {
            batch_size: Some(2),
            health_check: Some(check(None, Some("false"))),
        };
        let merged = merge_rollouts([local, global]).unwrap();
        assert_eq!(merged.batch_size, Some(2));
        assert_eq!(merged.health_check.unwrap().local.as_deref(), Some("true"));
        assert!(merge_rollouts([]).is_none());
    }

    #[test]
    fn the_command_line_check_replaces_the_hosts_which_replaces_the_rollouts() {
        let rollout = RemoteHealthCheckTomlConfig {
            timeout: Some("1m".into()),
            ..check(Some("rollout"), None)
        };
        let host = check(None, Some("host"));
        let none = RemoteHealthCheckTomlConfig::default();

        let resolved = HealthCheck::resolve(&none, None, Some(&rollout))
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                resolved.location,
                resolved.command.as_str(),
                resolved.timeout
            ),
            (CheckLocation::Local, "rollout", Duration::from_secs(60))
        );
        assert_eq!(resolved.interval, DEFAULT_INTERVAL);

        let resolved = HealthCheck::resolve(&none, Some(&host), Some(&rollout))
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                resolved.location,
                resolved.command.as_str(),
                resolved.timeout
            ),
            (CheckLocation::Host, "host", DEFAULT_TIMEOUT)
        );

        // a timeout on the command line changes the configured check
        let cli = RemoteHealthCheckTomlConfig {
            timeout: Some("30s".into()),
            ..Default::default()
        };
        let resolved = HealthCheck::resolve(&cli, Some(&host), None)
            .unwrap()
            .unwrap();
        assert_eq!(
            (resolved.command.as_str(), resolved.timeout),
            ("host", Duration::from_secs(30))
        );

        let cli = check(Some("cli"), None);
        let resolved = HealthCheck::resolve(&cli, Some(&host), Some(&rollout))
            .unwrap()
            .unwrap();
        assert_eq!(resolved.command, "cli");

        assert_eq!(HealthCheck::resolve(&none, None, None).unwrap(), None);
    }

    #[test]
    fn a_check_runs_in_exactly_one_place_with_a_positive_timeout() {
        let none = RemoteHealthCheckTomlConfig::default();
        let both = check(Some("a"), Some("b"));
        assert!(HealthCheck::resolve(&none, Some(&both), None).is_err());
        let neither = RemoteHealthCheckTomlConfig {
            timeout: Some("1m".into()),
            ..Default::default()
        };
        assert!(HealthCheck::resolve(&none, Some(&neither), None).is_err());
        let zero = RemoteHealthCheckTomlConfig {
            interval: Some("0s".into()),
            ..check(Some("true"), None)
        };
        assert!(HealthCheck::resolve(&none, Some(&zero), None).is_err());
        let bad = RemoteHealthCheckTomlConfig {
            timeout: Some("soon".into()),
            ..check(Some("true"), None)
        };
        assert!(HealthCheck::resolve(&none, Some(&bad), None).is_err());
        let huge = RemoteHealthCheckTomlConfig {
            timeout: Some("18446744073709551615".into()),
            ..check(Some("true"), None)
        };
        assert!(HealthCheck::resolve(&none, Some(&huge), None).is_err());
    }

    #[test]
    fn the_plan_lists_each_batch_and_check() {
        let check = HealthCheck {
            location: CheckLocation::Host,
            command: "runners-online".into(),
            timeout: Duration::from_secs(600),
            interval: Duration::from_secs(15),
        };
        let lines = plan_lines(
            &names(&["mac1", "mac2", "mac3"]),
            2,
            &[Some(check), None, None],
        );
        assert_eq!(
            lines,
            [
                "rolling apply: 3 host(s) in 2 batch(es) of up to 2",
                "  batch 1/2: mac1 (health check on mac1: runners-online (timeout 10m00s, every 15.0s)), mac2 (no health check)",
                "  batch 2/2: mac3 (no health check)",
            ]
        );
    }

    /// Jobs that fail or come back unhealthy for the named hosts.
    async fn roll(
        hosts: &[&str],
        batch_size: usize,
        keep_going: bool,
        failing: &[&str],
        unhealthy: &[&str],
    ) -> (Rolled<usize>, Vec<usize>) {
        let names = names(hosts);
        let started = std::sync::Mutex::new(vec![]);
        let rolled = run_rollout(
            &names,
            batch_size,
            keep_going,
            |_| false,
            |index| {
                started.lock().unwrap().push(index);
                let name = hosts[index];
                let (fails, sick) = (failing.contains(&name), unhealthy.contains(&name));
                async move {
                    if fails {
                        bail!("boom");
                    }
                    Ok(Checked {
                        report: index,
                        health: if sick { Err("sick".into()) } else { Ok(()) },
                    })
                }
            },
        )
        .await
        .unwrap();
        let mut started = started.into_inner().unwrap();
        started.sort_unstable();
        (rolled, started)
    }

    fn results<T>(rolled: &Rolled<T>) -> Vec<&'static str> {
        rolled
            .outcomes
            .iter()
            .map(|outcome| match outcome.result {
                HostResult::Ok => "ok",
                HostResult::Failed(_) => "failed",
                HostResult::Unhealthy(_) => "unhealthy",
                HostResult::Skipped => "skipped",
            })
            .collect()
    }

    #[tokio::test]
    async fn an_unhealthy_host_stops_the_rollout() {
        let (rolled, started) = roll(&["a", "b", "c"], 1, false, &[], &["a"]).await;
        assert_eq!(results(&rolled), ["unhealthy", "skipped", "skipped"]);
        assert_eq!(started, [0]);
        assert_eq!(rolled.stopped_after, Some(1));
        // an unhealthy host was still applied: its report is kept
        assert_eq!(rolled.outcomes[0].report, Some(0));
        assert_eq!(
            stopped_message(&rolled).unwrap(),
            "rolling apply stopped after batch 1 of 3\n  done: none\n  failed: a (sick)\n  not started: b, c"
        );
    }

    #[tokio::test]
    async fn a_failed_apply_finishes_its_batch_then_stops() {
        let (rolled, started) = roll(&["a", "b", "c", "d", "e"], 2, false, &["d"], &[]).await;
        assert_eq!(results(&rolled), ["ok", "ok", "ok", "failed", "skipped"]);
        assert_eq!(started, [0, 1, 2, 3]);
        assert_eq!(rolled.stopped_after, Some(2));
        assert_eq!(
            stopped_message(&rolled).unwrap(),
            "rolling apply stopped after batch 2 of 3\n  done: a, b, c\n  failed: d (apply failed: boom)\n  not started: e"
        );
    }

    #[tokio::test]
    async fn a_healthy_rollout_runs_every_batch() {
        let (rolled, started) = roll(&["a", "b", "c"], 1, false, &[], &[]).await;
        assert_eq!(results(&rolled), ["ok", "ok", "ok"]);
        assert_eq!(started, [0, 1, 2]);
        assert!(stopped_message(&rolled).is_none());
    }

    #[tokio::test]
    async fn a_dry_run_keeps_going() {
        let (rolled, started) = roll(&["a", "b"], 1, true, &["a"], &[]).await;
        assert_eq!(results(&rolled), ["failed", "ok"]);
        assert_eq!(started, [0, 1]);
        assert_eq!(rolled.stopped_after, None);
    }

    #[test]
    fn failure_text_keeps_the_last_lines() {
        assert_eq!(failure_text("exit status: 1", ""), "exit status: 1");
        let output = (1..=30).map(|n| format!("line {n}\n")).collect::<String>();
        let text = failure_text("exit status: 1", &output);
        assert!(text.starts_with("exit status: 1; output:\n    line 11\n"));
        assert!(text.ends_with("line 30"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_check_retries_until_it_passes_or_times_out() {
        let temp = tempfile::tempdir().unwrap();
        let host = crate::remote::ad_hoc_host("mac1", temp.path().into(), &[]).unwrap();
        let counter = temp.path().join("count");
        // passes on the third attempt, and sees the host's name
        let command = format!(
            "test \"$MISE_REMOTE_HOST\" = mac1 || exit 9; echo x >> {0}; test $(wc -l < {0}) -ge 3",
            shell_words::quote(&counter.to_string_lossy())
        );
        let check = HealthCheck {
            location: CheckLocation::Local,
            command,
            timeout: Duration::from_secs(30),
            interval: Duration::from_millis(10),
        };
        assert_eq!(wait_healthy(&host, &check, 10, true).await.unwrap(), Ok(()));

        let check = HealthCheck {
            location: CheckLocation::Local,
            command: "echo not yet; exit 1".into(),
            timeout: Duration::from_millis(300),
            interval: Duration::from_millis(50),
        };
        let why = wait_healthy(&host, &check, 10, true)
            .await
            .unwrap()
            .unwrap_err();
        assert!(why.contains("did not pass within 300ms"), "{why}");
        assert!(why.contains("not yet"), "{why}");
    }

    /// An interval longer than the timeout still retries before the deadline.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_last_wait_ends_at_the_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let host = crate::remote::ad_hoc_host("mac1", temp.path().into(), &[]).unwrap();
        let counter = temp.path().join("count");
        let command = format!(
            "echo x >> {0}; test $(wc -l < {0}) -ge 2",
            shell_words::quote(&counter.to_string_lossy())
        );
        let check = HealthCheck {
            location: CheckLocation::Local,
            command,
            timeout: Duration::from_millis(500),
            interval: Duration::from_secs(60),
        };
        let started = Instant::now();
        assert_eq!(wait_healthy(&host, &check, 10, true).await.unwrap(), Ok(()));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// A timed-out local check takes what it started with it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_check_stops_its_children() {
        let temp = tempfile::tempdir().unwrap();
        let host = crate::remote::ad_hoc_host("mac1", temp.path().into(), &[]).unwrap();
        let marker = temp.path().join("child-ran");
        let command = format!(
            "echo starting up; (sleep 1; touch {}) & sleep 30",
            shell_words::quote(&marker.to_string_lossy())
        );
        let check = HealthCheck {
            location: CheckLocation::Local,
            command,
            timeout: Duration::from_millis(200),
            interval: Duration::from_millis(100),
        };
        let why = wait_healthy(&host, &check, 10, true)
            .await
            .unwrap()
            .unwrap_err();
        assert!(why.contains("did not finish in time"), "{why}");
        // what it printed before it hung is still reported
        assert!(why.contains("starting up"), "{why}");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!marker.exists(), "the check's child outlived it");
    }

    #[test]
    fn command_line_timing_needs_a_check() {
        let cli = RemoteHealthCheckTomlConfig {
            timeout: Some("10m".into()),
            ..Default::default()
        };
        let error = HealthCheck::resolve_all(&cli, [("mac1", None)], None).unwrap_err();
        assert!(
            format!("{error:#}").contains("need a health check"),
            "{error:#}"
        );
        let own = RemoteHealthCheckTomlConfig {
            host: Some("true".into()),
            ..Default::default()
        };
        let checks =
            HealthCheck::resolve_all(&cli, [("mac1", None), ("mac2", Some(&own))], None).unwrap();
        assert!(checks[0].is_none());
        assert_eq!(
            checks[1].as_ref().unwrap().timeout,
            Duration::from_secs(600)
        );
        // checked even with no check to apply it to
        let zero = RemoteHealthCheckTomlConfig {
            interval: Some("0s".into()),
            ..Default::default()
        };
        let error = HealthCheck::resolve_all(&zero, [("mac1", None)], None).unwrap_err();
        assert!(
            format!("{error:#}").contains("greater than zero"),
            "{error:#}"
        );
    }

    /// A hook that cancels the run wakes a check waiting between attempts.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_run_stops_a_waiting_check() {
        use crate::remote_hooks::tests::run::{TURN, reset_interrupt};
        let _turn = TURN.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let host = crate::remote::ad_hoc_host("mac1", temp.path().into(), &[]).unwrap();
        let check = HealthCheck {
            location: CheckLocation::Local,
            command: "exit 1".into(),
            timeout: Duration::from_secs(60),
            interval: Duration::from_secs(60),
        };
        let started = Instant::now();
        let (result, ()) = tokio::join!(wait_healthy(&host, &check, 10, true), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            mise_util::cancel::note_signal();
        });
        reset_interrupt();
        let error = result.unwrap_err();
        assert_eq!(mise_util::exit::requested_exit_code(&error), Some(130));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// A run a hook cancelled before the check starts ends with the hook's code.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_check_after_a_hook_cancelled_the_run_keeps_its_code() {
        use crate::remote_hooks::tests::run::{TURN, reset_interrupt};
        let _turn = TURN.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let host = crate::remote::ad_hoc_host("mac1", temp.path().into(), &[]).unwrap();
        let check = HealthCheck {
            location: CheckLocation::Local,
            command: "true".into(),
            timeout: Duration::from_secs(60),
            interval: Duration::from_secs(60),
        };
        crate::remote_hooks::note_interrupt(143);
        let result = wait_healthy(&host, &check, 10, true).await;
        reset_interrupt();
        let error = result.unwrap_err();
        assert_eq!(mise_util::exit::requested_exit_code(&error), Some(143));
    }

    /// A Ctrl-C during a check keeps its 130, even after a hook recorded
    /// another code.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_signal_during_a_check_keeps_its_code() {
        use crate::remote_hooks::tests::run::{TURN, reset_interrupt};
        let _turn = TURN.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let host = crate::remote::ad_hoc_host("mac1", temp.path().into(), &[]).unwrap();
        let check = HealthCheck {
            location: CheckLocation::Local,
            command: "sleep 30".into(),
            timeout: Duration::from_secs(60),
            interval: Duration::from_secs(60),
        };
        // the code a hook recorded, without the cancel flag that would race the signal
        crate::remote_hooks::INTERRUPT_CODE.store(143, std::sync::atomic::Ordering::SeqCst);
        let (result, ()) = tokio::join!(wait_healthy(&host, &check, 10, true), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            nix::sys::signal::raise(nix::sys::signal::Signal::SIGINT).unwrap();
        });
        reset_interrupt();
        let error = result.unwrap_err();
        assert_eq!(mise_util::exit::requested_exit_code(&error), Some(130));
    }

    /// A pass counts even while something the check started holds its output.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pass_does_not_wait_for_inherited_pipes() {
        let temp = tempfile::tempdir().unwrap();
        let host = crate::remote::ad_hoc_host("mac1", temp.path().into(), &[]).unwrap();
        let check = HealthCheck {
            location: CheckLocation::Local,
            command: "sleep 5 & exit 0".into(),
            timeout: Duration::from_millis(500),
            interval: Duration::from_millis(100),
        };
        let started = Instant::now();
        wait_healthy(&host, &check, 10, true)
            .await
            .unwrap()
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// What a failed attempt left running is stopped before the next one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_attempt_stops_what_it_left_running() {
        let temp = tempfile::tempdir().unwrap();
        let host = crate::remote::ad_hoc_host("mac1", temp.path().into(), &[]).unwrap();
        let marker = temp.path().join("child-ran");
        let check = HealthCheck {
            location: CheckLocation::Local,
            command: format!(
                "(sleep 0.3; touch {}) >/dev/null 2>&1 & exit 1",
                shell_words::quote(&marker.to_string_lossy())
            ),
            timeout: Duration::from_millis(100),
            interval: Duration::from_millis(100),
        };
        wait_healthy(&host, &check, 10, true)
            .await
            .unwrap()
            .unwrap_err();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(!marker.exists(), "a child of a failed attempt outlived it");
    }

    #[tokio::test]
    async fn only_the_end_of_the_output_is_kept() {
        let output = vec![b'x'; OUTPUT_BYTES * 3];
        let tail = Mutex::default();
        output_tail(&output[..], &tail, || ()).await.unwrap();
        assert_eq!(tail.into_inner().unwrap().len(), OUTPUT_BYTES);
    }

    #[test]
    fn the_connected_line_is_not_part_of_a_checks_output() {
        let tails = Tails::default();
        tails
            .stdout
            .lock()
            .unwrap()
            .extend(format!("motd\n{CONNECTED}not ready\n").bytes());
        assert_eq!(tails.text(), "motd\nnot ready\n\n");
    }
}
