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

use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use jdx_err::{Result, bail};

pub use mise_config::restart_when::{RestartWhenTimeout, RestartWhenTomlConfig};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const DEFAULT_INTERVAL: Duration = Duration::from_secs(10);
/// The longest `timeout` or `interval`: far beyond any useful wait, and far
/// within what an `Instant` deadline can hold.
const MAX_DURATION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How often a wait that is still going says so.
const REPORT_EVERY: Duration = Duration::from_secs(60);

/// Skips the checks when set to a true value.
pub const FORCE_ENV: &str = "MISE_BOOTSTRAP_FORCE_RESTART";

static FORCE: AtomicBool = AtomicBool::new(false);
/// Entries a timed-out `on_timeout = "skip"` check left unchanged in this
/// process, for the summary at the end of `mise bootstrap`.
static HELD: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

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
                jdx_err::err!("{what} `restart_when.{field}` '{value}' is not a duration: {err}")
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
/// [`FORCE_ENV`] is set to a true value, as a root bootstrap sets it for the
/// parts it runs as an account.
pub fn forced() -> bool {
    FORCE.load(Ordering::Relaxed)
        || std::env::var(FORCE_ENV)
            .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "yes"))
}

/// Remember a deferred activation so a pull retries the same commit. Only
/// the hashed service identity goes in the pull record, never the path.
pub(crate) fn wait_for_path(identity: String, path: &str, dry_run: bool) -> Result<()> {
    let message = format!("{identity} waits for {path}");
    miseprintln!("{message}");
    if !dry_run {
        HELD.lock()
            .unwrap_or_else(|err| err.into_inner())
            .push((identity, message));
    }
    Ok(())
}

/// Take entries waiting on a prerequisite or a timed-out restart check.
pub fn take_held() -> Vec<(String, String)> {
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
    /// When the latest check started.
    check_started: Instant,
    /// The check passed while another entry restarted and runs again before
    /// this one restarts. The deadline waits for that check.
    recheck: bool,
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
    /// The shell has exited and was reaped.
    finished: bool,
}

impl CheckProcess {
    /// The check's result once it has exited. Whatever it left running in
    /// its process group is stopped then.
    fn try_finish(&mut self) -> Result<Option<bool>> {
        if !self.exited()? {
            return Ok(None);
        }
        // the shell has exited but is not reaped yet, so its pid still names
        // the group
        self.kill_group();
        let Some(status) = self.child.try_wait()? else {
            return Ok(None);
        };
        debug!("restart_when `{}`: {status}", self.run);
        self.finished = true;
        Ok(Some(status.success()))
    }

