//! `restart_when`: hold the restart of a running service until a check
//! passes.
//!
//! A service entry (`[bootstrap.services]`, `[bootstrap.linux.systemd.units]`,
//! `[bootstrap.macos.launchd.agents]` and `.daemons`) may name a command that
//! must exit 0 before mise restarts or stops the service's running process,
//! such as one that says a CI runner has no job. Entries that need no restart,
//! or whose service is not running, are applied at once; the rest wait here.
//!
//! All the waiting entries of one section are checked in the same loop, so
//! they wait in parallel: each is applied as soon as its own check passes,
//! and none waits for another. An entry whose check does not pass within its
//! timeout is left unchanged, so the next apply finds it still differing and
//! tries again. With `on_timeout = "fail"` the apply then fails, after the
//! other entries are applied; with `"skip"` it reports the entry as pending
//! and succeeds. `--force-restart` (or `MISE_BOOTSTRAP_FORCE_RESTART=1`)
//! restarts every entry without running its check.

use std::future::Future;
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eyre::{Result, bail};

pub use mise_config::restart_when::{RestartWhenTimeout, RestartWhenTomlConfig};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const DEFAULT_INTERVAL: Duration = Duration::from_secs(10);
/// The longest `timeout` or `interval`: far beyond any useful wait, and far
/// within what an `Instant` deadline can hold.
const MAX_DURATION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How often a wait that is still going says so.
const REPORT_EVERY: Duration = Duration::from_secs(60);

static FORCE: AtomicBool = AtomicBool::new(false);
/// Entries a timed-out `on_timeout = "skip"` check left unchanged in this
/// process, for the summary at the end of `mise bootstrap`.
static HELD: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A `restart_when` check, with its durations parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestartWhen {
    pub run: String,
    pub timeout: Duration,
    pub interval: Duration,
    pub on_timeout: RestartWhenTimeout,
}

impl RestartWhen {
    /// Validate the `restart_when` of the entry `what` (such as
    /// `daemon 'ci.runner'`).
    pub fn from_toml(what: &str, config: Option<RestartWhenTomlConfig>) -> Result<Option<Self>> {
        let Some(config) = config else {
            return Ok(None);
        };
        if config.run.trim().is_empty() {
            bail!("{what} `restart_when.run` must not be empty");
        }
        let duration = |field: &str, value: Option<&str>, default: Duration| -> Result<Duration> {
            let Some(value) = value else {
                return Ok(default);
            };
            let parsed = mise_util::duration::parse_duration(value).map_err(|err| {
                eyre::eyre!("{what} `restart_when.{field}` '{value}' is not a duration: {err}")
            })?;
            if parsed.is_zero() {
                bail!("{what} `restart_when.{field}` must be longer than 0");
            }
            if parsed > MAX_DURATION {
                bail!("{what} `restart_when.{field}` '{value}' must be at most 7 days");
            }
            Ok(parsed)
        };
        Ok(Some(Self {
            timeout: duration("timeout", config.timeout.as_deref(), DEFAULT_TIMEOUT)?,
            interval: duration("interval", config.interval.as_deref(), DEFAULT_INTERVAL)?,
            run: config.run,
            on_timeout: config.on_timeout,
        }))
    }

    /// How a plan describes the wait, such as
    /// ``until `! pgrep Runner.Worker` exits 0 (every 10s, up to 15m, then skip)``.
    pub fn describe(&self) -> String {
        format!(
            "until `{}` exits 0 (every {}, up to {}, then {})",
            self.run,
            human(self.interval),
            human(self.timeout),
            self.on_timeout.as_str()
        )
    }
}

/// Restart every gated entry without running its check, for
/// `--force-restart`.
pub fn set_force(force: bool) {
    if force {
        FORCE.store(true, Ordering::Relaxed);
    }
}

/// Whether checks are skipped: `--force-restart` was passed, or
/// `MISE_BOOTSTRAP_FORCE_RESTART` is set to a true value, as `mise bootstrap
/// remote --force-restart` sets it for nothing (it forwards the flag).
pub fn forced() -> bool {
    FORCE.load(Ordering::Relaxed)
        || std::env::var("MISE_BOOTSTRAP_FORCE_RESTART")
            .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "yes"))
}

