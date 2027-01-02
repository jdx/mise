//! Pull mode: a host that keeps itself converged by fetching a configuration
//! repository on a timer and applying it as root.
//!
//! `mise bootstrap pull install` pins the repository URL, the ref and a list
//! of allowed SSH signers in a root-owned directory, and installs a
//! LaunchDaemon or a systemd timer that runs `mise bootstrap pull run`.
//! Each run fetches the ref from the pinned URL, and applies the commit only
//! when its SSH signature verifies against the pinned signers and it
//! fast-forwards the last commit that applied cleanly. Nothing in the
//! repository can change the URL, the ref or the signers.
//!
//! This module holds the formats, the verification decision (pure, so it is
//! unit tested without Git), the Git operations and the service units. The
//! command line, which runs the bootstrap itself, lives in the mise binary.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use indexmap::IndexMap;
use jdx_err::{Result, WrapErr, bail, err};
use serde::{Deserialize, Serialize};

use crate::last_applied::StepCounts;

pub mod deploy;

#[cfg(windows)]
#[path = "windows_pull.rs"]
pub mod windows;

/// Only unprivileged, manual pulls can use user-owned files.
pub fn is_privileged() -> Result<bool> {
    #[cfg(windows)]
    {
        Ok(crate::windows_security::is_administrator()?)
    }
    #[cfg(not(windows))]
    {
        Ok(crate::sudo::is_root())
    }
}

/// Overrides the directory pull mode keeps its pin, state and checkout in.
pub const DIR_ENV: &str = "MISE_BOOTSTRAP_PULL_DIR";
/// The launchd label and plist name of the pull daemon.
pub const LAUNCHD_LABEL: &str = "dev.mise.bootstrap-pull";
/// The systemd unit name of the pull service, without a suffix.
pub const SYSTEMD_UNIT: &str = "mise-bootstrap-pull";
/// The ref the fetched head is stored under, before it is verified.
const CANDIDATE_REF: &str = "refs/mise-pull/candidate";
/// The ref that keeps the last good commit reachable.
const GOOD_REF: &str = "refs/mise-pull/good";
/// The log is rotated to `pull.log.1` once it grows past this.
const LOG_ROTATE_BYTES: u64 = 4 * 1024 * 1024;
/// Backoff never waits longer than this between retries of a failing commit.
const MAX_BACKOFF: Duration = Duration::from_secs(24 * 60 * 60);
/// Errors kept in the state file are cut to this many bytes.
const MAX_ERROR_BYTES: usize = 4096;
/// How often a pin with `self_update` checks for a new mise release when it
/// names no interval of its own.
pub const DEFAULT_SELF_UPDATE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// The directory pull mode uses when [`DIR_ENV`] is not set.
pub fn default_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(DIR_ENV).filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    if cfg!(windows) {
        PathBuf::from(std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into()))
            .join("mise-bootstrap-pull")
    } else if cfg!(target_os = "macos") {
        PathBuf::from("/var/db/mise/bootstrap-pull")
    } else {
        PathBuf::from("/var/lib/mise/bootstrap-pull")
    }
}

/// The files pull mode keeps in its directory.
#[derive(Debug, Clone)]
pub struct Paths {
    pub dir: PathBuf,
}

impl Paths {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }
    /// What `install` pinned: the URL, ref, signers file and interval.
    pub fn pin(&self) -> PathBuf {
        self.dir.join("pull.toml")
    }
    /// The allowed signers that `pin` names, copied here at install time.
    pub fn allowed_signers(&self, pin: &Pin) -> PathBuf {
        self.dir
            .join(format!("allowed_signers.{}", pin.allowed_signers_sha256))
    }
    pub fn state(&self) -> PathBuf {
        self.dir.join("state.json")
    }
    /// The record of the commit that last applied cleanly.
    pub fn last_applied(&self) -> PathBuf {
        self.dir.join("last-applied.json")
    }
    pub fn checkout(&self) -> PathBuf {
        self.dir.join("checkout")
    }
    pub fn log(&self) -> PathBuf {
        self.dir.join("pull.log")
    }
    pub fn lock(&self) -> PathBuf {
        self.dir.join("pull.lock")
    }
    /// The `sudo` a bootstrap acting for `user` finds first on `PATH`.
    pub fn bin(&self) -> PathBuf {
        self.dir.join("bin")
    }
}

/// What `mise bootstrap pull install` pins. A run reads only this file, never
/// the repository, to decide where to fetch from and whom to trust.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    /// The repository URL, fetched by URL on every run.
    pub repository: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_key: Option<deploy::DeployKey>,
    /// A branch name, or a full ref such as `refs/tags/live`.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// Config environments for the bootstrap (`MISE_ENV`); unset keeps the
    /// host's own miserc choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<String>>,
    /// Seconds between runs.
    pub interval_secs: u64,
    /// The mise executable the service runs.
    pub mise_bin: PathBuf,
    /// The account the bootstrap acts for: the one that would run
    /// `mise bootstrap` itself. Unset, root acts for itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Update `mise_bin` to the newest signed mise release before each apply
    /// (`mise bootstrap --self-update`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub self_update: bool,
    /// With `self_update`, how often a run that has no new commit to apply
    /// checks for a new mise release, and applies the current commit again
    /// with it. 0 checks only with an apply. Unset, as in a pin written
    /// before this existed, is [`DEFAULT_SELF_UPDATE_INTERVAL`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_update_interval_secs: Option<u64>,
    /// SHA-256 of the allowed signers, which live in
    /// `allowed_signers.<digest>` beside the pin. Naming the file by its
    /// content makes the pin and its signers one atomic change: replacing
    /// `pull.toml` switches both.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub allowed_signers_sha256: String,
    /// Only the host's installation can disable verification. A missing
    /// signer digest by itself is always an error.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_signature_verification: bool,
}

impl Pin {
    /// The full ref to fetch: `refs/heads/<ref>` unless the ref is already
    /// a full one.
    pub fn full_ref(&self) -> String {
        if self.git_ref.starts_with("refs/") {
            self.git_ref.clone()
        } else {
            format!("refs/heads/{}", self.git_ref)
        }
    }

    pub fn interval(&self) -> Duration {
        Duration::from_secs(self.interval_secs.max(1))
    }

    /// How often a run with no new commit checks for a new mise release, or
    /// `None` when only an apply updates mise, or nothing does.
    pub fn self_update_interval(&self) -> Option<Duration> {
        if !self.self_update {
            return None;
        }
        match self.self_update_interval_secs {
            None => Some(DEFAULT_SELF_UPDATE_INTERVAL),
            Some(0) => None,
            Some(secs) => Some(Duration::from_secs(secs)),
        }
    }

    pub fn load(paths: &Paths) -> Result<Self> {
        let path = paths.pin();
        let content = std::fs::read_to_string(&path).wrap_err_with(|| {
            format!(
                "pull mode is not set up: {} is missing; run `mise bootstrap pull install`",
                path.display()
            )
        })?;
        toml::from_str(&content).wrap_err_with(|| format!("parsing {}", path.display()))
    }

    pub fn validate(&self) -> Result<()> {
        crate::remote_repository::validate_origin(&self.repository)?;
        local_repository_path(&self.repository)?;
        validate_ref(&self.git_ref)?;
        if self.deploy_key.is_some() {
            deploy::github_name(&self.repository)?;
        }
        if self.skip_signature_verification {
            if !self.allowed_signers_sha256.is_empty() {
                bail!("skip_signature_verification conflicts with allowed_signers_sha256");
            }
        } else if self.allowed_signers_sha256.len() != 64
            || !self
                .allowed_signers_sha256
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            bail!("allowed_signers_sha256 must be a lowercase SHA-256 digest");
        }
        if self.interval_secs < 60 {
            bail!("the interval must be at least one minute");
        }
        match self.self_update_interval_secs {
            Some(_) if !self.self_update => {
                bail!("a self-update interval needs self-update");
            }
            Some(secs) if secs != 0 && secs < 60 => {
                bail!("the self-update interval must be 0 or at least one minute");
            }
            _ => {}
        }
        if !self.mise_bin.is_absolute() {
            bail!("the mise executable must be an absolute path");
        }
        if let Some(user) = &self.user {
            if cfg!(windows) {
                bail!("--user is not supported by bootstrap pull on Windows");
            }
            crate::bootstrap_user::validate_name(user)?;
        }
        if let Some(env) = &self.env
            && let Some(name) = env
                .iter()
                .find(|n| n.is_empty() || n.contains([',', '/', '\\']) || n.starts_with('-'))
        {
            bail!("{name:?} is not a config environment name");
        }
        Ok(())
    }
}

/// A self-update interval as the pin stores it, in seconds: 0, which turns
/// scheduled checks off, or at least one minute. A nonzero interval under a
/// minute, such as `500ms`, is refused rather than rounded down to 0.
pub fn self_update_interval_secs(every: Duration) -> Result<u64> {
    if !every.is_zero() && every < Duration::from_secs(60) {
        bail!("the self-update interval must be 0 or at least one minute");
    }
    Ok(every.as_secs())
}

/// A branch name or full ref, restricted to what `git check-ref-format`
/// accepts and never a refspec, an option or a pattern.
pub fn validate_ref(git_ref: &str) -> Result<()> {
    let bad = git_ref.is_empty()
        || git_ref.starts_with(['-', '+'])
        || git_ref.starts_with('/')
        || git_ref.ends_with('/')
        || git_ref.ends_with(".lock")
        || git_ref.ends_with('.')
        || git_ref.contains("..")
        || git_ref.contains("//")
        || git_ref.contains("@{")
        || git_ref
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c));
    if bad {
        bail!("{git_ref:?} is not a valid branch or ref name");
    }
    Ok(())
}

/// Checks an allowed signers file: at least one entry, each with a principal
/// and an SSH public key. Returns the number of entries.
pub fn validate_allowed_signers(content: &str) -> Result<usize> {
    let mut entries = 0;
    for (number, line) in content.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // principals [options] keytype base64-key [comment]
        let is_key_type = |word: &str| {
            word.starts_with("ssh-")
                || word.starts_with("ecdsa-sha2-")
                || word.starts_with("sk-ssh-")
                || word.starts_with("sk-ecdsa-sha2-")
        };
        let mut words = line.split_whitespace();
        if words.next().is_some_and(is_key_type) {
            bail!(
                "line {} of the allowed signers file starts with a key instead of a principal; write `principal ssh-ed25519 AAAA...`, as Git's gpg.ssh.allowedSignersFile does",
                number + 1
            );
        }
        if !words.any(is_key_type) {
            bail!(
                "line {} of the allowed signers file has no SSH public key",
                number + 1
            );
        }
        entries += 1;
    }
    if entries == 0 {
        bail!("the allowed signers file has no entries");
    }
    Ok(entries)
}

/// The SHA-256 digest that names an allowed signers file.
pub fn signers_digest(content: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(content.as_bytes()))
}

/// Reads the allowed signers that `pin` names, checks they are the ones it
/// pinned, and returns them.
pub fn load_allowed_signers(paths: &Paths, pin: &Pin) -> Result<String> {
    let path = paths.allowed_signers(pin);
    let content =
        std::fs::read_to_string(&path).wrap_err_with(|| format!("reading {}", path.display()))?;
    if signers_digest(&content) != pin.allowed_signers_sha256 {
        bail!(
            "{} does not match the digest in {}; reinstall with `mise bootstrap pull install`",
            path.display(),
            paths.pin().display()
        );
    }
    validate_allowed_signers(&content)?;
    Ok(content)
}