    /// Whether the shell has exited, without reaping it: until it is reaped
    /// its pid, which names its process group, cannot be reused.
    #[cfg(unix)]
    fn exited(&self) -> Result<bool> {
        use nix::libc;
        // SAFETY: `info` is a plain C struct that `waitid` fills in, and
        // `WNOWAIT` leaves the child to be reaped by `try_wait`.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let ret = unsafe {
            libc::waitid(
                libc::P_PID,
                self.child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if ret != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // with `WNOHANG`, a child that has not exited leaves `info` zeroed
        // SAFETY: `waitid` succeeded, so `info` is initialized.
        Ok(unsafe { info.si_pid() } != 0)
    }

    #[cfg(not(unix))]
    fn exited(&self) -> Result<bool> {
        Ok(true)
    }

    /// Stop the check's process group, which holds what the shell started.
    /// The group is named by the shell's pid, so this runs only before the
    /// shell is reaped, while no other process or group can take that id.
    fn kill_group(&self) {
        #[cfg(unix)]
        {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(self.child.id() as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

impl Drop for CheckProcess {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        debug!("restart_when `{}`: stopping it", self.run);
        // the shell is not reaped yet, so its pid still names the group even
        // if it has exited
        self.kill_group();
        #[cfg(not(unix))]
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How often to look at running checks.
const CHECK_POLL: Duration = Duration::from_millis(50);

/// How long a check may run before mise says it is waiting on it.
const SLOW_CHECK: Duration = Duration::from_secs(1);

/// How long from its start the recheck of an entry whose check passed while
/// another entry restarted may take, even past the entry's deadline.
const RECHECK_GRACE: Duration = Duration::from_secs(30);

/// The polling state shared by [`apply_when_ready`] and
/// [`apply_when_ready_blocking`].
struct Waiter<T> {
    section: String,
    pending: Vec<Pending<T>>,
    held: Vec<String>,
    failed: Vec<String>,
    dry_run: bool,
    start: fn(&str) -> Result<Started>,
    /// When the latest entry finished applying. A check that started before
    /// then may have passed before that restart and gone stale during it.
    applied_at: Option<Instant>,
    /// [`RECHECK_GRACE`], shorter in tests.
    recheck_grace: Duration,
    /// The first error applying an entry. The other entries are still
    /// applied: a restart that a managed file's `notify` asked for is not
    /// asked for again by a later run.
    apply_error: Option<jdx_err::Report>,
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
                    check_started: now,
                    recheck: false,
                    waiting_since: None,
                    last_report: None,
                    gated,
                })
                .collect(),
            held: vec![],
            failed: vec![],
            dry_run,
            start,
            applied_at: None,
            apply_error: None,
            recheck_grace: RECHECK_GRACE,
        }
    }

    /// Note that an entry [`poll`](Self::poll) released has been applied,
    /// with `result`. A failure is reported now and returned by
    /// [`finish`](Self::finish).
    fn applied(&mut self, result: Result<()>) {
        self.applied_at = Some(Instant::now());
        if let Err(err) = result {
            warn!("{}: {err:#}", self.section);
            self.apply_error.get_or_insert(err);
        }
    }

    /// Start the checks that are due, collect the ones that finished, and
    /// return an entry that may be restarted now. Checks run side by side,
    /// so a slow one holds up no other entry. At most one entry is released
    /// per call, and only on a check that started after the previous entry
    /// was applied: a service that was idle before another one's restart
    /// may have taken new work during it, so its check runs again. A dry run
    /// and `--force-restart` run no check, so that a dry run prints what it
    /// would wait for just before that entry's commands.
    fn poll(&mut self) -> Result<Option<T>> {
        let section = self.section.clone();
        if self.dry_run || forced() {
            if self.pending.is_empty() {
                return Ok(None);
            }
            let Gated { name, check, item } = self.pending.remove(0).gated;
            if self.dry_run {
                miseprintln!("wait {} before restarting {name}", check.describe());
            } else {
                warn!(
                    "{section}: {name}: --force-restart: restarting without waiting for restart_when"
                );
            }
            return Ok(Some(item));
        }
        let mut ready = None;
        let mut still = vec![];
        for mut pending in std::mem::take(&mut self.pending) {
            let now = Instant::now();
            let mut result = match &mut pending.running {
                Some(process) => {
                    let result = process.try_finish()?;
                    if result.is_some() {
                        pending.running = None;
                    }
                    result
                }
                None if pending.next_check <= now => {
                    pending.check_started = now;
                    if std::mem::take(&mut pending.recheck)
                        && let Some(grace) = now.checked_add(self.recheck_grace)
                    {
                        // the other restart may have outlasted this entry's
                        // timeout, so the recheck gets a window of its own
                        pending.deadline = pending.deadline.max(grace);
                    }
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
            if result == Some(true)
                && (ready.is_some()
                    || self
                        .applied_at
                        .is_some_and(|applied| pending.check_started < applied))
            {
                // passed, but before a restart that may have changed what
                // the service is doing: check again once that restart is done
                debug!(
                    "{section}: {}: checking restart_when again",
                    pending.gated.name
                );
                result = None;
                pending.next_check = now;
                pending.recheck = true;
            }
            let Gated { name, check, .. } = &pending.gated;
            if result == Some(true) {
                if pending.waiting_since.is_some() {
                    info!("{section}: {name}: restart_when passed; restarting it");
                }
                ready = Some(pending.gated.item);
                continue;
            }
            // Past the deadline the entry times out, whether its last check
            // failed, is still running (dropping it stops it), or is not due
            // again until after the deadline.
            if now >= pending.deadline && !pending.recheck {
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
                        HELD.lock().unwrap_or_else(|err| err.into_inner()).push((
                            format!("{section}: {name}"),
                            format!("{section}: {message}; not restarted yet"),
                        ));
                    }
                }
                continue;
            }
            // a check that keeps running past `SLOW_CHECK` counts as waiting
            // too, so a hung check is reported like one that failed
            let slow = pending.running.is_some()
                && now.duration_since(pending.check_started) >= SLOW_CHECK;
            if result == Some(false) || slow {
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
            }
            if result == Some(false) {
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
        if let Some(err) = self.apply_error {
            if !self.failed.is_empty() {
                warn!(
                    "{}: restart_when did not pass in time for {}, so they were left unchanged",
                    self.section,
                    self.failed.join(", ")
                );
            }
            return Err(err);
        }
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
/// error from `apply` or a timed-out check fails the call only after the
/// other entries are applied, returning the first error from `apply` if
/// there was one.
pub async fn apply_when_ready<T, F>(
    section: &str,
    items: Vec<Gated<T>>,
    dry_run: bool,
    mut apply: F,
) -> Result<Outcome>
where
    F: AsyncFnMut(T) -> Result<()>,
{
    let mut waiter = Waiter::new(section, items, dry_run, start_check);
    loop {
        if let Some(item) = waiter.poll()? {
            let result = apply(item).await;
            waiter.applied(result);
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
    run_blocking(Waiter::new(section, items, dry_run, start), apply)
}

fn run_blocking<T>(
    mut waiter: Waiter<T>,
    apply: &mut dyn FnMut(T) -> Result<()>,
) -> Result<Outcome> {
    loop {
        if let Some(item) = waiter.poll()? {
            let result = apply(item);
            waiter.applied(result);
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
        .map_err(|err| jdx_err::err!("restart_when: could not run `{run}`: {err}"))?;
    Ok(Started::Process(CheckProcess {
        run: run.to_string(),
        child,
        finished: false,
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

    /// How many times the `counted` check has run.
    static COUNTED: AtomicUsize = AtomicUsize::new(0);

    /// Passes `ready` and `counted` at once, `later` from its third run, and
    /// never anything else.
    fn fake_check(run: &str) -> Result<Started> {
        static LATER: AtomicUsize = AtomicUsize::new(0);
        Ok(Started::Done(match run {
            "ready" => true,
            "counted" => {
                COUNTED.fetch_add(1, Ordering::Relaxed);
                true
            }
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
    fn a_failed_apply_still_applies_the_others_then_fails() {
        let mut applied = vec![];
        let outcome = blocking_with(
            "test",
            vec![
                gated("a", "ready", 5_000, RestartWhenTimeout::Fail),
                gated("b", "ready", 5_000, RestartWhenTimeout::Fail),
            ],
            false,
            fake_check,
            &mut |item| {
                applied.push(item.clone());
                if item == "a" {
                    bail!("a failed");
                }
                Ok(())
            },
        );
        assert_eq!(outcome.unwrap_err().to_string(), "a failed");
        assert_eq!(applied, ["a", "b"]);
    }

    #[test]
    fn checks_again_after_another_entry_restarts() {
        let mut applied = vec![];
        let outcome = blocking_with(
            "test",
            vec![
                gated("a", "counted", 5_000, RestartWhenTimeout::Fail),
                gated("b", "counted", 5_000, RestartWhenTimeout::Fail),
            ],
            false,
            fake_check,
            &mut |item| {
                applied.push((item, COUNTED.load(Ordering::Relaxed)));
                Ok(())
            },
        );
        assert_eq!(outcome.unwrap(), Outcome::default());
        // both pass at first, but `b` passed before `a` restarted, so `b`
        // is checked a third time before it restarts
        assert_eq!(applied, [("a".to_string(), 2), ("b".to_string(), 3)]);
    }

    #[test]
    fn a_pass_during_a_long_restart_gets_a_recheck_past_its_deadline() {
        let mut applied = vec![];
        let outcome = blocking_with(
            "test",
            vec![
                gated("a", "ready", 20, RestartWhenTimeout::Fail),
                gated("b", "ready", 20, RestartWhenTimeout::Fail),
            ],
            false,
            fake_check,
            &mut |item| {
                // restarting `a` outlasts `b`'s timeout
                if item == "a" {
                    std::thread::sleep(Duration::from_millis(50));
                }
                applied.push(item);
                Ok(())
            },
        );
        assert_eq!(outcome.unwrap(), Outcome::default());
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
        assert!(
            take_held()
                .iter()
                .any(|(_, message)| message.contains("busy"))
        );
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
    /// Passes at once the first time, so both entries pass in the same
    /// poll; after that, runs `true` as a real process, which passes on a
    /// later poll.
    #[cfg(unix)]
    fn at_once_then_a_process(run: &str) -> Result<Started> {
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        if STARTED.fetch_add(1, Ordering::Relaxed) < 2 {
            return Ok(Started::Done(true));
        }
        start_check(run)
    }

    #[cfg(unix)]
    #[test]
    fn a_recheck_gets_its_grace_after_a_restart_longer_than_the_grace() {
        // Both checks pass in the first poll, before `a` restarts for longer
        // than `b`'s 500ms timeout and the 600ms grace. `b`'s recheck starts
        // after that restart, finishes on a later poll, and still has the
        // whole grace: a grace counted from when `b` was deferred would
        // have run out during the restart.
        let check = |name: &str| Gated {
            name: name.to_string(),
            check: RestartWhen {
                run: "true".to_string(),
                timeout: Duration::from_millis(500),
                interval: Duration::from_millis(5),
                on_timeout: RestartWhenTimeout::Fail,
            },
            item: name.to_string(),
        };
        let mut waiter = Waiter::new(
            "test",
            vec![check("a"), check("b")],
            false,
            at_once_then_a_process,
        );
        waiter.recheck_grace = Duration::from_millis(600);
        let mut applied = vec![];
        let outcome = run_blocking(waiter, &mut |item| {
            if item == "a" {
                std::thread::sleep(Duration::from_millis(900));
            }
            applied.push(item);
            Ok(())
        });
        assert_eq!(outcome.unwrap(), Outcome::default());
        assert_eq!(applied, ["a", "b"]);
    }

    #[cfg(unix)]
    #[test]
    fn stops_what_a_finished_check_left_running() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("still-running");
        // the shell exits at once, leaving a helper in its process group
        let run = format!("(sleep 0.3; touch '{}') & exit 0", marker.display());
        let Started::Process(mut process) = start_check(&run).unwrap() else {
            unreachable!()
        };
        let passed = loop {
            if let Some(passed) = process.try_finish().unwrap() {
                break passed;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(passed);
        std::thread::sleep(Duration::from_millis(500));
        assert!(!marker.exists(), "the helper outlived its check");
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