/// Take the entries left unchanged because their check timed out with
/// `on_timeout = "skip"`, one message each.
pub fn take_held() -> Vec<String> {
    std::mem::take(&mut *HELD.lock().unwrap_or_else(|err| err.into_inner()))
}

/// One entry whose restart waits for `check`.
pub struct Gated<T> {
    /// How messages name the entry, such as `daemon ci.runner (dev.mise.ci.runner)`.
    pub name: String,
    pub check: RestartWhen,
    pub item: T,
}

/// What became of the gated entries.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Entries left unchanged after `on_timeout = "skip"`.
    pub held: Vec<String>,
}

struct Pending<T> {
    gated: Gated<T>,
    deadline: Instant,
    next_check: Instant,
    /// The check that is running now, if one is.
    running: Option<CheckProcess>,
    waiting_since: Option<Instant>,
    last_report: Option<Instant>,
}

/// What starting a check gave: the process to wait for, or, from the tests'
/// fake checks, a result at once.
enum Started {
    #[cfg(test)]
    Done(bool),
    Process(CheckProcess),
}

/// A running check. Dropping it kills the check and what it started, so a
/// check that hangs past its timeout, or one left over when an apply fails,
/// does not outlive the wait.
struct CheckProcess {
    run: String,
    child: std::process::Child,
}

impl CheckProcess {
    /// The check's result once it has exited.
    fn try_finish(&mut self) -> Result<Option<bool>> {
        Ok(self.child.try_wait()?.map(|status| {
            debug!("restart_when `{}`: {status}", self.run);
            status.success()
        }))
    }
}