/// Removes signers files that the pin no longer names.
pub fn remove_stale_signers(paths: &Paths, pin: &Pin) -> Result<()> {
    let keep = paths.allowed_signers(pin);
    for entry in std::fs::read_dir(&paths.dir)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if (name.starts_with("allowed_signers.") || name == "allowed_signers") && path != keep {
            std::fs::remove_file(&path).wrap_err_with(|| format!("removing {}", path.display()))?;
        }
    }
    Ok(())
}

/// The result of one run, as `status` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// A new commit verified and applied.
    Applied,
    /// The ref still names the commit that last applied.
    UpToDate,
    /// The commit failed verification and was not applied.
    Rejected,
    /// The commit verified, but the bootstrap failed.
    Failed,
    /// The repository could not be fetched.
    FetchFailed,
    /// The commit failed before and its retry is not due yet.
    BackingOff,
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Applied => "applied",
            Self::UpToDate => "up to date",
            Self::Rejected => "rejected",
            Self::Failed => "failed",
            Self::FetchFailed => "fetch failed",
            Self::BackingOff => "backing off",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub started_at: String,
    pub finished_at: String,
    pub outcome: Outcome,
    /// The commit the ref named, when the fetch got that far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorRecord {
    pub at: String,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub message: String,
}

/// What the last run that started the bootstrap did, kept in `state.json`
/// so `status` can answer without root. It holds no bootstrap output, no
/// secret input and no environment values: only times, the commit, mise
/// versions and resource counts by kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyRecord {
    pub started_at: String,
    pub finished_at: String,
    /// [`Outcome::Applied`] or [`Outcome::Failed`].
    pub outcome: Outcome,
    pub commit: String,
    /// The mise that ran the bootstrap, after any self-update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mise_version: Option<String>,
    /// The version `--self-update` replaced, when the update changed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mise_updated_from: Option<String>,
    /// Resource counts by kind (`package`, `file`, ...) from the record the
    /// bootstrap itself writes when it finishes (see
    /// [`crate::last_applied`]). Empty when the bootstrap failed or counted
    /// nothing.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub steps: IndexMap<String, StepCounts>,
}

impl ApplyRecord {
    /// Seconds from start to finish, when both times parse.
    pub fn duration_secs(&self) -> Option<u64> {
        let parse = |time: &str| time.parse::<jiff::Timestamp>().ok();
        let started = parse(&self.started_at)?;
        let finished = parse(&self.finished_at)?;
        u64::try_from(finished.duration_since(started).as_secs()).ok()
    }

    /// One line for `status`: the outcome, commit, time, duration and mise.
    pub fn describe(&self) -> String {
        let mut line = format!("{} {} at {}", self.outcome, self.commit, self.finished_at);
        if let Some(secs) = self.duration_secs() {
            line.push_str(&format!(" in {}", format_secs(secs)));
        }
        if let Some(version) = &self.mise_version {
            line.push_str(&format!(" with mise {version}"));
            if let Some(from) = &self.mise_updated_from {
                line.push_str(&format!(" (self-updated from {from})"));
            }
        }
        line
    }

    /// The resource counts for `status`: totals, then the kinds that
    /// changed.
    pub fn describe_steps(&self) -> Option<String> {
        let mut total = StepCounts::default();
        for step in self.steps.values() {
            total.changed += step.changed;
            total.unchanged += step.unchanged;
            total.unknown += step.unknown;
        }
        // hooks are counted under their kind with no resources, so a
        // bootstrap of only hooks and tasks has kinds but nothing to count
        if total == StepCounts::default() {
            return None;
        }
        let mut line = format!("{} changed, {} unchanged", total.changed, total.unchanged);
        if total.unknown > 0 {
            line.push_str(&format!(", {} unknown", total.unknown));
        }
        let changed = self
            .steps
            .iter()
            .filter(|(_, step)| step.changed > 0)
            .map(|(kind, step)| format!("{kind} {}", step.changed))
            .collect::<Vec<_>>();
        if !changed.is_empty() {
            line.push_str(&format!(" ({})", changed.join(", ")));
        }
        Some(line)
    }
}

/// A short duration such as `42s`, `3m12s` or `1h05m`.
pub fn format_secs(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// The version in what `mise --version` prints, such as
/// `2026.12.1 macos-arm64 (2026-12-01)`.
pub fn parse_version_output(stdout: &str) -> Option<String> {
    let line = stdout.lines().rev().find(|line| !line.trim().is_empty())?;
    let version = line.split_whitespace().next()?;
    version
        .starts_with(|c: char| c.is_ascii_digit())
        .then(|| version.to_string())
}

/// What pull mode remembers between runs, in `state.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Opaque identifiers for skipped restarts. Never persist check commands.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_restarts: Vec<String>,
    /// The commit that last applied cleanly; the checkout is kept on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub good_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub good_at: Option<String>,
    /// The record written when `good_commit` applied, kept so a missing
    /// `last-applied.json` is rewritten with what actually ran rather
    /// than the current pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub good_record: Option<LastApplied>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<RunRecord>,
    /// The last run that started the bootstrap, kept while later runs find
    /// nothing new.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_apply: Option<ApplyRecord>,
    /// The most recent error; cleared when a commit applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<ErrorRecord>,
    /// The commit whose bootstrap failed, and how many runs in a row it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_commit: Option<String>,
    #[serde(default)]
    pub failures: u32,
    /// Unix seconds before which `failed_commit` is not tried again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u64>,
    /// Unix seconds of the last successful check for a new mise release,
    /// with an apply or on the pin's self-update interval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_update_checked_at: Option<u64>,
    /// The applied commit, or the first one to apply, when an update
    /// installed a new mise and the commit has not applied with it yet. Cleared only by an apply that
    /// succeeds, so a failed one is retried, with the backoff, even though
    /// the next check finds no newer release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reapply_pending: Option<String>,
    /// The pinned mise's version before the update that set
    /// `reapply_pending`. A run that finds it unchanged knows the update
    /// never replaced mise, as when the run stopped before the swap, and
    /// checks again rather than applying with the same mise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reapply_from: Option<String>,
}

impl State {
    pub fn load(paths: &Paths) -> Result<Self> {
        match std::fs::read_to_string(paths.state()) {
            Ok(content) => serde_json::from_str(&content)
                .wrap_err_with(|| format!("parsing {}", paths.state().display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).wrap_err_with(|| format!("reading {}", paths.state().display())),
        }
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        write_file(&paths.state(), serde_json::to_string_pretty(self)?, 0o644)
    }

    /// Records that applying `commit`, or updating mise for it, failed: the
    /// commit is retried on the next run, then after a growing [`backoff`].
    pub fn record_failure(&mut self, commit: &str, interval: Duration, now: u64) {
        self.failures = if self.failed_commit.as_deref() == Some(commit) {
            self.failures.saturating_add(1)
        } else {
            1
        };
        self.failed_commit = Some(commit.to_string());
        self.retry_after = Some(now + backoff(self.failures, interval).as_secs());
    }

    /// Whether a run whose ref still names the applied `commit` checks for a
    /// new mise release now.
    pub fn self_update_check(&self, pin: &Pin, commit: &str, now: u64) -> SelfUpdateCheck {
        let retry = (self.failed_commit.as_deref() == Some(commit))
            .then_some(self.retry_after)
            .flatten();
        // a failed apply with the new mise, or a failed update, backs off
        // like a failed apply of the commit
        let backing_off = retry.filter(|until| now < *until);
        // the commit has not applied with the mise an earlier check
        // installed: apply it, whatever the pin now says
        if self.reapply_pending.as_deref() == Some(commit) {
            return match backing_off {
                Some(until) => SelfUpdateCheck::BackOff { until },
                None => SelfUpdateCheck::Reapply,
            };
        }
        let Some(every) = pin.self_update_interval() else {
            return SelfUpdateCheck::Off;
        };
        if retry.is_some() {
            return match backing_off {
                Some(until) => SelfUpdateCheck::BackOff { until },
                None => SelfUpdateCheck::Due,
            };
        }
        // a timer that fires a little early still checks on time, but a
        // short self-update interval is not made due at once by a long run
        // interval
        let slack = (pin.interval().as_secs() / 10).min(every.as_secs() / 10);
        match self.self_update_checked_at {
            Some(at) if now.saturating_add(slack) < at.saturating_add(every.as_secs()) => {
                SelfUpdateCheck::NotDue
            }
            _ => SelfUpdateCheck::Due,
        }
    }
}

/// What a run with nothing new to apply does about updating mise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfUpdateCheck {
    /// The pin does not update mise between applies.
    Off,
    /// The last check was recent enough.
    NotDue,
    /// The last update, or the apply after it, failed and its retry is not
    /// due yet.
    BackOff { until: u64 },
    /// Check for a new release now.
    Due,
    /// An earlier check installed a new mise, and the commit has not applied
    /// with it yet: apply it again, without checking.
    Reapply,
}

/// The record of the commit pull mode last applied cleanly, in
/// `last-applied.json`. Other tools read it to report a fleet's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastApplied {
    /// Bumped on an incompatible change.
    pub format: u32,
    /// Always `pull` for a record that pull mode writes.
    pub source: String,
    pub repository: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub commit: String,
    /// The principal from the allowed signers file that signed the commit.
    pub signer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<String>>,
    /// The account the bootstrap acted for, when the pin names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    pub applied_at: String,
    pub mise_version: String,
    pub hostname: String,
}

impl LastApplied {
    pub fn load(paths: &Paths) -> Option<Self> {
        let text = std::fs::read_to_string(paths.last_applied()).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        write_file(
            &paths.last_applied(),
            serde_json::to_string_pretty(self)?,
            0o644,
        )
    }
}

/// What the signature check found on a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signature {
    /// The host explicitly disabled verification at install time.
    Skipped,
    /// Signed by a key the allowed signers file lists for this principal.
    Good {
        principal: String,
    },
    Unsigned,
    /// A valid signature from a key that is not an allowed signer.
    UnknownSigner {
        fingerprint: String,
    },
    /// Anything else: a bad, expired or unverifiable signature.
    Invalid {
        status: String,
    },
}

/// Where the fetched commit sits relative to the last good one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// Nothing has applied yet.
    First,
    Same,
    /// A descendant of the last good commit.
    FastForward,
    /// An ancestor of the last good commit: the ref was moved back.
    Rewind,
    /// Neither: the history was rewritten.
    Diverged,
}

/// The facts a run gathers before it decides what to do with a commit.
#[derive(Debug, Clone)]
pub struct Observed<'a> {
    /// The URL that `install` pinned.
    pub pinned_url: &'a str,
    /// The checkout's `origin`, which must still be the pinned URL.
    pub checkout_origin: Option<&'a str>,
    pub commit: &'a str,
    pub signature: &'a Signature,
    pub relation: Relation,
    pub state: &'a State,
    /// Unix seconds.
    pub now: u64,
    /// Apply even when the commit already applied or is backing off.
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// The ref names the commit that last applied cleanly.
    UpToDate,
    /// The commit failed before; wait until the given Unix time.
    BackOff {
        until: u64,
    },
    Apply {
        principal: Option<String>,
    },
    Reject(Rejection),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    UrlChanged { pinned: String, found: String },
    Unsigned,
    UnknownSigner { fingerprint: String },
    InvalidSignature { status: String },
    Rewind,
    Diverged,
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UrlChanged { pinned, found } => write!(
                f,
                "the checkout's origin is {found:?}, not the pinned {pinned:?}; pull mode never follows a changed URL. Reinstall with `mise bootstrap pull install` to change it"
            ),
            Self::Unsigned => f.write_str("the commit is not signed"),
            Self::UnknownSigner { fingerprint } => write!(
                f,
                "the commit is signed by {fingerprint}, which is not in the allowed signers file"
            ),
            Self::InvalidSignature { status } => {
                write!(f, "the commit's signature did not verify ({status})")
            }
            Self::Rewind => f.write_str(
                "the ref moved back to an ancestor of the last good commit; pull mode only moves forward",
            ),
            Self::Diverged => f.write_str(
                "the commit does not descend from the last good commit (was the history rewritten?); pull mode only fast-forwards",
            ),
        }
    }
}

/// Decides what a run does with the commit it fetched. Every path that does
/// not end in [`Decision::Apply`] leaves the host as it is.
///
/// The checks run in this order: the pinned URL, then whether the commit
/// already applied or is backing off, then its signature, then its history.
/// A commit that already applied was verified when it applied, and a forced
/// run is verified like any other.
pub fn decide(observed: &Observed<'_>) -> Decision {
    if let Some(found) = observed.checkout_origin
        && found != observed.pinned_url
    {
        return Decision::Reject(Rejection::UrlChanged {
            pinned: observed.pinned_url.to_string(),
            found: found.to_string(),
        });
    }
    if !observed.force {
        if observed.relation == Relation::Same {
            return Decision::UpToDate;
        }
        if observed.state.failed_commit.as_deref() == Some(observed.commit)
            && let Some(until) = observed.state.retry_after
            && observed.now < until
        {
            return Decision::BackOff { until };
        }
    }
    let principal = match observed.signature {
        Signature::Good { principal } => Some(principal.clone()),
        Signature::Skipped => None,
        Signature::Unsigned => return Decision::Reject(Rejection::Unsigned),
        Signature::UnknownSigner { fingerprint } => {
            return Decision::Reject(Rejection::UnknownSigner {
                fingerprint: fingerprint.clone(),
            });
        }
        Signature::Invalid { status } => {
            return Decision::Reject(Rejection::InvalidSignature {
                status: status.clone(),
            });
        }
    };
    match observed.relation {
        Relation::First | Relation::Same | Relation::FastForward => Decision::Apply { principal },
        Relation::Rewind => Decision::Reject(Rejection::Rewind),
        Relation::Diverged => Decision::Reject(Rejection::Diverged),
    }
}

/// How long to wait before retrying a commit that has failed `failures`
/// runs in a row: the next run after the first failure, then doubling the
/// wait, up to a day.
pub fn backoff(failures: u32, interval: Duration) -> Duration {
    if failures <= 1 {
        return Duration::ZERO;
    }
    let factor = 1u64
        .checked_shl(failures.saturating_sub(1).min(30))
        .unwrap_or(u64::MAX);
    let wait = interval
        .as_secs()
        .saturating_mul(factor.saturating_sub(1))
        // a timer that fires a little early still retries on time
        .saturating_sub(interval.as_secs() / 10);
    Duration::from_secs(wait).min(MAX_BACKOFF)
}

/// Cuts an error message to what the state file keeps.
pub fn truncate_error(message: &str) -> String {
    if message.len() <= MAX_ERROR_BYTES {
        return message.to_string();
    }
    let mut end = MAX_ERROR_BYTES;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &message[..end])
}

/// Unix seconds now.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// RFC 3339 UTC time for a Unix second.
pub fn rfc3339(secs: u64) -> String {
    let time = jiff::Timestamp::from_second(secs as i64).unwrap_or_default();
    format!("{time:.0}")
}

// --- the directory and its files ---------------------------------------