impl Drop for CheckProcess {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        debug!("restart_when `{}`: stopping it", self.run);
        #[cfg(unix)]
        {
            // the check runs in a process group of its own, so this ends what
            // the shell started too
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(self.child.id() as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        #[cfg(not(unix))]
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How often to look at running checks.
const CHECK_POLL: Duration = Duration::from_millis(50);

/// The polling state shared by [`apply_when_ready`] and
/// [`apply_when_ready_blocking`].
struct Waiter<T> {
    section: String,
    pending: Vec<Pending<T>>,
    held: Vec<String>,
    failed: Vec<String>,
    dry_run: bool,
    start: fn(&str) -> Result<Started>,
}

impl<T> Waiter<T> {
    fn new(
        section: &str,
        items: Vec<Gated<T>>,
        dry_run: bool,
        start: fn(&str) -> Result<Started>,
    ) -> Self {
        let now = Instant::now();
        Self {
            section: section.to_string(),
            pending: items
                .into_iter()
                .map(|gated| Pending {
                    // `from_toml` keeps the timeout far below what an
                    // `Instant` can hold
                    deadline: now
                        .checked_add(gated.check.timeout)
                        .unwrap_or_else(|| now + MAX_DURATION),
                    next_check: now,
                    running: None,
                    waiting_since: None,
                    last_report: None,
                    gated,
                })
                .collect(),
            held: vec![],
            failed: vec![],
            dry_run,
            start,
        }
    }

    /// Start the checks that are due, collect the ones that finished, and
    /// return the entries that may be restarted now. Checks run side by
    /// side, so a slow one holds up no other entry. A dry run and
    /// `--force-restart` run no check and release the entries one per call,
    /// so that a dry run prints what it would wait for just before that
    /// entry's commands.
    fn poll(&mut self) -> Result<Vec<T>> {
        let section = self.section.clone();
        if self.dry_run || forced() {
            if self.pending.is_empty() {
                return Ok(vec![]);
            }
            let Gated { name, check, item } = self.pending.remove(0).gated;
            if self.dry_run {
                miseprintln!("wait {} before restarting {name}", check.describe());
            } else {
                warn!(
                    "{section}: {name}: --force-restart: restarting without waiting for restart_when"
                );
            }
            return Ok(vec![item]);
        }
        let mut ready = vec![];
        let mut still = vec![];
        for mut pending in std::mem::take(&mut self.pending) {
            let now = Instant::now();
            let result = match &mut pending.running {
                Some(process) => {
                    let result = process.try_finish()?;
                    if result.is_some() {
                        pending.running = None;
                    }
                    result
                }
                None if pending.next_check <= now => {
                    match (self.start)(&pending.gated.check.run)? {
                        #[cfg(test)]
                        Started::Done(passed) => Some(passed),
                        Started::Process(process) => {
                            pending.running = Some(process);
                            None
                        }
                    }
                }
                None => None,
            };
            let Gated { name, check, .. } = &pending.gated;
            if result == Some(true) {
                if pending.waiting_since.is_some() {
                    info!("{section}: {name}: restart_when passed; restarting it");
                }
                ready.push(pending.gated.item);
                continue;
            }
            // Past the deadline the entry times out, whether its last check
            // failed, is still running (dropping it stops it), or is not due
            // again until after the deadline.
            if now >= pending.deadline {
                let message = format!(
                    "{name}: restart_when `{}` did not pass within {}",
                    check.run,
                    human(check.timeout)
                );
                match check.on_timeout {
                    RestartWhenTimeout::Fail => {
                        warn!("{section}: {message}; left unchanged");
                        self.failed.push(name.clone());
                    }
                    RestartWhenTimeout::Skip => {
                        warn!(
                            "{section}: {message}; NOT restarted, it keeps its old definition \
                             until a later apply restarts it, or pass --force-restart to restart \
                             it now"
                        );
                        self.held.push(name.clone());
                        HELD.lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .push(format!("{section}: {message}; not restarted yet"));
                    }
                }
                continue;
            }
            if result == Some(false) {
                match pending.waiting_since {
                    None => {
                        info!(
                            "{section}: {name}: waiting {} before restarting it",
                            check.describe()
                        );
                        pending.waiting_since = Some(now);
                        pending.last_report = Some(now);
                    }
                    Some(since) => {
                        if pending
                            .last_report
                            .is_none_or(|last| now.duration_since(last) >= REPORT_EVERY)
                        {
                            info!(
                                "{section}: {name}: still waiting for restart_when ({} of {})",
                                human(now.duration_since(since)),
                                human(check.timeout)
                            );
                            pending.last_report = Some(now);
                        }
                    }
                }
                pending.next_check = now + check.interval;
            }
            still.push(pending);
        }
        self.pending = still;
        Ok(ready)
    }

    /// How long to sleep before something is due: a running check to look
    /// at, a check to start, or a deadline. `None` when no entry is waiting.
    fn next_delay(&self) -> Option<Duration> {
        let now = Instant::now();
        self.pending
            .iter()
            .map(|pending| {
                let due = if pending.running.is_some() {
                    now + CHECK_POLL
                } else {
                    pending.next_check
                };
                due.min(pending.deadline)
            })
            .min()
            .map(|due| due.saturating_duration_since(now))
    }

    fn finish(self) -> Result<Outcome> {
        if !self.failed.is_empty() {
            bail!(
                "{}: restart_when did not pass in time for {}, so they were left unchanged; apply \
                 again later, or pass --force-restart to restart them now",
                self.section,
                self.failed.join(", ")
            );
        }
        Ok(Outcome { held: self.held })
    }
}

/// Apply each of `items` with `apply` once its check passes, checking all of
/// them side by side. `section` names the bootstrap section in messages. An
/// error from `apply` stops at once; a timed-out check stops only after the
/// other entries are applied.
pub async fn apply_when_ready<T, F, Fut>(
    section: &str,
    items: Vec<Gated<T>>,
    dry_run: bool,
    mut apply: F,
) -> Result<Outcome>
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let mut waiter = Waiter::new(section, items, dry_run, start_check);
    loop {
        for item in waiter.poll()? {
            apply(item).await?;
        }
        match waiter.next_delay() {
            Some(delay) => tokio::time::sleep(delay).await,
            None => break,
        }
    }
    waiter.finish()
}

/// [`apply_when_ready`] for code that does not run in an async context.
pub fn apply_when_ready_blocking<T>(
    section: &str,
    items: Vec<Gated<T>>,
    dry_run: bool,
    mut apply: impl FnMut(T) -> Result<()>,
) -> Result<Outcome> {
    blocking_with(section, items, dry_run, start_check, &mut apply)
}

fn blocking_with<T>(
    section: &str,
    items: Vec<Gated<T>>,
    dry_run: bool,
    start: fn(&str) -> Result<Started>,
    apply: &mut dyn FnMut(T) -> Result<()>,
) -> Result<Outcome> {
    let mut waiter = Waiter::new(section, items, dry_run, start);
    loop {
        for item in waiter.poll()? {
            apply(item)?;
        }
        match waiter.next_delay() {
            Some(delay) => std::thread::sleep(delay),
            None => break,
        }
    }
    waiter.finish()
}

/// Start `run` through the platform shell, in a process group of its own on
/// Unix. Its output is discarded: a check that wrote more than a pipe holds
/// would otherwise stall until mise read it.
fn start_check(run: &str) -> Result<Started> {
    let (shell, flag) = if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    };
    let mut command = std::process::Command::new(shell);
    command
        .args([flag, run])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let child = command
        .spawn()
        .map_err(|err| eyre::eyre!("restart_when: could not run `{run}`: {err}"))?;
    Ok(Started::Process(CheckProcess {
        run: run.to_string(),
        child,
    }))
}

/// `15m`, `10s`, `1h30m`: whole seconds, largest units first.
fn human(duration: Duration) -> String {
    let mut secs = duration.as_secs();
    if secs == 0 {
        return format!("{}ms", duration.as_millis());
    }
    let mut out = String::new();
    for (unit, size) in [("h", 3600), ("m", 60), ("s", 1)] {
        if secs >= size {
            out.push_str(&format!("{}{unit}", secs / size));
            secs %= size;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn check(run: &str, timeout_ms: u64, on_timeout: RestartWhenTimeout) -> RestartWhen {
        RestartWhen {
            run: run.to_string(),
            timeout: Duration::from_millis(timeout_ms),
            interval: Duration::from_millis(5),
            on_timeout,
        }
    }

    fn gated(
        name: &str,
        run: &str,
        timeout_ms: u64,
        on_timeout: RestartWhenTimeout,
    ) -> Gated<String> {
        Gated {
            name: name.to_string(),
            check: check(run, timeout_ms, on_timeout),
            item: name.to_string(),
        }
    }

    /// Passes `ready` at once, `later` from its third run, and never anything else.
    fn fake_check(run: &str) -> Result<Started> {
        static LATER: AtomicUsize = AtomicUsize::new(0);
        Ok(Started::Done(match run {
            "ready" => true,
            "later" => LATER.fetch_add(1, Ordering::Relaxed) >= 2,
            _ => false,
        }))
    }

    fn run(items: Vec<Gated<String>>) -> (Result<Outcome>, Vec<String>) {
        let mut applied = vec![];
        let outcome = blocking_with("test", items, false, fake_check, &mut |item| {
            applied.push(item);
            Ok(())
        });
        (outcome, applied)
    }

    #[test]
    fn parses_durations_and_defaults() {
        let parse =
            |toml: &str| RestartWhen::from_toml("daemon 'x'", Some(toml::from_str(toml).unwrap()));
        let defaults = parse("run = \"true\"").unwrap().unwrap();
        assert_eq!(defaults.timeout, DEFAULT_TIMEOUT);
        assert_eq!(defaults.interval, DEFAULT_INTERVAL);
        assert_eq!(defaults.on_timeout, RestartWhenTimeout::Fail);
        assert_eq!(
            defaults.describe(),
            "until `true` exits 0 (every 10s, up to 15m, then fail)"
        );
        let set =
            parse("run = \"true\"\ntimeout = \"1h30m\"\ninterval = \"5s\"\non_timeout = \"skip\"")
                .unwrap()
                .unwrap();
        assert_eq!(set.timeout, Duration::from_secs(5400));
        assert_eq!(set.interval, Duration::from_secs(5));
        assert_eq!(set.on_timeout, RestartWhenTimeout::Skip);

        let err = parse("run = \"true\"\ntimeout = \"soon\"")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("daemon 'x' `restart_when.timeout` 'soon'"),
            "{err}"
        );
        let err = parse("run = \"  \"").unwrap_err().to_string();
        assert!(
            err.contains("`restart_when.run` must not be empty"),
            "{err}"
        );
        let err = parse("run = \"true\"\ninterval = \"0s\"")
            .unwrap_err()
            .to_string();
        assert!(err.contains("longer than 0"), "{err}");
        // a timeout no `Instant` deadline can hold is refused, not a panic
        let err = parse("run = \"true\"\ntimeout = \"18446744073709551615\"")
            .unwrap_err()
            .to_string();
        assert!(err.contains("at most 7 days"), "{err}");
        assert_eq!(RestartWhen::from_toml("x", None).unwrap(), None);
    }

    #[test]
    fn applies_each_entry_once_its_own_check_passes() {
        let (outcome, applied) = run(vec![
            gated("b", "later", 5_000, RestartWhenTimeout::Fail),
            gated("a", "ready", 5_000, RestartWhenTimeout::Fail),
        ]);
        assert_eq!(outcome.unwrap(), Outcome::default());
        // `a` does not wait for `b`
        assert_eq!(applied, ["a", "b"]);
    }

    #[test]
    fn skip_leaves_a_timed_out_entry_unchanged_and_reports_it() {
        let (outcome, applied) = run(vec![
            gated("busy", "never", 20, RestartWhenTimeout::Skip),
            gated("idle", "ready", 20, RestartWhenTimeout::Skip),
        ]);
        assert_eq!(outcome.unwrap().held, ["busy"]);
        assert_eq!(applied, ["idle"]);
        assert!(take_held().iter().any(|message| message.contains("busy")));
    }

    #[test]
    fn fail_applies_the_others_then_fails() {
        let (outcome, applied) = run(vec![
            gated("busy", "never", 20, RestartWhenTimeout::Fail),
            gated("idle", "ready", 20, RestartWhenTimeout::Fail),
        ]);
        let err = outcome.unwrap_err().to_string();
        assert!(err.contains("busy"), "{err}");
        assert!(err.contains("--force-restart"), "{err}");
        assert_eq!(applied, ["idle"]);
    }

    #[test]
    fn a_dry_run_runs_no_check() {
        let mut applied = vec![];
        blocking_with(
            "test",
            vec![gated("busy", "never", 20, RestartWhenTimeout::Fail)],
            true,
            |_| panic!("a dry run must not run the check"),
            &mut |item| {
                applied.push(item);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(applied, ["busy"]);
    }

    #[test]
    fn times_out_at_the_deadline_when_the_next_check_is_not_due() {
        let mut busy = gated("busy", "never", 50, RestartWhenTimeout::Skip);
        busy.check.interval = Duration::from_secs(60);
        let started = Instant::now();
        let (outcome, applied) = run(vec![busy]);
        assert_eq!(outcome.unwrap().held, ["busy"]);
        assert!(applied.is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    fn run_real(items: Vec<Gated<String>>) -> (Result<Outcome>, Vec<String>) {
        let mut applied = vec![];
        let outcome = blocking_with("test", items, false, start_check, &mut |item| {
            applied.push(item);
            Ok(())
        });
        (outcome, applied)
    }

    #[cfg(unix)]
    #[test]
    fn runs_the_check_through_the_shell() {
        let (outcome, applied) = run_real(vec![
            gated("ok", "test 1 -eq 1", 5_000, RestartWhenTimeout::Skip),
            gated("no", "exit 3", 300, RestartWhenTimeout::Skip),
        ]);
        assert_eq!(outcome.unwrap().held, ["no"]);
        assert_eq!(applied, ["ok"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_hung_check_is_stopped_at_its_deadline_and_holds_up_no_other_entry() {
        let started = Instant::now();
        let (outcome, applied) = run_real(vec![
            gated("hung", "sleep 30", 300, RestartWhenTimeout::Skip),
            gated("idle", "true", 5_000, RestartWhenTimeout::Skip),
        ]);
        assert_eq!(outcome.unwrap().held, ["hung"]);
        assert_eq!(applied, ["idle"]);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn formats_durations() {
        assert_eq!(human(Duration::from_secs(900)), "15m");
        assert_eq!(human(Duration::from_secs(5400)), "1h30m");
        assert_eq!(human(Duration::from_secs(61)), "1m1s");
        assert_eq!(human(Duration::from_millis(20)), "20ms");
    }
}