/// Writes `content` to `path` through a temporary file in the same
/// directory, so a reader never sees a partial file and a link planted at
/// `path` is replaced rather than followed.
pub fn write_file(path: &Path, content: impl AsRef<[u8]>, mode: u32) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| err!("{} has no parent directory", path.display()))?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)
        .wrap_err_with(|| format!("creating a file in {}", dir.display()))?;
    temp.write_all(content.as_ref())?;
    temp.as_file().sync_all()?;
    set_mode(temp.path(), mode)?;
    #[cfg(windows)]
    windows::own_new_input(temp.path())?;
    temp.persist(path)
        .map_err(|err| err.error)
        .wrap_err_with(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .wrap_err_with(|| format!("setting the mode of {}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// Creates the pull directory, readable by everyone so `status` works
/// without root. As root, the part of the path that already exists is
/// checked first, so a refused directory is never created into or changed,
/// and only directories this creates get their mode set.
pub fn create_dir(paths: &Paths) -> Result<()> {
    #[cfg(windows)]
    if is_privileged()? {
        return windows::check_dir(&paths.dir, true);
    }
    #[cfg(unix)]
    if nix::unistd::geteuid().is_root()
        && let Some(existing) = paths.dir.ancestors().find(|a| a.exists())
    {
        check_root_only_path(existing)?;
    }
    let missing = paths
        .dir
        .ancestors()
        .take_while(|a| !a.exists())
        .map(Path::to_path_buf)
        .collect::<Vec<_>>();
    std::fs::create_dir_all(&paths.dir)
        .wrap_err_with(|| format!("creating {}", paths.dir.display()))?;
    for dir in missing.iter().rev() {
        set_mode(dir, 0o755)?;
    }
    #[cfg(unix)]
    if nix::unistd::geteuid().is_root() {
        check_root_only_path(&paths.dir)?;
    }
    Ok(())
}

/// When running as root, every file a run trusts must be root's alone: the
/// directory, the pin and the allowed signers, and every directory above
/// them. Another user who could edit any of them could choose what root runs.
///
/// Call it before reading the pin, and [`check_signers_root_owned`] once the
/// pin names its signers file.
pub fn check_root_owned(paths: &Paths) -> Result<()> {
    if !is_privileged()? {
        return Ok(());
    }
    #[cfg(windows)]
    windows::check_dir(&paths.dir, false)?;
    #[cfg(unix)]
    check_root_only_path(&paths.dir)?;
    check_root_only_file(&paths.pin())
}

pub fn check_signers_root_owned(paths: &Paths, pin: &Pin) -> Result<()> {
    if !is_privileged()? {
        return Ok(());
    }
    check_root_only_file(&paths.allowed_signers(pin))
}

#[cfg(windows)]
pub fn check_root_only_path(path: &Path) -> Result<()> {
    windows::check_admin_path(path)
}

#[cfg(windows)]
pub fn check_root_only_file(path: &Path) -> Result<()> {
    check_root_only_path(path)
}

/// Whether only root can change what `meta` describes: owned by root, and
/// writable by neither its group, whatever group that is, nor others. Group 0
/// can have members besides root.
#[cfg(unix)]
fn root_only(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.uid() == 0 && meta.mode() & 0o022 == 0
}

#[cfg(unix)]
fn refuse(path: &Path, meta: &std::fs::Metadata) -> jdx_err::Report {
    use std::os::unix::fs::MetadataExt;
    err!(
        "refusing {}: it must be owned by root and writable only by root (owner {}, mode {:o})",
        path.display(),
        meta.uid(),
        meta.mode() & 0o7777
    )
}

/// Checks that only root can change `path` or what it resolves to. The path
/// is resolved one component at a time, the way the kernel does, and every
/// directory and file entered on the way must be root's alone, including the
/// directories inside a link's target. A symbolic link, such as macOS's
/// `/var`, is followed only when root owns it. A sticky directory such as
/// `/tmp` is refused: another user could have created what sits in it.
///
/// On macOS each of them, links included, must also have no access control
/// list entry that lets anyone but root change it, since an entry can grant
/// what the mode bits deny. A list that cannot be read is refused. Linux
/// needs no such check: a POSIX ACL caps every named entry at the mask that
/// the group mode bits show, so a mode with no group write covers them.
#[cfg(unix)]
pub fn check_root_only_path(path: &Path) -> Result<()> {
    walk_path(path, check_root_only_component).map(|_| ())
}

/// The first directory, link or file that makes [`check_root_only_path`]
/// refuse `path`. `None` when it accepts the path, or when it failed for
/// another reason, such as a file that does not exist.
#[cfg(unix)]
pub fn first_not_root_only(path: &Path) -> Option<PathBuf> {
    let refused = std::cell::RefCell::new(None);
    let _ = walk_path(path, |path, meta| {
        check_root_only_component(path, meta)
            .inspect_err(|_| *refused.borrow_mut() = Some(path.to_path_buf()))
    });
    refused.into_inner()
}

/// What [`check_root_only_path`] asks of each directory, link and file.
#[cfg(unix)]
fn check_root_only_component(path: &Path, meta: &std::fs::Metadata) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    // Linux reports every link as mode 0777, and a link's own mode means
    // nothing: only a writer of its directory, which was checked before
    // it, or an ACL entry can replace it
    let owner_ok = if meta.file_type().is_symlink() {
        meta.uid() == 0
    } else {
        root_only(meta)
    };
    if !owner_ok {
        return Err(refuse(path, meta));
    }
    #[cfg(target_os = "macos")]
    if let Some(entry) = crate::macos_acl::others_can_change(path)
        .wrap_err_with(|| format!("refusing {}", path.display()))?
    {
        bail!("refusing {}: {entry}", path.display());
    }
    Ok(())
}

/// Resolves `path` component by component, asking `trusted` about each
/// directory entered, each link followed, and the final file, root first, and
/// returning the first refusal. Returns the resolved path.
#[cfg(unix)]
fn walk_path(
    path: &Path,
    trusted: impl Fn(&Path, &std::fs::Metadata) -> Result<()>,
) -> Result<PathBuf> {
    use std::collections::VecDeque;
    use std::path::Component;
    // the most links the kernel follows while resolving one path
    const MAX_LINKS: usize = 40;
    if !path.is_absolute() {
        bail!("{} is not an absolute path", path.display());
    }
    let check = |path: &Path| -> Result<std::fs::Metadata> {
        let meta = std::fs::symlink_metadata(path)
            .wrap_err_with(|| format!("checking {}", path.display()))?;
        trusted(path, &meta)?;
        Ok(meta)
    };
    let mut resolved = PathBuf::from("/");
    check(&resolved)?;
    let mut pending: VecDeque<PathBuf> = path
        .components()
        .map(|c| PathBuf::from(c.as_os_str()))
        .collect();
    let mut links = 0;
    while let Some(component) = pending.pop_front() {
        match component.components().next() {
            Some(Component::RootDir) => resolved = PathBuf::from("/"),
            Some(Component::ParentDir) => {
                resolved.pop();
            }
            Some(Component::Normal(name)) => {
                let next = resolved.join(name);
                let meta = check(&next)?;
                if meta.file_type().is_symlink() {
                    links += 1;
                    if links > MAX_LINKS {
                        bail!("resolving {}: too many symbolic links", path.display());
                    }
                    let target = std::fs::read_link(&next)
                        .wrap_err_with(|| format!("reading {}", next.display()))?;
                    for c in target.components().rev() {
                        pending.push_front(PathBuf::from(c.as_os_str()));
                    }
                } else {
                    resolved = next;
                }
            }
            _ => {}
        }
    }
    Ok(resolved)
}

/// The directory a pinned local repository names, or `None` for a URL or an
/// scp-style address. A `file://` URL is decoded the way Git decodes it, so
/// `file:///srv/fleet%20config` and `file://localhost/srv/fleet` name the
/// directories Git fetches from.
pub fn local_repository_path(repository: &str) -> Result<Option<PathBuf>> {
    if repository
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file://"))
    {
        // Git passes the decoded path on as it is, `..` and all, and follows
        // links before it applies `..`, while URL parsing drops those
        // segments: the path checked would not be the path fetched
        let raw = &repository[7..];
        let path = raw.find('/').map_or("", |slash| &raw[slash..]);
        if raw.contains(['?', '#'])
            || path
                .split('/')
                .map(|segment| segment.to_ascii_lowercase().replace("%2e", "."))
                .any(|segment| segment == "." || segment == "..")
        {
            bail!(
                "{repository}: pin a file URL without `.` or `..` segments, a query, or a fragment"
            );
        }
        let url = url::Url::parse(repository)
            .wrap_err_with(|| format!("{repository} is not a valid file URL"))?;
        let path = url
            .to_file_path()
            .map_err(|()| err!("{repository} does not name a local path"))?;
        return Ok(Some(path));
    }
    Ok(Path::new(repository)
        .is_absolute()
        .then(|| PathBuf::from(repository)))
}

/// As root, a local repository must be root's alone. Fetching from a path
/// runs `git upload-pack` in that repository, before any signature is
/// checked, and it reads the repository's own config: whoever could edit
/// that could choose what root runs.
pub fn check_local_repository_root_owned(pin: &Pin) -> Result<()> {
    if !is_privileged()? {
        return Ok(());
    }
    let Some(repo) = local_repository_path(&pin.repository)? else {
        return Ok(());
    };
    check_repository(&repo)
}

fn check_repository(repo: &Path) -> Result<()> {
    check_root_only_path(repo)?;
    let dot_git = repo.join(".git");
    let git_dir = match std::fs::symlink_metadata(&dot_git) {
        Ok(meta) if meta.is_dir() => dot_git,
        Ok(_) => bail!(
            "refusing {}: it points to a Git directory elsewhere; pin a plain or bare repository",
            dot_git.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => repo.to_path_buf(),
        Err(e) => return Err(e.into()),
    };
    check_root_only_path(&git_dir)?;
    for name in ["config", "config.worktree", "commondir"] {
        let path = git_dir.join(name);
        if std::fs::symlink_metadata(&path).is_ok() {
            check_root_only_file(&path)?;
        }
    }
    Ok(())
}

/// [`check_root_only_path`] for a file that must not itself be a link.
#[cfg(unix)]
pub fn check_root_only_file(path: &Path) -> Result<()> {
    let meta =
        std::fs::symlink_metadata(path).wrap_err_with(|| format!("checking {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!(
            "refusing {}: it is a symbolic link; pull mode reads only root-owned files",
            path.display()
        );
    }
    check_root_only_path(path)
}

/// Service definitions are host-wide, even for a custom pull directory.
/// Only root takes this lock. Keep it outside directories purge can remove.
#[cfg(unix)]
pub fn try_service_lock() -> Result<Option<fslock::LockFile>> {
    // macOS allows the daemon group to write /var/run.
    let dir = if cfg!(target_os = "macos") {
        Path::new("/var/db")
    } else {
        Path::new("/var/run")
    };
    #[cfg(unix)]
    check_root_only_path(dir)?;
    let mut lock = open_lock(&dir.join("mise-bootstrap-pull.lock"))?;
    Ok(lock.try_lock()?.then_some(lock))
}

/// Holds the run lock until dropped. Returns `None` when another run holds it.
pub fn try_lock(paths: &Paths) -> Result<Option<fslock::LockFile>> {
    let mut lock = open_lock(&paths.lock())?;
    Ok(lock.try_lock()?.then_some(lock))
}

/// Waits for the run lock, so no run is fetching or applying while the
/// caller changes the pull directory.
pub fn lock(paths: &Paths) -> Result<fslock::LockFile> {
    let mut lock = open_lock(&paths.lock())?;
    lock.lock()?;
    Ok(lock)
}

/// Opens the lock file, which only its owner can open. `flock` needs no
/// write access, so a lock file other users could read would let any of
/// them hold the lock and stop every run.
fn open_lock(path: &Path) -> Result<fslock::LockFile> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(path)
            .wrap_err_with(|| format!("opening {}", path.display()))?;
        // a lock file an earlier version created may be readable by others
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .wrap_err_with(|| format!("restricting {}", path.display()))?;
    }
    fslock::LockFile::open(path).wrap_err_with(|| format!("opening {}", path.display()))
}

/// Opens the log for appending, rotating it to `pull.log.1` first once it
/// grows past a few MiB. Only root can read it: a bootstrap's output can
/// name secrets.
pub fn open_log(paths: &Paths) -> Result<std::fs::File> {
    let log = paths.log();
    if std::fs::metadata(&log).is_ok_and(|m| m.len() > LOG_ROTATE_BYTES) {
        let _ = std::fs::rename(&log, paths.dir.join("pull.log.1"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(nix::libc::O_NOFOLLOW);
    }
    options
        .open(&log)
        .wrap_err_with(|| format!("opening {}", log.display()))
}

// --- Git ---------------------------------------------------------------

/// The programs pull mode runs before a commit is verified, and the `PATH`
/// it gives them.
#[derive(Debug, Clone)]
struct Tools {
    git: PathBuf,
    ssh_keygen: PathBuf,
    /// Set as root: only the directories that root alone can change.
    path: Option<std::ffi::OsString>,
}

/// As root, Git, `ssh-keygen` and the `ssh` that Git starts must come from
/// directories that only root can change. On a Homebrew host
/// `/opt/homebrew/bin` belongs to a user, who could otherwise plant a `git`
/// that runs as root before any signature is checked. Other users get the
/// programs on their `PATH`.
fn tools() -> Result<&'static Tools> {
    static TOOLS: std::sync::OnceLock<std::result::Result<Tools, String>> =
        std::sync::OnceLock::new();
    TOOLS
        .get_or_init(|| find_tools().map_err(|err| format!("{err:#}")))
        .as_ref()
        .map_err(|err| err!("{err}"))
}

fn find_tools() -> Result<Tools> {
    if !is_privileged()? {
        return Ok(Tools {
            git: "git".into(),
            ssh_keygen: "ssh-keygen".into(),
            path: None,
        });
    }
    let dirs = root_only_path_dirs();
    let find = |name: &str| -> Result<PathBuf> {
        let program = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        find_root_only_program(&dirs, &program).ok_or_else(|| {
            if cfg!(windows) {
                err!("pull mode needs an administrator-protected {program} on the system PATH")
            } else {
                err!("pull mode found no {name} that only root can change on PATH; install one in a root-owned directory such as /usr/bin")
            }
        })
    };
    let git = find("git")?;
    #[cfg(windows)]
    let ssh_keygen = windows::git_ssh_keygen(&git)?.map_or_else(|| find("ssh-keygen"), Ok)?;
    #[cfg(unix)]
    let ssh_keygen = find("ssh-keygen")?;
    Ok(Tools {
        git,
        ssh_keygen,
        path: Some(std::env::join_paths(&dirs)?),
    })
}

/// The directories on `PATH` (or the service's `PATH`) that only root can
/// change.
fn root_only_path_dirs() -> Vec<PathBuf> {
    let search = std::env::var_os("PATH").unwrap_or_else(|| SERVICE_PATH.into());
    std::env::split_paths(&search)
        .filter(|dir| check_root_only_path(dir).is_ok())
        .collect()
}

fn find_root_only_program(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(name))
        .find(|program| program.is_file() && check_root_only_path(program).is_ok())
}

/// Writes the `sudo` that [`Paths::bin`] holds for a bootstrap acting for an
/// account (see [`crate::bootstrap_user::sudo_shim`]). It hands anything it
/// does not run itself to the first `sudo` on `PATH` that only root can
/// change. Returns the directory to put first on the bootstrap's `PATH`.
#[cfg(unix)]
pub fn write_sudo_shim(paths: &Paths) -> Result<PathBuf> {
    let bin = paths.bin();
    let real = find_root_only_program(&root_only_path_dirs(), "sudo")
        .filter(|real| real.parent() != Some(bin.as_path()));
    if !bin.is_dir() {
        std::fs::create_dir(&bin).wrap_err_with(|| format!("creating {}", bin.display()))?;
    }
    set_mode(&bin, 0o755)?;
    if nix::unistd::geteuid().is_root() {
        check_root_only_path(&bin)?;
    }
    write_file(
        &bin.join("sudo"),
        crate::bootstrap_user::sudo_shim(real.as_deref()),
        0o755,
    )?;
    Ok(bin)
}

#[cfg(not(unix))]
pub fn write_sudo_shim(paths: &Paths) -> Result<PathBuf> {
    Ok(paths.bin())
}

/// A Git command for the pull checkout. Git hooks, submodules, fsmonitor
/// and redirects are off, only HTTPS, SSH and local repositories can be
/// fetched, and Git never prompts.
fn git(checkout: &Path) -> Result<Command> {
    let tools = tools()?;
    let mut command = Command::new(&tools.git);
    mise_util::git::sanitize_git_command(&mut command);
    #[cfg(windows)]
    if is_privileged()? {
        // SYSTEM and an elevated operator can alternate runs. Only exempt
        // this ACL-checked checkout from Git's same-owner check.
        windows::trust_repository(&mut command, checkout)?;
    }
    if let Some(path) = &tools.path {
        command.env("PATH", path);
    }
    command
        .arg("-C")
        .arg(checkout)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "submodule.recurse=false"])
        .args(["-c", "fetch.recurseSubmodules=false"])
        .args(["-c", "http.followRedirects=false"])
        .args([
            "-c",
            &mise_util::git::github_credential_config("github.com"),
        ])
        .args([
            "-c",
            &mise_util::git::github_credential_config("github.com:443"),
        ])
        .env("GIT_ALLOW_PROTOCOL", "https:ssh:file")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    Ok(command)
}

fn git_output(mut command: Command) -> Result<String> {
    let output = command.output().wrap_err("running git")?;
    if !output.status.success() {
        bail!(
            "git failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git_succeeds(mut command: Command) -> Result<bool> {
    command.stdout(Stdio::null()).stderr(Stdio::null());
    Ok(command.status().wrap_err("running git")?.success())
}

/// Creates the checkout as an empty repository whose `origin` is the pinned
/// URL. Fetches always name the URL itself; `origin` is only there to catch
/// a checkout that was pointed somewhere else.
pub fn init_checkout(paths: &Paths, pin: &Pin) -> Result<()> {
    let checkout = paths.checkout();
    if checkout.join(".git").exists() {
        // An older mise could stop between `git init` and `remote add`,
        // leaving a checkout that never fetched; that one is made again. A
        // checkout that has fetched keeps a missing origin, which `decide`
        // refuses as a changed URL.
        if checkout_origin(paths)?.is_some() {
            return Ok(());
        }
        // a checkout that fetched holds the candidate ref, even when its
        // first apply failed, and is kept for `decide` to refuse
        for fetched in [GOOD_REF, CANDIDATE_REF] {
            let mut has = git(&checkout)?;
            has.args(["rev-parse", "--verify", "--quiet", fetched]);
            if git_succeeds(has)? {
                return Ok(());
            }
        }
    }
    // made beside it and renamed into place, so a run stopped halfway never
    // leaves a checkout without its origin behind
    let staging = tempfile::Builder::new()
        .prefix(".checkout-")
        .tempdir_in(&paths.dir)
        .wrap_err_with(|| format!("creating a directory in {}", paths.dir.display()))?;
    set_mode(staging.path(), 0o700)?;
    #[cfg(windows)]
    windows::own_new_input(staging.path())?;
    let mut init = git(staging.path())?;
    init.args(["init", "--quiet"]);
    git_output(init)?;
    #[cfg(windows)]
    {
        windows::own_new_input(&staging.path().join(".git"))?;
        windows::own_new_input(&staging.path().join(".git/config"))?;
    }
    let mut remote = git(staging.path())?;
    remote.args(["remote", "add", "origin", "--", &pin.repository]);
    git_output(remote)?;
    // Git replaces the config file when adding the remote.
    #[cfg(windows)]
    windows::own_new_input(&staging.path().join(".git/config"))?;
    // an empty or partial directory from an older mise is replaced
    if checkout.exists() {
        std::fs::remove_dir_all(&checkout)
            .wrap_err_with(|| format!("removing {}", checkout.display()))?;
    }
    std::fs::rename(staging.keep(), &checkout)
        .wrap_err_with(|| format!("creating {}", checkout.display()))?;
    Ok(())
}

/// The checkout's `origin`, if it has one.
pub fn checkout_origin(paths: &Paths) -> Result<Option<String>> {
    let mut command = git(&paths.checkout())?;
    command.args(["config", "--get", "remote.origin.url"]);
    let output = command.output().wrap_err("running git")?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string()))
}

/// Fetches the pinned ref from the pinned URL and returns the commit it names.
pub fn fetch(paths: &Paths, pin: &Pin) -> Result<String> {
    fetch_with_identity(paths, pin, paths)
}

/// Use the installed identity with a temporary checkout during enrollment.
pub fn fetch_with_identity(paths: &Paths, pin: &Pin, identity: &Paths) -> Result<String> {
    let mut command = git(&paths.checkout())?;
    #[cfg(windows)]
    if is_privileged()?
        && let Some(source) = local_repository_path(&pin.repository)?
    {
        windows::trust_repository(&mut command, &source)?;
    }
    if let Some(key) = &pin.deploy_key {
        // Resolve insteadOf rules without contacting a remote. A rewrite
        // could bypass SSH or fetch a different repository using this key.
        let mut resolve = git(&paths.checkout())?;
        resolve.args(["ls-remote", "--get-url", "--", &pin.repository]);
        let resolved = resolve.output().wrap_err("resolving deploy key URL")?;
        if !resolved.status.success()
            || resolved.stdout != format!("{}\n", pin.repository).as_bytes()
        {
            bail!("Git must not rewrite the pinned deploy key URL");
        }
        key.configure(identity, &pin.repository, &mut command)?;
    }
    command.args([
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--force",
        "--",
        &pin.repository,
        &format!("+{}:{CANDIDATE_REF}", pin.full_ref()),
    ]);
    git_output(command)
        .wrap_err_with(|| format!("could not fetch {} from {}", pin.full_ref(), pin.repository))?;
    let mut rev = git(&paths.checkout())?;
    rev.args(["rev-parse", "--verify", "--quiet"])
        .arg(mise_util::git::peel_to_commit(CANDIDATE_REF));
    let commit =
        git_output(rev).wrap_err_with(|| format!("{} does not name a commit", pin.full_ref()))?;
    if commit.len() < 40 || !commit.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("unexpected commit id {commit:?}");
    }
    Ok(commit)
}

/// Checks the commit's SSH signature against the allowed signers file.
///
/// Git must both succeed in `verify-commit` and report a good signature
/// (`%G?` = `G`) with full trust (`%GT`), which for SSH means the signing
/// key is listed for the principal. Signing settings that the host's Git
/// config may set are replaced here, so only SSH signatures and only the
/// pinned signers count.
pub fn verify(paths: &Paths, pin: &Pin, commit: &str) -> Result<Signature> {
    // Git picks the verifier from the signature, whatever gpg.format says,
    // so a GPG or X.509 signature that root's keyring trusts would pass
    let mut object = git(&paths.checkout())?;
    object.args(["cat-file", "commit", commit]);
    if let Some(format) = signature_format(&git_output(object)?)
        && format != "SSH"
    {
        return Ok(Signature::Invalid {
            status: format!("a {format} signature; pull mode accepts only a single SSH signature"),
        });
    }
    let signers = paths.allowed_signers(pin);
    let signers = signers
        .to_str()
        .ok_or_else(|| err!("the pull directory must be a UTF-8 path"))?;
    let ssh_program = format!("gpg.ssh.program={}", tools()?.ssh_keygen.display());
    #[cfg(windows)]
    let ssh_program = ssh_program.replace('\\', "/");
    #[cfg(windows)]
    let signers = signers.replace('\\', "/");
    let configure = |command: &mut Command| {
        command
            .args(["-c", "gpg.format=ssh"])
            .args(["-c", &ssh_program])
            .args(["-c", &format!("gpg.ssh.allowedSignersFile={signers}")])
            .args(["-c", "gpg.ssh.revocationFile="])
            .args(["-c", "gpg.minTrustLevel=fully"]);
    };
    let mut check = git(&paths.checkout())?;
    configure(&mut check);
    check.args(["verify-commit", "--", commit]);
    let verified = git_succeeds(check)?;

    let mut show = git(&paths.checkout())?;
    configure(&mut show);
    show.args([
        "log",
        "-1",
        "--no-show-signature",
        "--format=%G?%x00%GT%x00%GS%x00%GF",
    ])
    .arg(commit)
    .arg("--");
    let shown = git_output(show)?;
    Ok(classify_signature(verified, &shown))
}

/// The armor name of a commit object's signature, such as `SSH` for
/// `-----BEGIN SSH SIGNATURE-----` or `PGP` for a GPG signature, or `None`
/// for an unsigned commit. A commit with more than one signature header is
/// `ambiguous`: Git verifies only the one for the repository's hash, so the
/// others could hide which kind it checks.
pub fn signature_format(object: &str) -> Option<String> {
    let headers = object.split("\n\n").next().unwrap_or_default();
    let signatures = headers
        .lines()
        .filter_map(|line| {
            line.strip_prefix("gpgsig ")
                .or_else(|| line.strip_prefix("gpgsig-sha256 "))
        })
        .collect::<Vec<_>>();
    let [signature] = signatures.as_slice() else {
        return (!signatures.is_empty()).then(|| "ambiguous".to_string());
    };
    Some(
        signature
            .trim()
            .strip_prefix("-----BEGIN ")
            .and_then(|rest| rest.strip_suffix(" SIGNATURE-----"))
            .unwrap_or("unknown")
            .to_string(),
    )
}

/// Maps `verify-commit`'s result and `git log`'s `%G?`, `%GT`, `%GS` and
/// `%GF` to a [`Signature`]. Only a successful verification with a good,
/// fully trusted signature and a principal is [`Signature::Good`].
pub fn classify_signature(verified: bool, shown: &str) -> Signature {
    let mut fields = shown.split('\0');
    let status = fields.next().unwrap_or_default().trim();
    let trust = fields.next().unwrap_or_default().trim();
    let principal = fields.next().unwrap_or_default().trim();
    let fingerprint = fields.next().unwrap_or_default().trim();
    match status {
        "N" => Signature::Unsigned,
        "G" if verified && matches!(trust, "fully" | "ultimate") && !principal.is_empty() => {
            Signature::Good {
                principal: principal.to_string(),
            }
        }
        "U" | "G" if !fingerprint.is_empty() => Signature::UnknownSigner {
            fingerprint: fingerprint.to_string(),
        },
        _ => Signature::Invalid {
            status: format!(
                "status {}, trust {}",
                if status.is_empty() { "?" } else { status },
                if trust.is_empty() { "?" } else { trust }
            ),
        },
    }
}

/// Where `commit` sits relative to the last good commit.
pub fn relation(paths: &Paths, good: Option<&str>, commit: &str) -> Result<Relation> {
    let Some(good) = good else {
        return Ok(Relation::First);
    };
    if good == commit {
        return Ok(Relation::Same);
    }
    let is_ancestor = |a: &str, b: &str| {
        let mut command = git(&paths.checkout())?;
        command.args(["merge-base", "--is-ancestor", a, b]);
        git_succeeds(command)
    };
    Ok(if is_ancestor(good, commit)? {
        Relation::FastForward
    } else if is_ancestor(commit, good)? {
        Relation::Rewind
    } else {
        Relation::Diverged
    })
}

/// Puts the checkout's files at `commit`, discarding anything else in the
/// working tree except ignored files, such as a host's `mise.local.toml`.
pub fn check_out(paths: &Paths, commit: &str) -> Result<()> {
    let mut checkout = git(&paths.checkout())?;
    checkout.args(["checkout", "--quiet", "--force", "--detach", commit, "--"]);
    git_output(checkout)?;
    let mut clean = git(&paths.checkout())?;
    clean.args(["clean", "-ffdq"]);
    git_output(clean)?;
    Ok(())
}

/// Records `commit` as the last good one, so Git keeps it.
pub fn mark_good(paths: &Paths, commit: &str) -> Result<()> {
    let mut command = git(&paths.checkout())?;
    command.args(["update-ref", GOOD_REF, commit]);
    git_output(command)?;
    Ok(())
}

/// The host name for the last-applied record.
pub fn hostname() -> String {
    #[cfg(unix)]
    {
        nix::unistd::gethostname()
            .ok()
            .and_then(|h| h.into_string().ok())
            .unwrap_or_default()
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
}

// --- the service -------------------------------------------------------

/// The arguments the service runs mise with.
pub fn service_args(paths: &Paths) -> Vec<String> {
    vec![
        "bootstrap".into(),
        "pull".into(),
        "run".into(),
        "--dir".into(),
        paths.dir.to_string_lossy().into_owned(),
    ]
}

/// A `PATH` for the service: launchd and systemd start it with a minimal
/// one, and a bootstrap needs the host's package managers.
pub const SERVICE_PATH: &str =
    "/usr/local/sbin:/usr/local/bin:/opt/homebrew/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Give each pull directory its own task. Uninstalling a manual pull must
/// never unregister a different directory's service.
pub fn windows_task_name(paths: &Paths) -> String {
    use sha2::Digest;
    let dir = paths
        .dir
        .to_string_lossy()
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("\\")
        .to_lowercase();
    let hash = hex::encode(sha2::Sha256::digest(dir));
    format!(r"\mise-bootstrap-pull-{}", &hash[..16])
}

/// Task Scheduler expands environment variables and event parameters even
/// in an Exec action. Only pass literal paths, with no shell in between.
pub fn windows_task_xml(pin: &Pin, paths: &Paths) -> Result<String> {
    use crate::scheduled_tasks::escape;

    let literal = |path: &Path| -> Result<String> {
        let value = path.to_str().ok_or_else(|| err!("invalid Windows path"))?;
        if value.contains(['%', '"']) || value.contains("$(") || value.chars().any(char::is_control)
        {
            bail!("Task Scheduler needs a literal path: {value}");
        }
        Ok(escape(value))
    };
    let exe = literal(&pin.mise_bin)?;
    let dir = literal(&paths.dir)?;
    let dir = dir.trim_end_matches(['\\', '/']);
    let seconds = pin.interval_secs;
    if !(60..=31 * 86400).contains(&seconds) {
        bail!("Task Scheduler needs an interval between one minute and 31 days");
    }
    let start = rfc3339(now_secs() + seconds);
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>
    <BootTrigger/>
    <TimeTrigger>
      <Repetition><Interval>PT{seconds}S</Interval></Repetition>
      <StartBoundary>{start}</StartBoundary>
    </TimeTrigger>
  </Triggers>
  <Principals>
    <Principal id="System">
      <UserId>S-1-5-18</UserId>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <ExecutionTimeLimit>PT4H</ExecutionTimeLimit>
  </Settings>
  <Actions Context="System">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>bootstrap pull run --dir &quot;{dir}&quot;</Arguments>
      <WorkingDirectory>{dir}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#
    ))
}

/// The LaunchDaemon plist for `/Library/LaunchDaemons`.
pub fn launchd_plist(pin: &Pin, paths: &Paths) -> Result<Vec<u8>> {
    let mut dict = plist::Dictionary::new();
    dict.insert("Label".into(), LAUNCHD_LABEL.into());
    let mut args = vec![plist::Value::from(
        pin.mise_bin.to_string_lossy().into_owned(),
    )];
    args.extend(service_args(paths).into_iter().map(plist::Value::from));
    dict.insert("ProgramArguments".into(), plist::Value::Array(args));
    dict.insert("RunAtLoad".into(), true.into());
    dict.insert(
        "StartInterval".into(),
        plist::Value::Integer(pin.interval_secs.into()),
    );
    dict.insert(
        "WorkingDirectory".into(),
        paths.dir.to_string_lossy().into_owned().into(),
    );
    let service_log = paths.dir.join("service.log");
    let service_log = service_log.to_string_lossy().into_owned();
    dict.insert("StandardOutPath".into(), service_log.clone().into());
    dict.insert("StandardErrorPath".into(), service_log.into());
    let mut env = plist::Dictionary::new();
    env.insert("PATH".into(), SERVICE_PATH.into());
    env.insert("HOME".into(), "/var/root".into());
    dict.insert("EnvironmentVariables".into(), plist::Value::Dictionary(env));
    dict.insert("ProcessType".into(), "Background".into());
    let mut out = Vec::new();
    plist::Value::Dictionary(dict).to_writer_xml(&mut out)?;
    Ok(out)
}

/// Quotes a word for a systemd `ExecStart=` line.
fn systemd_quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+=:@".contains(c))
    {
        return word.to_string();
    }
    let escaped = word
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    format!("\"{escaped}\"")
}

/// The systemd service and timer for `/etc/systemd/system`.
pub fn systemd_units(pin: &Pin, paths: &Paths) -> (String, String) {
    let exec = std::iter::once(pin.mise_bin.to_string_lossy().into_owned())
        .chain(service_args(paths))
        .map(|w| systemd_quote(&w))
        .collect::<Vec<_>>()
        .join(" ");
    let service = format!(
        "# Written by `mise bootstrap pull install`.\n\
         [Unit]\n\
         Description=mise bootstrap pull: apply {repo} ({git_ref})\n\
         Wants=network-online.target\n\
         After=network-online.target\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         # a run stops itself after 4h; this stops one that cannot, since\n\
         # a hung run would hold the lock, and stall uninstall, forever\n\
         TimeoutStartSec=4h10min\n\
         TimeoutStopSec=90s\n\
         ExecStart={exec}\n\
         Environment=PATH={path}\n\
         Environment=HOME=/root\n",
        repo = pin.repository.replace('\n', " "),
        git_ref = pin.git_ref,
        path = SERVICE_PATH,
    );
    let timer = format!(
        "# Written by `mise bootstrap pull install`.\n\
         [Unit]\n\
         Description=Run mise bootstrap pull every {secs}s\n\
         \n\
         [Timer]\n\
         OnBootSec=1min\n\
         OnUnitInactiveSec={secs}s\n\
         RandomizedDelaySec={jitter}s\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n",
        secs = pin.interval_secs,
        jitter = (pin.interval_secs / 10).max(1),
    );
    (service, timer)
}

pub fn launchd_plist_path() -> PathBuf {
    PathBuf::from(format!("/Library/LaunchDaemons/{LAUNCHD_LABEL}.plist"))
}

pub fn systemd_unit_paths() -> (PathBuf, PathBuf) {
    let dir = Path::new("/etc/systemd/system");
    (
        dir.join(format!("{SYSTEMD_UNIT}.service")),
        dir.join(format!("{SYSTEMD_UNIT}.timer")),
    )
}

/// The unit files of the installed service, if any exists.
#[cfg(unix)]
pub fn installed_service_files() -> Vec<PathBuf> {
    let (service, timer) = systemd_unit_paths();
    [launchd_plist_path(), service, timer]
        .into_iter()
        .filter(|p| p.exists())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_prints_whole_seconds_in_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_765_713_600), "2025-12-14T12:00:00Z");
    }

    #[test]
    fn duration_secs_reads_rfc3339_times() {
        let record = |started: &str, finished: &str| ApplyRecord {
            started_at: started.into(),
            finished_at: finished.into(),
            ..apply_record()
        };
        let secs = |started, finished| record(started, finished).duration_secs();
        assert_eq!(
            secs("2026-11-28T10:00:00Z", "2026-11-28T10:01:05.500Z"),
            Some(65)
        );
        assert_eq!(
            secs("2026-11-28T10:00:00+00:00", "2026-11-28T04:01:00-06:00"),
            Some(60)
        );
        assert_eq!(secs("2026-11-28T10:01:00Z", "2026-11-28T10:00:00Z"), None);
        assert_eq!(secs("yesterday", "2026-11-28T10:00:00Z"), None);
    }

    /// Unix paths: on Windows, `/srv/fleet` is not absolute.
    #[cfg(unix)]
    #[test]
    fn finds_local_repository_paths() {
        let path = |repo: &str| local_repository_path(repo).unwrap();
        assert_eq!(path("/srv/fleet"), Some(PathBuf::from("/srv/fleet")));
        assert_eq!(path("file:///srv/fleet"), Some(PathBuf::from("/srv/fleet")));
        assert_eq!(
            path("file:///srv/fleet%20config"),
            Some(PathBuf::from("/srv/fleet config"))
        );
        assert_eq!(
            path("file://localhost/srv/fleet"),
            Some(PathBuf::from("/srv/fleet"))
        );
        assert!(local_repository_path("file://elsewhere/srv/fleet").is_err());
        for dotted in [
            "file:///srv/link/../fleet",
            "file:///srv/./fleet",
            "file:///srv/link/%2E%2e/fleet",
            "file:///srv/fleet?x",
        ] {
            assert!(local_repository_path(dotted).is_err(), "{dotted}");
        }
        assert_eq!(path("git@github.com:example/fleet"), None);
        assert_eq!(path(PINNED), None);
    }

    /// macOS's `/etc` is a root-owned link to `/private/etc`.
    #[cfg(target_os = "macos")]
    #[test]
    fn root_owned_system_links_are_followed() {
        check_root_only_path(Path::new("/etc")).unwrap();
        assert!(check_root_only_path(Path::new("/private/tmp")).is_err());
    }

    /// A link whose target passes through a directory others can write is
    /// refused, even when the link and the final directory are both safe.
    #[cfg(unix)]
    #[test]
    fn walk_checks_directories_inside_link_targets() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let safe = base.join("safe");
        let open = base.join("open");
        std::fs::create_dir(&safe).unwrap();
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&safe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&safe, open.join("bridge")).unwrap();
        symlink(open.join("bridge"), base.join("pull")).unwrap();
        symlink(&safe, base.join("direct")).unwrap();
        // only what is inside the temporary directory is judged
        let trusted = |path: &Path, meta: &std::fs::Metadata| {
            if !path.starts_with(&base) || meta.file_type().is_symlink() || meta.mode() & 0o022 == 0
            {
                Ok(())
            } else {
                Err(refuse(path, meta))
            }
        };
        let err = walk_path(&base.join("pull"), trusted).unwrap_err();
        assert!(err.to_string().contains("open"), "{err}");
        assert_eq!(walk_path(&base.join("direct"), trusted).unwrap(), safe);
        assert_eq!(
            walk_path(&base.join("direct/../safe"), trusted).unwrap(),
            safe
        );
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf());
        std::fs::write(paths.lock(), "").unwrap();
        std::fs::set_permissions(paths.lock(), std::fs::Permissions::from_mode(0o644)).unwrap();
        let held = try_lock(&paths).unwrap();
        assert!(held.is_some());
        let mode = std::fs::metadata(paths.lock())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    const PINNED: &str = "https://github.com/example/fleet.git";
    const COMMIT: &str = "1111111111111111111111111111111111111111";

    fn good() -> Signature {
        Signature::Good {
            principal: "ops@example.com".into(),
        }
    }

    fn observed<'a>(
        signature: &'a Signature,
        relation: Relation,
        state: &'a State,
    ) -> Observed<'a> {
        Observed {
            pinned_url: PINNED,
            checkout_origin: Some(PINNED),
            commit: COMMIT,
            signature,
            relation,
            state,
            now: 1_000,
            force: false,
        }
    }

    #[test]
    fn applies_a_signed_fast_forward() {
        let state = State::default();
        let sig = good();
        for relation in [Relation::First, Relation::FastForward] {
            assert_eq!(
                decide(&observed(&sig, relation, &state)),
                Decision::Apply {
                    principal: Some("ops@example.com".into())
                }
            );
        }
    }

    #[test]
    fn skipping_verification_keeps_origin_and_history_checks() {
        let state = State::default();
        let mut obs = observed(&Signature::Skipped, Relation::First, &state);
        assert_eq!(decide(&obs), Decision::Apply { principal: None });
        obs.force = true;
        obs.relation = Relation::Rewind;
        assert_eq!(decide(&obs), Decision::Reject(Rejection::Rewind));
        obs.relation = Relation::Diverged;
        assert_eq!(decide(&obs), Decision::Reject(Rejection::Diverged));
        obs.relation = Relation::FastForward;
        obs.checkout_origin = Some("other");
        assert!(matches!(
            decide(&obs),
            Decision::Reject(Rejection::UrlChanged { .. })
        ));
    }

    #[test]
    fn rejects_an_unsigned_commit() {
        let state = State::default();
        let sig = Signature::Unsigned;
        assert_eq!(
            decide(&observed(&sig, Relation::FastForward, &state)),
            Decision::Reject(Rejection::Unsigned)
        );
        // the first commit gets no exception
        assert_eq!(
            decide(&observed(&sig, Relation::First, &state)),
            Decision::Reject(Rejection::Unsigned)
        );
    }

    #[test]
    fn rejects_a_signer_not_in_the_allowed_signers() {
        let state = State::default();
        let sig = Signature::UnknownSigner {
            fingerprint: "SHA256:abc".into(),
        };
        assert_eq!(
            decide(&observed(&sig, Relation::FastForward, &state)),
            Decision::Reject(Rejection::UnknownSigner {
                fingerprint: "SHA256:abc".into()
            })
        );
        let sig = Signature::Invalid {
            status: "status B".into(),
        };
        assert!(matches!(
            decide(&observed(&sig, Relation::FastForward, &state)),
            Decision::Reject(Rejection::InvalidSignature { .. })
        ));
    }

    #[test]
    fn rejects_a_changed_url_before_anything_else() {
        let state = State::default();
        let sig = good();
        let mut obs = observed(&sig, Relation::Same, &state);
        obs.checkout_origin = Some("https://evil.example/fleet.git");
        obs.force = true;
        assert_eq!(
            decide(&obs),
            Decision::Reject(Rejection::UrlChanged {
                pinned: PINNED.into(),
                found: "https://evil.example/fleet.git".into()
            })
        );
    }

    #[test]
    fn rejects_rewinds_and_rewritten_history_even_when_signed() {
        let state = State::default();
        let sig = good();
        assert_eq!(
            decide(&observed(&sig, Relation::Rewind, &state)),
            Decision::Reject(Rejection::Rewind)
        );
        assert_eq!(
            decide(&observed(&sig, Relation::Diverged, &state)),
            Decision::Reject(Rejection::Diverged)
        );
        let mut obs = observed(&sig, Relation::Rewind, &state);
        obs.force = true;
        assert_eq!(decide(&obs), Decision::Reject(Rejection::Rewind));
    }

    #[test]
    fn the_applied_commit_is_up_to_date_unless_forced() {
        let state = State::default();
        let sig = Signature::Unsigned;
        assert_eq!(
            decide(&observed(&sig, Relation::Same, &state)),
            Decision::UpToDate
        );
        // a forced run verifies again
        let mut obs = observed(&sig, Relation::Same, &state);
        obs.force = true;
        assert_eq!(decide(&obs), Decision::Reject(Rejection::Unsigned));
    }

    #[test]
    fn a_failed_commit_backs_off_until_its_retry() {
        let state = State {
            failed_commit: Some(COMMIT.into()),
            failures: 3,
            retry_after: Some(2_000),
            ..Default::default()
        };
        let sig = good();
        assert_eq!(
            decide(&observed(&sig, Relation::FastForward, &state)),
            Decision::BackOff { until: 2_000 }
        );
        let mut obs = observed(&sig, Relation::FastForward, &state);
        obs.now = 2_000;
        assert!(matches!(decide(&obs), Decision::Apply { .. }));
        // a new commit is tried at once
        let mut obs = observed(&sig, Relation::FastForward, &state);
        obs.commit = "2222222222222222222222222222222222222222";
        assert!(matches!(decide(&obs), Decision::Apply { .. }));
    }

    #[test]
    fn backoff_doubles_up_to_a_day() {
        let interval = Duration::from_secs(1800);
        assert_eq!(backoff(0, interval), Duration::ZERO);
        assert_eq!(backoff(1, interval), Duration::ZERO);
        assert_eq!(backoff(2, interval), Duration::from_secs(1800 - 180));
        assert_eq!(backoff(3, interval), Duration::from_secs(3 * 1800 - 180));
        assert_eq!(backoff(40, interval), MAX_BACKOFF);
    }

    #[test]
    fn classifies_git_signature_output() {
        let good = "G\0fully\0ops@example.com\0SHA256:x";
        assert_eq!(
            classify_signature(true, good),
            Signature::Good {
                principal: "ops@example.com".into()
            }
        );
        // a failed verify-commit is never good, whatever log says
        assert!(matches!(
            classify_signature(false, good),
            Signature::UnknownSigner { .. }
        ));
        // valid signature, but no principal matched the key
        assert_eq!(
            classify_signature(false, "U\0undefined\0\0SHA256:y"),
            Signature::UnknownSigner {
                fingerprint: "SHA256:y".into()
            }
        );
        assert_eq!(
            classify_signature(true, "G\0undefined\0\0SHA256:y"),
            Signature::UnknownSigner {
                fingerprint: "SHA256:y".into()
            }
        );
        assert_eq!(
            classify_signature(false, "N\0undefined\0\0"),
            Signature::Unsigned
        );
        assert!(matches!(
            classify_signature(false, "B\0undefined\0\0SHA256:z"),
            Signature::Invalid { .. }
        ));
        assert!(matches!(
            classify_signature(true, ""),
            Signature::Invalid { .. }
        ));
    }

    #[test]
    fn only_ssh_signatures_are_accepted() {
        let ssh = "tree 1\nauthor a\ngpgsig -----BEGIN SSH SIGNATURE-----\n U1NIU0lH\n -----END SSH SIGNATURE-----\n\nmessage\n";
        assert_eq!(signature_format(ssh).as_deref(), Some("SSH"));
        let gpg = "tree 1\ngpgsig -----BEGIN PGP SIGNATURE-----\n x\n -----END PGP SIGNATURE-----\n\nmsg\n";
        assert_eq!(signature_format(gpg).as_deref(), Some("PGP"));
        let x509 = "tree 1\ngpgsig-sha256 -----BEGIN SIGNED MESSAGE-----\n x\n\nmsg\n";
        assert_eq!(signature_format(x509).as_deref(), Some("unknown"));
        // a signature quoted in the message is not one
        // an SSH header beside a GPG one is refused, whichever comes first
        let both = "tree 1\ngpgsig-sha256 -----BEGIN SSH SIGNATURE-----\n x\n -----END SSH SIGNATURE-----\ngpgsig -----BEGIN PGP SIGNATURE-----\n x\n -----END PGP SIGNATURE-----\n\nmsg\n";
        assert_eq!(signature_format(both).as_deref(), Some("ambiguous"));
        let unsigned = "tree 1\nauthor a\n\ngpgsig -----BEGIN SSH SIGNATURE-----\n";
        assert_eq!(signature_format(unsigned), None);
    }

    #[test]
    fn validates_refs() {
        for ok in ["main", "fleet/mac-ci", "refs/tags/live", "refs/heads/main"] {
            validate_ref(ok).unwrap();
        }
        for bad in [
            "",
            "-main",
            "main:evil",
            "+main",
            "a..b",
            "a b",
            "a*",
            "@{1}",
            "main/",
            "x.lock",
        ] {
            assert!(validate_ref(bad).is_err(), "{bad:?}");
        }
        let pin = |r: &str| Pin {
            repository: PINNED.into(),
            git_ref: r.into(),
            env: None,
            interval_secs: 1800,
            mise_bin: "/usr/local/bin/mise".into(),
            user: None,
            self_update: false,
            self_update_interval_secs: None,
            allowed_signers_sha256: signers_digest("x"),
            deploy_key: None,
            skip_signature_verification: false,
        };
        assert_eq!(pin("main").full_ref(), "refs/heads/main");
        assert_eq!(pin("refs/tags/live").full_ref(), "refs/tags/live");
    }

    #[test]
    fn validates_allowed_signers() {
        assert_eq!(
            validate_allowed_signers(
                "# ops\nops@example.com namespaces=\"git\" ssh-ed25519 AAAA ops\n\n"
            )
            .unwrap(),
            1
        );
        assert!(validate_allowed_signers("# nothing\n").is_err());
        assert!(validate_allowed_signers("ops@example.com\n").is_err());
        // a bare public key is not an allowed signers entry
        assert!(validate_allowed_signers("ssh-ed25519 AAAA ops\n").is_err());
    }

    #[test]
    fn state_without_last_apply_still_loads() {
        // a state.json written before `last_apply` existed
        let old = r#"{
  "good_commit": "1111111111111111111111111111111111111111",
  "good_at": "2026-12-02T12:05:13Z",
  "last_run": {
    "started_at": "2026-12-02T12:04:00Z",
    "finished_at": "2026-12-02T12:05:13Z",
    "outcome": "applied",
    "commit": "1111111111111111111111111111111111111111"
  },
  "failures": 0
}"#;
        let state: State = serde_json::from_str(old).unwrap();
        assert_eq!(state.last_apply, None);
        assert_eq!(state.last_run.unwrap().outcome, Outcome::Applied);
    }

    fn apply_record() -> ApplyRecord {
        ApplyRecord {
            started_at: "2026-12-02T12:02:01Z".into(),
            finished_at: "2026-12-02T12:05:13Z".into(),
            outcome: Outcome::Applied,
            commit: COMMIT.into(),
            mise_version: Some("2026.12.1".into()),
            mise_updated_from: Some("2026.11.4".into()),
            steps: [
                (
                    "package".to_string(),
                    StepCounts {
                        changed: 2,
                        unchanged: 40,
                        unknown: 0,
                    },
                ),
                (
                    "file".to_string(),
                    StepCounts {
                        changed: 0,
                        unchanged: 7,
                        unknown: 1,
                    },
                ),
            ]
            .into_iter()
            .collect(),
        }
    }

    #[test]
    fn describes_the_last_apply() {
        let record = apply_record();
        assert_eq!(record.duration_secs(), Some(192));
        assert_eq!(
            record.describe(),
            format!(
                "applied {COMMIT} at 2026-12-02T12:05:13Z in 3m12s with mise 2026.12.1 (self-updated from 2026.11.4)"
            )
        );
        assert_eq!(
            record.describe_steps().as_deref(),
            Some("2 changed, 47 unchanged, 1 unknown (package 2)")
        );
        let failed = ApplyRecord {
            outcome: Outcome::Failed,
            mise_version: None,
            mise_updated_from: None,
            steps: IndexMap::new(),
            ..record
        };
        assert_eq!(
            failed.describe(),
            format!("failed {COMMIT} at 2026-12-02T12:05:13Z in 3m12s")
        );
        assert_eq!(failed.describe_steps(), None);
        // a bootstrap of only hooks has their kind, with nothing counted
        let hooks_only = ApplyRecord {
            steps: [("hook".to_string(), StepCounts::default())]
                .into_iter()
                .collect(),
            ..failed
        };
        assert_eq!(hooks_only.describe_steps(), None);
    }

    #[test]
    fn the_apply_record_round_trips() {
        let record = apply_record();
        let state = State {
            last_apply: Some(record.clone()),
            ..Default::default()
        };
        let json = serde_json::to_string(&state).unwrap();
        let back: State = serde_json::from_str(&json).unwrap();
        assert_eq!(back.last_apply, Some(record));
    }

    #[test]
    fn formats_durations_and_versions() {
        assert_eq!(format_secs(0), "0s");
        assert_eq!(format_secs(59), "59s");
        assert_eq!(format_secs(192), "3m12s");
        assert_eq!(format_secs(3900), "1h05m");
        assert_eq!(
            parse_version_output("2026.12.1 macos-arm64 (2026-12-01)\n").as_deref(),
            Some("2026.12.1")
        );
        assert_eq!(
            parse_version_output("banner\n2026.12.1-DEBUG linux-x64 (2026-12-01)\n\n").as_deref(),
            Some("2026.12.1-DEBUG")
        );
        assert_eq!(parse_version_output(""), None);
        assert_eq!(parse_version_output("error: nope"), None);
    }

    #[test]
    fn the_pin_round_trips_and_rejects_unknown_keys() {
        let pin = Pin {
            repository: PINNED.into(),
            git_ref: "main".into(),
            env: Some(vec!["mac-ci".into()]),
            interval_secs: 1800,
            // absolute on every platform, which validate requires
            mise_bin: std::env::current_exe().unwrap(),
            user: (!cfg!(windows)).then(|| "admin".into()),
            self_update: true,
            self_update_interval_secs: Some(3600),
            allowed_signers_sha256: signers_digest("x"),
            deploy_key: None,
            skip_signature_verification: false,
        };
        let text = toml::to_string(&pin).unwrap();
        assert_eq!(toml::from_str::<Pin>(&text).unwrap(), pin);
        pin.validate().unwrap();
        assert!(toml::from_str::<Pin>(&format!("{text}\nsigners = \"x\"\n")).is_err());
        let mut bad = pin.clone();
        bad.allowed_signers_sha256 = "abc".into();
        assert!(bad.validate().is_err());
        let mut bad = pin.clone();
        bad.repository = "ext::sh -c evil".into();
        assert!(bad.validate().is_err());
        let mut bad = pin.clone();
        bad.user = Some("root".into());
        assert!(bad.validate().is_err());
        let mut bad = pin.clone();
        bad.user = Some("-oProxyCommand".into());
        assert!(bad.validate().is_err());
        let mut bad = pin;
        bad.interval_secs = 5;
        assert!(bad.validate().is_err());
        // a pin written before `user` and `self_update` existed still loads
        let old: Pin = toml::from_str(&format!(
            "repository = \"{PINNED}\"\nref = \"main\"\ninterval_secs = 1800\nmise_bin = \"/usr/local/bin/mise\"\nallowed_signers_sha256 = \"{}\"\n",
            signers_digest("x")
        ))
        .unwrap();
        assert_eq!((old.user, old.self_update), (None, false));
        // and so does one written with `self_update` but before its interval
        let old: Pin = toml::from_str(&format!(
            "repository = \"{PINNED}\"\nref = \"main\"\ninterval_secs = 1800\nmise_bin = \"/usr/local/bin/mise\"\nself_update = true\nallowed_signers_sha256 = \"{}\"\n",
            signers_digest("x")
        ))
        .unwrap();
        assert_eq!(
            old.self_update_interval(),
            Some(DEFAULT_SELF_UPDATE_INTERVAL)
        );
    }

    fn self_update_pin(interval_secs: Option<u64>) -> Pin {
        Pin {
            repository: PINNED.into(),
            git_ref: "main".into(),
            env: None,
            interval_secs: 1800,
            mise_bin: std::env::current_exe().unwrap(),
            user: None,
            self_update: true,
            self_update_interval_secs: interval_secs,
            allowed_signers_sha256: signers_digest("x"),
            deploy_key: None,
            skip_signature_verification: false,
        }
    }

    #[test]
    fn managed_keys_only_on_supported_platforms() {
        let mut pin = self_update_pin(None);
        pin.repository = "git@github.com:example/fleet.git".into();
        pin.validate().unwrap();
        pin.deploy_key = Some(deploy::DeployKey {
            public_key: "ssh-ed25519 example".into(),
            github_id: None,
        });
        assert_eq!(pin.validate().is_ok(), cfg!(unix));
        assert_eq!(deploy::github_url("example/fleet").is_ok(), cfg!(unix));
    }

    #[test]
    fn windows_pull_task_runs_as_system_without_a_shell() {
        let mut pin = self_update_pin(None);
        pin.mise_bin = r"C:\Program Files\A & B\mise.exe".into();
        let paths = Paths::new(r"C:\ProgramData\A & B\".into());
        let xml = windows_task_xml(&pin, &paths).unwrap();
        assert!(xml.contains("<UserId>S-1-5-18</UserId>"));
        assert!(xml.contains("<BootTrigger/>"));
        assert!(xml.contains("<Interval>PT1800S</Interval>"));
        assert!(xml.contains(r"<Command>C:\Program Files\A &amp; B\mise.exe</Command>"));
        assert!(xml.contains(
            r"<Arguments>bootstrap pull run --dir &quot;C:\ProgramData\A &amp; B&quot;</Arguments>"
        ));
        assert_eq!(
            windows_task_name(&paths),
            windows_task_name(&Paths::new("c:/programdata/a & b".into()))
        );
        assert_eq!(
            windows_task_name(&paths),
            windows_task_name(&Paths::new(r"C:\\ProgramData\.\A & B\\".into()))
        );
        assert_ne!(
            windows_task_name(&paths),
            windows_task_name(&Paths::new("C:/other".into()))
        );
        for path in [r"C:\%TEMP%", r"C:\$(Arg0)", "C:\\line\nbreak"] {
            assert!(windows_task_xml(&pin, &Paths::new(path.into())).is_err());
        }
        pin.interval_secs = 32 * 86400;
        assert!(windows_task_xml(&pin, &paths).is_err());
    }

    #[test]
    fn the_self_update_interval_needs_self_update_and_a_minute() {
        let pin = self_update_pin(Some(0));
        pin.validate().unwrap();
        assert_eq!(pin.self_update_interval(), None);
        assert_eq!(
            self_update_pin(Some(3600)).self_update_interval(),
            Some(Duration::from_secs(3600))
        );
        assert!(self_update_pin(Some(30)).validate().is_err());
        // a sub-minute flag value is refused, not rounded down to "off"
        assert!(self_update_interval_secs(Duration::from_millis(500)).is_err());
        assert!(self_update_interval_secs(Duration::from_secs(59)).is_err());
        assert_eq!(self_update_interval_secs(Duration::ZERO).unwrap(), 0);
        assert_eq!(
            self_update_interval_secs(Duration::from_secs(3600)).unwrap(),
            3600
        );
        let mut off = self_update_pin(Some(3600));
        off.self_update = false;
        assert!(off.validate().is_err());
        off.self_update_interval_secs = None;
        off.validate().unwrap();
        assert_eq!(off.self_update_interval(), None);
    }

    #[test]
    fn self_update_checks_on_the_interval_and_backs_off_after_a_failure() {
        let pin = self_update_pin(Some(86400));
        let now = 1_000_000;
        let mut state = State {
            good_commit: Some("c1".into()),
            ..State::default()
        };
        // never checked
        assert_eq!(
            state.self_update_check(&pin, "c1", now),
            SelfUpdateCheck::Due
        );
        state.self_update_checked_at = Some(now);
        assert_eq!(
            state.self_update_check(&pin, "c1", now + 3600),
            SelfUpdateCheck::NotDue
        );
        // a run a little early, within a tenth of the run interval, is due
        assert_eq!(
            state.self_update_check(&pin, "c1", now + 86400 - 60),
            SelfUpdateCheck::Due
        );
        assert_eq!(
            state.self_update_check(&self_update_pin(Some(0)), "c1", now + 86400 * 2),
            SelfUpdateCheck::Off
        );
        // a long run interval does not make a short check interval due at once
        let mut hourly = self_update_pin(Some(3600));
        hourly.interval_secs = 86400;
        assert_eq!(
            state.self_update_check(&hourly, "c1", now + 60),
            SelfUpdateCheck::NotDue
        );

        // the first failure retries on the next run, the second backs off
        state.record_failure("c1", pin.interval(), now);
        assert_eq!(
            state.self_update_check(&pin, "c1", now),
            SelfUpdateCheck::Due
        );
        state.record_failure("c1", pin.interval(), now);
        let until = state.retry_after.unwrap();
        assert!(until > now);
        assert_eq!(state.failures, 2);
        assert_eq!(
            state.self_update_check(&pin, "c1", now + 60),
            SelfUpdateCheck::BackOff { until }
        );
        assert_eq!(
            state.self_update_check(&pin, "c1", until),
            SelfUpdateCheck::Due
        );
        // a failure of another commit counts from one
        state.record_failure("c2", pin.interval(), now);
        assert_eq!(state.failures, 1);
    }

    #[test]
    fn a_failed_apply_after_an_update_is_retried_not_forgotten() {
        let pin = self_update_pin(Some(86400));
        let now = 1_000_000;
        let mut state = State {
            good_commit: Some("c1".into()),
            self_update_checked_at: Some(now),
            reapply_pending: Some("c1".into()),
            ..State::default()
        };
        // the check is not due, but the apply with the new mise is
        assert_eq!(
            state.self_update_check(&pin, "c1", now),
            SelfUpdateCheck::Reapply
        );
        // and stays due with the backoff after it fails, even with
        // scheduled checks turned off since
        state.record_failure("c1", pin.interval(), now);
        state.record_failure("c1", pin.interval(), now);
        let until = state.retry_after.unwrap();
        let off = self_update_pin(Some(0));
        assert_eq!(
            state.self_update_check(&off, "c1", now + 60),
            SelfUpdateCheck::BackOff { until }
        );
        assert_eq!(
            state.self_update_check(&off, "c1", until),
            SelfUpdateCheck::Reapply
        );
        // a pending apply of another commit does not count
        assert_eq!(
            state.self_update_check(&pin, "c2", until),
            SelfUpdateCheck::NotDue
        );
    }

    /// An ACL entry that lets others change a root-owned path is refused,
    /// whatever its mode says. Only root can make such a path, so this checks
    /// the whole walk only when the tests run as root.
    #[cfg(target_os = "macos")]
    #[test]
    fn root_only_paths_refuse_acl_grants() {
        if !nix::unistd::geteuid().is_root() {
            eprintln!("skipping: not running as root");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pin.toml");
        std::fs::write(&file, "").unwrap();
        if check_root_only_file(&file).is_err() {
            eprintln!("skipping: the temporary directory is not root's alone");
            return;
        }
        let status = Command::new("/bin/chmod")
            .args(["+a", "everyone allow delete_child,add_file"])
            .arg(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        let err = check_root_only_file(&file).unwrap_err();
        assert!(
            format!("{err:#}").contains("access control list"),
            "{err:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn root_only_paths_follow_root_owned_links() {
        check_root_only_path(Path::new("/usr/bin")).unwrap();
        // /var is a root-owned link to /private/var on macOS
        if cfg!(target_os = "macos") {
            check_root_only_path(Path::new("/var/db")).unwrap();
        }
        if !nix::unistd::geteuid().is_root() {
            let dir = tempfile::tempdir().unwrap();
            let err = check_root_only_path(dir.path()).unwrap_err();
            assert!(format!("{err:#}").contains("must be owned by root"));
            let link = dir.path().join("link");
            std::os::unix::fs::symlink("/usr/bin", &link).unwrap();
            assert!(check_root_only_path(&link).is_err());
        }
        assert!(check_root_only_path(Path::new("relative")).is_err());
        assert_eq!(first_not_root_only(Path::new("/usr/bin")), None);
        assert_eq!(first_not_root_only(Path::new("/usr/no-such-file")), None);
        // a path below it is refused because of the directory, not the file
        let tmp = std::fs::canonicalize("/tmp").unwrap();
        assert_eq!(first_not_root_only(&tmp.join("a b/mise")), Some(tmp));
        // a sticky, world-writable directory is not root's alone
        assert!(check_root_only_path(Path::new("/tmp")).is_err());
    }

    #[test]
    fn service_units_run_pull_run() {
        let pin = Pin {
            repository: PINNED.into(),
            git_ref: "main".into(),
            env: None,
            interval_secs: 1800,
            mise_bin: "/usr/local/bin/mise".into(),
            user: None,
            self_update: false,
            self_update_interval_secs: None,
            allowed_signers_sha256: signers_digest("x"),
            deploy_key: None,
            skip_signature_verification: false,
        };
        let paths = Paths::new("/var/lib/mise/bootstrap-pull".into());
        let (service, timer) = systemd_units(&pin, &paths);
        assert!(service.contains(
            "ExecStart=/usr/local/bin/mise bootstrap pull run --dir /var/lib/mise/bootstrap-pull\n"
        ));
        assert!(timer.contains("OnUnitInactiveSec=1800s\n"));
        let plist = String::from_utf8(launchd_plist(&pin, &paths).unwrap()).unwrap();
        assert!(plist.contains("<string>dev.mise.bootstrap-pull</string>"));
        assert!(plist.contains("<integer>1800</integer>"));
        assert_eq!(systemd_quote("a b%$"), "\"a b%%$$\"");
    }
}
