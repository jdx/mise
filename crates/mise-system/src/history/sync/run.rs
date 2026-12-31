//! One synchronization: fetch the ordinary origin branch, reconcile against
//! Git ancestry, and publish without rewriting history (on a rejection, fetch
//! again and retry). Record operational health and derive `sync.json` with
//! incoming changes to apply and conflicts to decide.
//! Captures never wait on the network; this never changes a
//! live file (application is its own operation).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jdx_err::{Result, WrapErr, bail};
use serde::{Deserialize, Serialize};

use super::SyncMode;
use super::format::{self, RepoState};
use super::layout::{Located, Roots, is_configuration};
use super::network::{PUSHING_REF, PushOutcome, Remote, UPSTREAM_REF};
use super::reconcile::{self, Conflict, Object, PathPlan};
use super::{publish, share, state};
use crate::history::checkpoint::Store;
use crate::history::config::OriginTomlConfig;
use crate::history::store as hstore;
use crate::history::tracked::{Asked, ExcludeSet, TrackedSet};
use mise_util::file::display_path;

const PUSH_RETRIES: usize = 5;

/// An incoming change waiting for `mise dot pull` (or automatic
/// application in `sync` mode).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingApplication {
    pub branch_path: String,
    /// `None` deletes the local file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<Object>,
    /// Configuration, whose change may alter declarations.
    pub configuration: bool,
    /// The state to record once the write succeeds.
    pub next: state::SyncRecord,
    /// Saved local version used to compute this application. Absence is
    /// significant: saving a newer version never authorizes overwriting it.
    #[serde(default)]
    pub local: Option<Object>,
}

/// A path sync leaves alone, and why; listed by `mise dot status`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkippedPath {
    pub branch_path: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Resolution {
    pub local: Option<Object>,
    pub remote: Option<Object>,
    pub live: Option<Object>,
    pub take_remote: bool,
    pub local_mode: Option<u32>,
    pub remote_mode: Option<u32>,
    pub live_mode: Option<u32>,
    /// With `take_remote`: a machine with no history of its own keeps its
    /// live file. The repository's history is adopted as if its version
    /// were taken, but the file is not written; it is saved on top of the
    /// adopted history instead, so the next sync shares it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_live: bool,
}

impl Resolution {
    /// Whether the repository's version is written to the live file.
    pub fn writes_remote(&self) -> bool {
        self.take_remote && !self.keep_live
    }
}

/// Why saved versions may not be published. Unlike a failure to reach the
/// origin, trying again does not help: something has to change first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishRefusal {
    pub error: String,
    pub since: String,
    pub attempts: u32,
}

/// Derived from the repository after every sync; rebuilt when it
/// disagrees.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SyncStatus {
    /// Choices are bound to all three observed versions, not just a path.
    #[serde(default)]
    pub resolutions: BTreeMap<String, Resolution>,
    /// A failed application is not cleared by successful network traffic.
    /// An explicit pull retries the complete batch after inspecting it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_failure: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_publish: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fetch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_apply: Option<String>,
    #[serde(default)]
    pub conflicts: Vec<Conflict>,
    #[serde(default)]
    pub pending_applications: Vec<PendingApplication>,
    /// Paths neither applied nor removed, with why (nested repositories).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedPath>,
    /// Repository metadata and inactive streams can change without live writes.
    #[serde(default)]
    pub pending_repository: bool,
    /// Directories here whose incoming permissions differ, which a pull
    /// changes even when no file does.
    #[serde(default, skip_serializing_if = "no_directories")]
    pub pending_directories: usize,
    /// Incoming configuration changed declarations: run `mise bootstrap`.
    #[serde(default)]
    pub declarations_changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// When the current run of failed syncs began; a success clears it. An
    /// origin that has never answered has no last success to measure from,
    /// so `mise doctor` measures the failure from here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing_since: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub consecutive_failures: u32,
    /// Kept until the saved versions pass the check or are published anyway,
    /// or this machine stops publishing: a sync that only fetches says nothing about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_refusal: Option<PublishRefusal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_commit: Option<String>,
    /// The user confirmed adopting an unmarked repository.
    #[serde(default)]
    pub adopted: bool,
    /// The repository this state belongs to; another one starts afresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_branch: Option<String>,
    /// Whether this conflict-paused episode has already been observed.
    #[serde(default)]
    pub conflict_pause_observed: bool,
    /// `origin --remove` was run: the recorded repository no longer stands
    /// in for a declaration.
    #[serde(default)]
    pub disconnected: bool,
}

impl SyncStatus {
    /// Records `error` if it says that the saved versions may not be
    /// published, rather than that checking them failed.
    fn note_refusal(&mut self, error: &jdx_err::Report) {
        if error.downcast_ref::<publish::Refused>().is_none() {
            return;
        }
        let previous = self.publish_refusal.take();
        self.publish_refusal = Some(PublishRefusal {
            error: format!("{error:#}"),
            attempts: previous
                .as_ref()
                .map_or(0, |refusal| refusal.attempts)
                .saturating_add(1),
            since: previous.map_or_else(hstore::now_rfc3339, |refusal| refusal.since),
        });
    }

    /// Records a sync that finished. A refusal it did not check again stays.
    fn record_success(&mut self) {
        self.last_error = None;
        self.failing_since = None;
        self.consecutive_failures = 0;
        self.backoff_until = None;
    }

    /// Records a sync that failed. A refusal to publish has its own record,
    /// so that neither kind of failure hides or ages the other.
    fn record_failure(&mut self, error: &jdx_err::Report) {
        let error = format!("{error:#}");
        if self
            .publish_refusal
            .as_ref()
            .is_some_and(|refusal| refusal.error == error)
        {
            self.last_error = None;
            self.failing_since = None;
            self.consecutive_failures = 0;
            return;
        }
        self.last_error = Some(error);
        self.failing_since.get_or_insert_with(hstore::now_rfc3339);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }
}

fn no_directories(count: &usize) -> bool {
    *count == 0
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

pub(crate) fn status_path(state_dir: &Path) -> PathBuf {
    hstore::store_dir_in(state_dir).join("sync.json")
}

pub fn read_status(state_dir: &Path) -> Result<SyncStatus> {
    let path = status_path(state_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(SyncStatus::default()),
        Err(err) => return Err(err).wrap_err_with(|| format!("cannot read sync state {}; repair its permissions or restore it from a backup before syncing", display_path(&path))),
    };
    serde_json::from_str(&text).wrap_err_with(|| format!("invalid sync state {}; restore a valid copy before syncing; the existing state has been preserved", display_path(&path)))
}

pub(crate) fn write_status(state_dir: &Path, status: &SyncStatus) -> Result<()> {
    hstore::write_json(&status_path(state_dir), status)
}

#[cfg(test)]
mod status_read_tests {
    use super::*;

    #[test]
    fn missing_sync_status_is_empty_but_invalid_state_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_status(dir.path()).unwrap().conflicts.is_empty());
        let path = status_path(dir.path());
        mise_util::file::create_dir_all(path.parent().unwrap()).unwrap();
        let invalid = b"{\"resolutions\": broken";
        std::fs::write(&path, invalid).unwrap();
        assert!(
            read_status(dir.path())
                .unwrap_err()
                .to_string()
                .contains("invalid sync state")
        );
        assert_eq!(std::fs::read(&path).unwrap(), invalid);
    }

    #[test]
    fn unreadable_sync_status_is_not_treated_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        mise_util::file::create_dir_all(status_path(dir.path())).unwrap();
        assert!(
            read_status(dir.path())
                .unwrap_err()
                .to_string()
                .contains("cannot read sync state")
        );
    }
}

#[derive(Debug, Default)]
pub struct SyncOutcome {
    pub published: Option<String>,
    /// Incoming changes waiting for `mise dot pull`, counting the
    /// repository's own changes as one.
    pub pending: usize,
    /// Of those, the repository changed in a way that writes no file here:
    /// another machine's own versions, or enrollment.
    pub pending_repository: bool,
    /// Directories whose permissions a pull would change here.
    pub pending_directories: usize,
    pub conflicts: usize,
    pub fetched_upstream: Option<String>,
    /// Why this machine may not publish, when an earlier sync was refused
    /// and this one did not check again.
    pub publish_refusal: Option<String>,
}

pub struct SyncRequest {
    pub fetch_only: bool,
    /// Skip the plaintext ancestry audit for this sync.
    pub allow_plaintext_history: bool,
    /// Save the tracked set first, so what is published is what is on
    /// disk. The watcher passes `false`: it saves on its own schedule, and a
    /// throttled file's held version or a manual-save entry's unsaved edits
    /// must not reach the repository through a sync.
    pub capture: bool,
    /// The repository to use instead of `[history.origin]` (onboarding,
    /// before the configuration that declares it is in place).
    pub origin: Option<OriginTomlConfig>,
    /// No network: reconcile against the branch as last fetched and record
    /// what is pending (after an incoming configuration declared more).
    pub offline: bool,
    /// A preview: nothing is announced (the caller puts the recorded state
    /// back afterwards).
    pub dry_run: bool,
}

impl SyncRequest {
    pub fn new(fetch_only: bool) -> Self {
        Self {
            fetch_only,
            allow_plaintext_history: false,
            capture: true,
            origin: None,
            offline: false,
            dry_run: false,
        }
    }
}

/// The connected origin, or why there is none.
pub fn origin() -> Result<OriginTomlConfig> {
    if crate::history::local::active() {
        bail!("local-only history is never shared with a setup repository");
    }
    if let Some((_, origin)) = crate::history::config::origin()? {
        return Ok(origin);
    }
    // recorded when it was connected: a fresh machine's declaration may
    // still be on its way in the configuration being pulled
    let status = read_status(&super::super::local::root())?;
    if let (Some(url), Some(branch), false) =
        (status.origin_url, status.origin_branch, status.disconnected)
    {
        return Ok(OriginTomlConfig::plain(url, branch));
    }
    bail!("no setup repository is connected; `mise dot origin set <url>` connects one")
}

/// Runs one synchronization.
pub fn sync(store: &Store, tracked: &TrackedSet, request: &SyncRequest) -> Result<SyncOutcome> {
    let _sync_lock = lock(store)?;
    sync_locked(store, tracked, request)
}

/// Runs one synchronization while the caller holds the sync lock.
pub(crate) fn sync_locked(
    store: &Store,
    tracked: &TrackedSet,
    request: &SyncRequest,
) -> Result<SyncOutcome> {
    // Synchronizing publishes and applies, so it does not run on a rule
    // set that could not be fully built: the missing rules are exactly
    // the paths that would then look selected here.
    tracked.refuse_unusable_exclusions()?;
    let origin = match &request.origin {
        Some(origin) => origin.clone(),
        None => origin()?,
    };
    let repo = store
        .repo()
        .ok_or_else(|| jdx_err::err!("synchronizing requires git"))?;
    let mode = SyncMode::current()?;
    let allow_plaintext_history = request.allow_plaintext_history
        || mise_settings::Settings::get()
            .history
            .allow_plaintext_history;
    let state_dir = store.state_dir();
    let recorded_status = || -> Result<SyncStatus> {
        let mut status = read_status(state_dir)?;
        // nothing is refused where nothing is to be published, whether or
        // not the origin can be reached
        if !mode.publishes() {
            status.publish_refusal = None;
        }
        Ok(status)
    };
    let mut status = recorded_status()?;
    let remote = Remote::new(repo, &origin.url);
    let mut outcome = SyncOutcome::default();
    // set while the recorded status may be newer than `status`
    let mut status_unread = false;

    let result = (|| -> Result<()> {
        if !request.offline {
            // a branch that vanished from a repository this machine had
            // synced with is not an empty upstream: reading it as one would
            // queue the deletion of every file it held
            let format = repo.object_format()?;
            let fetched = crate::history::convert::fetch(store, &remote, &origin.branch, false);
            // a conversion moved the recorded status to the new ids, even
            // when the fetch after it failed
            if repo.object_format().map_or(true, |now| now != format) {
                status_unread = true;
                status = recorded_status()?;
                status_unread = false;
            }
            let found = fetched?;
            if !found && status.upstream_commit.is_some() {
                bail!(
                    "the setup branch `{}` is not at {} any more (renamed, or deleted?); nothing was changed. `mise dot origin set {} --branch <name>` follows a renamed branch",
                    origin.branch,
                    origin.url,
                    origin.url
                );
            }
            // a machine that has never synced has no vanished-branch signal,
            // so a branch this repository does not have (a declaration that
            // named the wrong one, or omitted it and took the default) must
            // not read as an empty upstream either
            if !found {
                super::origin::refuse_missing_branch(&remote, &origin.branch, &origin.url)?;
            }
            if !found && repo.ref_oid(UPSTREAM_REF)?.is_some() {
                repo.delete_ref(UPSTREAM_REF)?;
            }
            status.last_fetch = Some(hstore::now_rfc3339());
            // what an interrupted push left origin holding is fetched now
            repo.delete_ref(PUSHING_REF)?;
        }
        let mut upstream_commit = repo.ref_oid(UPSTREAM_REF)?;
        outcome.fetched_upstream = upstream_commit.clone();
        let repo_state = format::detect(repo, upstream_commit.as_deref())?;
        repo_state.check()?;
        if repo_state == RepoState::Unmarked && !status.adopted {
            bail!(
                "{} is an existing repository without the mise marker; `mise dot origin set {}` previews how it would be adopted",
                origin.url,
                origin.url
            );
        }
        // ours is the saved version: save what is live first, so a fresh
        // machine's existing files take part in adoption
        if request.capture
            && !(repo
                .ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF)?
                .is_none()
                && upstream_commit.is_some()
                && tracked.manifest.enrollment.is_empty())
        {
            capture_now(store, tracked);
            // a baseline of paths that do not exist yet holds no file: the
            // origin's history replaces it rather than read as unrelated
            super::origin::discard_contentless_history(repo)?;
        }
        let mut shared = share::current(repo, tracked)?;
        let unsaved = unsaved_paths(repo, tracked, &shared)?;
        let publish = mode.publishes() && !request.fetch_only && !request.offline;
        if publish
            && !allow_plaintext_history
            && let Some(head) = repo.ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF)?
        {
            audit_publication(repo, &head, tracked).inspect_err(|err| status.note_refusal(err))?;
        }
        let mut plans;
        let mut attempts = 0;
        loop {
            attempts += 1;
            let upstream = reconcile::upstream_with_interaction(
                repo,
                upstream_commit.as_deref(),
                request.capture && console::user_attended_stderr(),
            )?;
            let sync_state = state::load(repo)?;
            plans = prepare(
                repo,
                state_dir,
                tracked,
                &shared,
                &upstream,
                &unsaved,
                &mut status,
            )?;
            // Observing identical versions establishes a baseline even when
            // there is no publication (including fetch-only connections).
            let mut observed = sync_state.clone();
            for plan in &plans {
                if plan.is_noop() {
                    observed.insert(plan.branch_path.clone(), plan.next.clone());
                }
            }
            if observed != sync_state {
                state::save(repo, &observed, "observed identical versions")?;
            }
            if !publish
                || status.pending_repository
                || status.application_failure.is_some()
                || status.validation_error.is_some()
                // Publication must wait for the entire incoming setup, not
                // just configuration or encrypted paths. A merge cannot be
                // acknowledged while its live application is still pending.
                || plans.iter().any(|plan| plan.apply.is_some())
                || plans.iter().any(|plan| plan.conflict.is_some())
            {
                break;
            }
            let accepted = plans
                .iter()
                .filter(|plan| plan.conflict.is_none() && plan.apply.is_none())
                .map(|plan| plan.branch_path.clone())
                .collect();
            let built = publish::build(
                repo,
                upstream_commit.as_deref(),
                shared.checkpoint.as_deref(),
                &accepted,
                allow_plaintext_history,
            )
            .inspect_err(|err| status.note_refusal(err))?;
            // With the check skipped, only a finished push settles it.
            if !allow_plaintext_history || built.is_none() {
                status.publish_refusal = None;
            }
            let Some(commit) = built else {
                break;
            };
            // The candidate may be our own new merge commit. A rejected
            // push must retry from it, without treating it as another
            // writer's change or dropping either parent history.
            shared.checkpoint = Some(commit.clone());
            // origin may accept this before we can record that it did
            repo.update_ref(PUSHING_REF, &commit, repo.ref_oid(PUSHING_REF)?.as_deref())?;
            match publish::push(&remote, &origin.branch, &commit, upstream_commit.as_deref())? {
                PushOutcome::Done => {
                    outcome.published = Some(commit.clone());
                    status.last_publish = Some(hstore::now_rfc3339());
                    status.publish_refusal = None;
                    repo.update_ref(UPSTREAM_REF, &commit, upstream_commit.as_deref())?;
                    repo.delete_ref(PUSHING_REF)?;
                    upstream_commit = Some(commit);
                    // the published plans are acknowledged now
                    let mut next_state = sync_state.clone();
                    for plan in &plans {
                        if plan.publish.is_some() {
                            next_state.insert(plan.branch_path.clone(), plan.next.clone());
                        }
                    }
                    for plan in &plans {
                        if plan.publish.is_none() && plan.apply.is_none() && plan.conflict.is_none()
                        {
                            next_state.insert(plan.branch_path.clone(), plan.next.clone());
                        }
                    }
                    state::save(repo, &next_state, "published")?;
                    // the applications and conflicts are relative to the new head
                    let upstream = reconcile::upstream_with_interaction(
                        repo,
                        upstream_commit.as_deref(),
                        request.capture && console::user_attended_stderr(),
                    )?;
                    plans = prepare(
                        repo,
                        state_dir,
                        tracked,
                        &shared,
                        &upstream,
                        &unsaved,
                        &mut status,
                    )?;
                    break;
                }
                // origin answered: the commit is not there
                PushOutcome::Rejected(reason) if attempts < PUSH_RETRIES => {
                    repo.delete_ref(PUSHING_REF)?;
                    debug!("history sync: publication rejected, fetching again: {reason}");
                    remote.fetch(&origin.branch)?;
                    upstream_commit = repo.ref_oid(UPSTREAM_REF)?;
                }
                PushOutcome::Rejected(reason) => {
                    repo.delete_ref(PUSHING_REF)?;
                    bail!("publication kept being rejected after {attempts} attempts: {reason}")
                }
            }
        }
        status.upstream_commit = upstream_commit.clone();
        record_pending(&mut status, &plans, &Roots::current(), &shared.objects());
        outcome.pending =
            status.pending_applications.len() + usize::from(status.pending_repository);
        outcome.pending_repository = status.pending_repository;
        outcome.pending_directories = status.pending_directories;
        outcome.conflicts = status.conflicts.len();
        status.record_success();
        outcome.publish_refusal = status
            .publish_refusal
            .as_ref()
            .map(|refusal| refusal.error.clone());
        if !request.dry_run {
            notify_new_conflicts(&mut status);
        }
        Ok(())
    })();
    if status_unread {
        // writing `status` would undo the conversion's
        return result.map(|()| outcome);
    }
    if let Err(err) = &result {
        status.pending_applications.clear();
        status.record_failure(err);
        if !request.dry_run {
            notify_new_conflicts(&mut status);
        }
    }
    if let Err(write_error) = write_status(state_dir, &status) {
        return match result {
            Err(error) => Err(error.wrap_err(format!(
                "also failed to record sync health: {write_error:#}"
            ))),
            Ok(()) => Err(write_error),
        };
    }
    result.map(|()| outcome)
}

/// How long a status update waits for a running sync or pull to finish.
pub(crate) const STATUS_LOCK_WAIT: Duration = Duration::from_secs(5);
const STATUS_LOCK_POLL: Duration = Duration::from_millis(100);

fn audit_publication(
    repo: &crate::history::shadow::HistoryRepo,
    head: &str,
    tracked: &TrackedSet,
) -> Result<()> {
    let protected = tracked
        .entries
        .iter()
        .filter(|entry| entry.policy.encrypt)
        .map(|entry| entry.tree_path(&entry.path))
        .collect::<Result<_>>()?;
    super::files::audit_history(repo, head, &protected)
}

fn lock_path(state_dir: &Path) -> PathBuf {
    hstore::store_dir_in(state_dir).join("sync.lock")
}

/// The sync lock: every reader-then-writer of `sync.json` holds it. A sync
/// or pull takes it for its whole duration and fails at once when another
/// holds it.
pub fn lock(store: &Store) -> Result<fslock::LockFile> {
    lock_in(store.state_dir())
}

pub(crate) fn lock_in(state_dir: &Path) -> Result<fslock::LockFile> {
    let lock = mise_util::lock_file::LockFile::at(&lock_path(state_dir))
        .try_lock()?
        .ok_or_else(|| jdx_err::err!("another setup sync or pull is running; retry shortly"))?;
    finish_conversion(state_dir)?;
    Ok(lock)
}

/// Finishes a conversion of the object format that stopped before its
/// bookkeeping was done, so nothing reads or writes `sync.json` before the
/// conversion's version of it is written. The caller holds the sync lock.
fn finish_conversion(state_dir: &Path) -> Result<()> {
    if crate::history::convert::is_pending(state_dir) {
        // opening the store finishes it, unless its repository is unusable
        let store = Store::open_in(state_dir)?;
        if crate::history::convert::is_pending(state_dir) {
            bail!(
                "a conversion of the history's object format is unfinished, and the history cannot be opened to finish it: {}",
                store
                    .unavailable()
                    .unwrap_or("the repository is unavailable")
            );
        }
    }
    Ok(())
}

/// Changes one thing in `sync.json` under the sync lock, reading the record
/// again first, so a sync or pull that finished meanwhile is not written
/// over with an older copy. Waits up to `wait` for a running one;
/// `Duration::ZERO` tries once.
pub(crate) fn update_status(
    state_dir: &Path,
    wait: Duration,
    mutate: impl FnOnce(&mut SyncStatus),
) -> Result<()> {
    let _lock = lock_wait(state_dir, wait)?;
    let mut status = read_status(state_dir)?;
    mutate(&mut status);
    write_status(state_dir, &status)
}

pub(crate) fn lock_wait(state_dir: &Path, wait: Duration) -> Result<fslock::LockFile> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(lock) = mise_util::lock_file::LockFile::at(&lock_path(state_dir)).try_lock()? {
            finish_conversion(state_dir)?;
            return Ok(lock);
        }
        if Instant::now() >= deadline {
            bail!("another setup sync or pull is running; retry shortly");
        }
        std::thread::sleep(STATUS_LOCK_POLL);
    }
}

/// A desktop notification for conflicts that newly need a decision, when
/// `history.notify` is on. Notify once per whole-setup pause, not per path.
/// Never blocks; a failure is only logged.
fn notify_new_conflicts(status: &mut SyncStatus) {
    notify_conflicts_with(
        status,
        mise_settings::Settings::get().history.notify,
        crate::history::notify::send,
    );
}

fn notify_conflicts_with(status: &mut SyncStatus, enabled: bool, send: impl FnOnce(&str, &str)) {
    let current: BTreeSet<String> = status
        .conflicts
        .iter()
        .map(|conflict| conflict.branch_path.clone())
        .collect();
    if !current.is_empty() && !status.conflict_pause_observed && enabled {
        let roots = Roots::current();
        let lines: Vec<String> = status
            .conflicts
            .iter()
            .take(1)
            .map(|conflict| {
                let path = roots
                    .locate(&conflict.branch_path)
                    .path()
                    .map(display_path)
                    .unwrap_or_else(|| conflict.branch_path.clone());
                let mut chars = path.chars().filter(|ch| !ch.is_control());
                let mut path: String = chars.by_ref().take(80).collect();
                if chars.next().is_some() {
                    path.push('…');
                }
                path
            })
            .collect();
        let more = current.len().saturating_sub(1);
        let body = if more > 0 {
            let noun = if more == 1 { "file" } else { "files" };
            format!("{} and {more} other {noun}", lines.join(""))
        } else {
            lines.join("\n")
        };
        send(
            "mise: dotfile sync paused",
            &format!(
                "Conflicting changes in {body}.\nLocal saves still work. For resolution steps, run:\nmise dot status"
            ),
        );
    }
    status.conflict_pause_observed = !current.is_empty();
}

/// Saves the tracked set now (deduplicated against the newest checkpoint),
/// so the versions this sync publishes are what is on disk.
pub(crate) fn capture_now(store: &Store, tracked: &TrackedSet) {
    use crate::history::checkpoint::Draft;
    use crate::history::store::Trigger;
    let capture = || -> Result<()> {
        let Some(_operation) = crate::history::scope::try_operation_lock(store, tracked)? else {
            debug!("history sync: a write operation is active; keeping the existing saved commits");
            return Ok(());
        };
        store.attempt(tracked, Draft::new(Trigger::Edit))?;
        Ok(())
    };
    match capture() {
        Ok(_) => {}
        Err(err) => warn!("history sync: could not save the current state first: {err:#}"),
    }
}

/// Records what is left to apply or decide, keeping the newest upstream
/// version for a path whose application was already pending.
fn record_pending(
    status: &mut SyncStatus,
    plans: &[PathPlan],
    roots: &Roots,
    shared: &BTreeMap<String, Object>,
) {
    status.conflicts = plans
        .iter()
        .filter_map(|plan| plan.conflict.clone())
        .collect();
    status.skipped = plans
        .iter()
        .filter_map(|plan| {
            Some(SkippedPath {
                branch_path: plan.branch_path.clone(),
                reason: plan.skipped.clone()?,
            })
        })
        .collect();
    status.pending_applications = plans
        .iter()
        .filter(|plan| plan.conflict.is_none())
        .filter_map(|plan| {
            let object = plan.apply.clone()?;
            roots.locate(&plan.branch_path).path()?;
            Some(PendingApplication {
                branch_path: plan.branch_path.clone(),
                object,
                configuration: is_configuration(&plan.branch_path),
                next: plan.next.clone(),
                local: shared.get(&plan.branch_path).cloned(),
            })
        })
        .collect();
    // said until `mise bootstrap` ran, even once the configuration is written
    status.declarations_changed = status.declarations_changed
        || status
            .pending_applications
            .iter()
            .any(|pending| pending.configuration);
}

/// Rebuild the incoming plan against current saved files and the latest
/// fetched branch. Pull never trusts an old pending plan after a save.
pub(crate) fn refresh(store: &Store, tracked: &TrackedSet, status: &mut SyncStatus) -> Result<()> {
    refresh_with_interaction(store, tracked, status, false)
}

pub fn refresh_with_interaction(
    store: &Store,
    tracked: &TrackedSet,
    status: &mut SyncStatus,
    interactive: bool,
) -> Result<()> {
    let repo = store
        .repo()
        .ok_or_else(|| jdx_err::err!("planning requires git"))?;
    let shared = share::current(repo, tracked)?;
    let upstream = reconcile::upstream_with_interaction(
        repo,
        repo.ref_oid(UPSTREAM_REF)?.as_deref(),
        interactive,
    )?;
    let plans = prepare(
        repo,
        store.state_dir(),
        tracked,
        &shared,
        &upstream,
        &unsaved_paths(repo, tracked, &shared)?,
        status,
    )?;
    status.upstream_commit = upstream.commit;
    record_pending(status, &plans, &Roots::current(), &shared.objects());
    Ok(())
}

/// First resolve configuration, then discover its complete incoming write
/// set in memory. Publication never gets ahead of this second preflight.
fn prepare(
    repo: &crate::history::shadow::HistoryRepo,
    state_dir: &Path,
    tracked: &TrackedSet,
    report: &share::ShareReport,
    upstream: &reconcile::Upstream,
    unsaved: &BTreeSet<String>,
    status: &mut SyncStatus,
) -> Result<Vec<PathPlan>> {
    let shared = &report.objects();
    let incoming =
        incoming_tracking(repo, tracked).inspect_err(|error| repository_conflict(status, error))?;
    let tracked = &incoming;
    let roots = Roots::current();
    // **A live file that already holds the incoming version has no edit
    // for the incoming write to overwrite.** An apply interrupted after its
    // write leaves exactly that: the file is the incoming version, its
    // checkpoint was never recorded, and holding it as an unsaved edit
    // paused sharing over a change nobody made.
    let unsaved: BTreeSet<String> = unsaved
        .iter()
        .filter(|branch_path| !holds_incoming(repo, &roots, upstream, branch_path))
        .cloned()
        .collect();
    let unsaved = &unsaved;
    // Git ancestry, not a machine's replaceable acknowledgement cache,
    // determines the shared baseline. Losing local bookkeeping must not
    // turn an ordinary incoming edit into an unrelated adoption conflict.
    let heads = super::graph::Heads::read(repo)?;
    status.upstream_commit = heads.remote.clone();
    status.pending_repository = match &heads.local {
        Some(local) => {
            crate::history::manifest::Manifest::read(repo, local)?.as_ref()
                != Some(&tracked.manifest)
        }
        None => heads.remote.is_some(),
    };
    let repository_tree = incoming_repository_tree(repo, tracked)
        .inspect_err(|error| repository_conflict(status, error))?;
    status.pending_repository |= repository_tree.is_some();
    status.pending_directories = 0;
    if let Some(tree) = repository_tree.as_deref().or(heads.remote.as_deref()) {
        status.pending_directories = super::directories::plan(repo, tracked, tree)
            .inspect_err(|error| repository_conflict(status, error))?
            .len();
    }
    if heads.remote != upstream.commit {
        bail!("origin changed while planning; reconcile again");
    }
    let baseline = reconcile::upstream(repo, heads.base.as_deref())?;
    let local_manifest = heads
        .local
        .as_deref()
        .map(|head| crate::history::manifest::Manifest::read(repo, head))
        .transpose()?
        .flatten()
        .unwrap_or_default();
    let record = |object: Object| state::SyncRecord {
        acknowledged: Some(object.clone()),
        reconciled: Some(object.clone()),
        applied: Some(object),
        upstream_commit: heads.base.clone(),
    };
    let mut sync_state: state::SyncState = baseline
        .files
        .into_iter()
        .map(|(path, object)| (path, record(object)))
        .collect();
    // a stream this machine does not hold shares no baseline with upstream:
    // its baseline is the version it last held, and without one,
    // reconciling it is adopting it
    for (path, base) in &report.unheld {
        match base {
            Some(base) => sync_state.insert(path.clone(), record(base.clone())),
            None => sync_state.remove(path),
        };
    }
    let uncaptured = uncaptured_upstream(repo, upstream);
    let reconcile_set = |set: &TrackedSet| {
        // one compiled exclude set for the whole pass: the question is
        // asked once per upstream path and the patterns do not change
        let exclude = set.exclude_set()?;
        let selected = reconcile::Upstream {
            commit: upstream.commit.clone(),
            files: upstream
                .files
                .iter()
                .filter(|(path, object)| {
                    eligible(&roots, set, &exclude, path)
                        || (reconcile::is_gitlink(Some(object)) && owns_stream(&roots, set, path))
                })
                .map(|(path, object)| (path.clone(), object.clone()))
                .collect(),
        };
        let mut plans =
            reconcile::reconcile(repo, shared, &selected, &sync_state, unsaved, &set.manifest)?;
        // Old acknowledgements are not authority to delete a path this
        // machine no longer declares or selects.
        plans.retain(|plan| {
            eligible(&roots, set, &exclude, &plan.branch_path)
                || (plan.skipped.is_some() && owns_stream(&roots, set, &plan.branch_path))
        });
        plans.retain(|plan| !uncaptured_deletion(&roots, set, &uncaptured, plan));
        for (path, object) in shared {
            let local_mode = roots.locate(path).path().map_or_else(
                || Ok(local_manifest.file_permissions(path, Some(object))),
                |local| {
                    super::apply::saved_permissions(
                        repo,
                        heads.local.as_deref(),
                        path,
                        Some(object),
                        local,
                    )
                },
            )?;
            if reconcile::is_gitlink(Some(object))
                || !eligible(&roots, set, &exclude, path)
                || local_mode == set.manifest.file_permissions(path, Some(object))
            {
                continue;
            }
            if let Some(plan) = plans.iter_mut().find(|plan| plan.branch_path == *path) {
                if plan.conflict.is_none() && plan.apply.is_none() {
                    plan.apply = Some(Some(object.clone()));
                }
            } else {
                plans.push(PathPlan {
                    branch_path: path.clone(),
                    apply: Some(Some(object.clone())),
                    next: state::SyncRecord {
                        acknowledged: Some(object.clone()),
                        reconciled: Some(object.clone()),
                        applied: Some(object.clone()),
                        upstream_commit: upstream.commit.clone(),
                    },
                    ..Default::default()
                });
            }
        }
        Ok::<_, jdx_err::Report>(plans)
    };
    let mut plans = reconcile_set(tracked)?;
    apply_resolutions(repo, status, shared, upstream, &mut plans)?;
    reconcile::skip_pointer_applications(&mut plans, shared);
    status.validation_error = None;
    // Source deletion and invalid source types matter even when the bootstrap
    // configuration itself is unchanged or deliberately not tracked.
    if plans.iter().any(|plan| plan.apply.is_some()) {
        let validation = (|| -> Result<()> {
            let prospective = super::preflight::prospective(
                repo,
                state_dir,
                tracked,
                &as_written(status, &plans),
            )?;
            // **A machine that keeps its own configuration over an adoption
            // still takes the repository's files.** It has no history yet,
            // so the declarations read from that configuration are all a
            // prospective set holds: a new machine's configuration, which
            // usually declares no dotfiles, would select none of them. Plan
            // with the repository's enrollment instead; the incoming
            // configuration bodies above are still validated, and the
            // sources the configuration as written requires are still
            // checked below.
            let prospective = if keeps_configuration(status) {
                let mut selected = tracked.clone();
                selected.required_sources = prospective.required_sources;
                selected
            } else {
                prospective
            };
            plans = reconcile_set(&prospective)?;
            apply_resolutions(repo, status, shared, upstream, &mut plans)?;
            reconcile::skip_pointer_applications(&mut plans, shared);
            super::preflight::sources(repo, &prospective, &as_written(status, &plans))
        })();
        if let Err(error) = validation {
            status.validation_error = Some(format!("{error:#}"));
            for plan in &mut plans {
                if plan.apply.is_some() {
                    plan.conflict = Some(Conflict {
                        branch_path: plan.branch_path.clone(),
                        kind: reconcile::ConflictKind::InvalidIncoming,
                        local: shared.get(&plan.branch_path).cloned(),
                        remote: upstream.files.get(&plan.branch_path).cloned(),
                        base: plan.next.acknowledged.clone(),
                    });
                    plan.publish = None;
                }
            }
        }
    }
    Ok(plans)
}

/// Whether the live file at `branch_path` already is its incoming version.
fn holds_incoming(
    repo: &crate::history::shadow::HistoryRepo,
    roots: &Roots,
    upstream: &reconcile::Upstream,
    branch_path: &str,
) -> bool {
    let located = roots.locate(branch_path);
    let (Some(path), Some(incoming)) = (located.path(), upstream.files.get(branch_path)) else {
        return false;
    };
    super::apply::live_object(repo, path)
        .is_ok_and(|live| super::apply::same_object(&live, &Some(incoming.clone())))
}

fn repository_conflict(status: &mut SyncStatus, error: &jdx_err::Report) {
    status.pending_repository = true;
    status.validation_error = Some(format!("{error:#}"));
    status.conflicts = vec![Conflict {
        branch_path: crate::history::manifest::PATH.into(),
        kind: reconcile::ConflictKind::Repository,
        local: None,
        remote: None,
        base: None,
    }];
}

/// The plans as they change this machine's files: a file kept over an
/// adoption stays as it is, so the repository's version it records is
/// never written here and is not validated as incoming.
fn as_written(status: &SyncStatus, plans: &[PathPlan]) -> Vec<PathPlan> {
    plans
        .iter()
        .cloned()
        .map(|mut plan| {
            if status
                .resolutions
                .get(&plan.branch_path)
                .is_some_and(|choice| choice.keep_live)
            {
                plan.apply = None;
            }
            plan
        })
        .collect()
}

/// Whether a fresh adoption keeps a configuration file as it is here.
fn keeps_configuration(status: &SyncStatus) -> bool {
    status
        .resolutions
        .iter()
        .any(|(path, choice)| choice.keep_live && is_configuration(path))
}

fn apply_resolutions(
    repo: &crate::history::shadow::HistoryRepo,
    status: &mut SyncStatus,
    shared: &BTreeMap<String, Object>,
    upstream: &reconcile::Upstream,
    plans: &mut [PathPlan],
) -> Result<()> {
    let roots = Roots::current();
    let local_head = repo.ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF)?;
    let remote_manifest = upstream
        .commit
        .as_deref()
        .map(|head| crate::history::manifest::Manifest::read(repo, head))
        .transpose()?
        .flatten()
        .unwrap_or_default();
    let mut invalid = vec![];
    for (path, choice) in &status.resolutions {
        let live = match roots.locate(path).path() {
            Some(local) => match super::apply::live_object(repo, local) {
                Ok(live) => live,
                Err(_) => {
                    invalid.push(path.clone());
                    continue;
                }
            },
            None => {
                invalid.push(path.clone());
                continue;
            }
        };
        if shared.get(path) != choice.local.as_ref()
            || upstream.files.get(path) != choice.remote.as_ref()
            || live != choice.live
            || roots
                .locate(path)
                .path()
                .map(|local| {
                    super::apply::saved_permissions(
                        repo,
                        local_head.as_deref(),
                        path,
                        shared.get(path),
                        local,
                    )
                })
                .transpose()?
                .flatten()
                != choice.local_mode
            || remote_manifest.file_permissions(path, upstream.files.get(path))
                != choice.remote_mode
            || roots
                .locate(path)
                .path()
                .map(super::apply::live_permissions)
                .transpose()?
                .flatten()
                != choice.live_mode
        {
            invalid.push(path.clone());
            continue;
        }
        if let Some(plan) = plans.iter_mut().find(|plan| plan.branch_path == *path) {
            plan.conflict = None;
            if choice.take_remote {
                plan.publish = None;
                plan.apply = Some(choice.remote.clone());
                plan.next.reconciled = choice.remote.clone();
            } else {
                plan.apply = None;
                plan.publish = Some(choice.local.clone());
                let oid = choice.local.clone();
                plan.next.acknowledged = oid.clone();
                plan.next.reconciled = oid.clone();
                plan.next.applied = oid;
            }
        }
    }
    for path in invalid {
        status.resolutions.remove(&path);
    }
    // A clean text merge is not sufficient: inspect every incoming live
    // path before any publication, so unsaved or staged edits pause the
    // whole setup instead of being discovered after other files shipped.
    let fresh = repo
        .ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF)?
        .is_none();
    let incoming_paths: Vec<_> = plans
        .iter()
        .filter(|plan| plan.apply.is_some())
        .filter_map(|plan| {
            roots
                .locate(&plan.branch_path)
                .path()
                .map(Path::to_path_buf)
        })
        .collect();
    let staged = super::apply::staged_paths(incoming_paths.iter().map(PathBuf::as_path))?;
    for plan in plans {
        let Some(incoming) = &plan.apply else {
            continue;
        };
        let located = roots.locate(&plan.branch_path);
        let Some(path) = located.path() else {
            continue;
        };
        let mut kind = None;
        let kept = status
            .resolutions
            .get(&plan.branch_path)
            .is_some_and(|choice| choice.keep_live);
        // a kept file is never written, so its incoming version need not parse
        if let Some((_, oid)) = incoming
            && !kept
            && is_configuration(&plan.branch_path)
            && path.extension().is_some_and(|ext| ext == "toml")
            && toml::from_str::<toml::Value>(&String::from_utf8_lossy(&repo.cat_object(oid)?))
                .is_err()
        {
            kind = Some(reconcile::ConflictKind::InvalidIncoming);
        }
        let live = super::apply::live_object(repo, path);
        let live_is_incoming = live
            .as_ref()
            .is_ok_and(|live| super::apply::same_object(live, incoming));
        match live {
            // a live file that already is the incoming version loses
            // nothing to its write: a machine adopting files it already
            // has, or an apply interrupted before it was recorded
            Ok(live)
                if !super::apply::same_object(&live, &shared.get(&plan.branch_path).cloned())
                    && !live_is_incoming
                    && !status
                        .resolutions
                        .get(&plan.branch_path)
                        .is_some_and(|r| r.take_remote) =>
            {
                kind = kind.or(Some(reconcile::ConflictKind::UnsavedEdits));
            }
            // Only the live path's own fault is a conflict: neither side of
            // the repository changed type, so say what is really there. A
            // repository or process failure is nobody's to fix by hand, so it
            // stops the pass with its own error instead of posing as one.
            Err(err) if err.downcast_ref::<super::apply::UnusableLive>().is_some() => {
                kind = kind.or(Some(reconcile::ConflictKind::UnusableLive));
            }
            Err(err) => return Err(err),
            _ => {}
        }
        // and the same for its mode: one the incoming write would set
        // anyway is not an edit, while a mode matching neither side is
        let mode_edited = || -> Result<bool> {
            let live_mode = super::apply::live_permissions(path)?;
            if live_mode
                == super::apply::saved_permissions(
                    repo,
                    local_head.as_deref(),
                    &plan.branch_path,
                    shared.get(&plan.branch_path),
                    path,
                )?
            {
                return Ok(false);
            }
            let incoming_mode = super::apply::permissions_at(
                repo,
                upstream.commit.as_deref(),
                &plan.branch_path,
                incoming.as_ref(),
            )?;
            Ok(!(live_is_incoming && live_mode == incoming_mode))
        };
        if !fresh
            && mode_edited()?
            && !status
                .resolutions
                .get(&plan.branch_path)
                .is_some_and(|r| r.take_remote)
        {
            kind = kind.or(Some(reconcile::ConflictKind::UnsavedEdits));
        }
        if super::apply::has_staged_changes(&staged, path) {
            kind = kind.or(Some(reconcile::ConflictKind::StagedEdits));
        }
        if let Some(kind) = kind {
            plan.conflict = Some(Conflict {
                branch_path: plan.branch_path.clone(),
                kind,
                local: shared.get(&plan.branch_path).cloned(),
                remote: upstream.files.get(&plan.branch_path).cloned(),
                base: plan.next.acknowledged.clone(),
            });
            plan.publish = None;
        }
    }
    Ok(())
}

/// Whether an upstream path belongs on this machine: configuration and
/// sources always; a tracked entry's stream only when it is the one this
/// machine selects (its variant, or the base stream when it has none), so
/// another platform's version is never applied here and never read as a
/// change. Undeclared paths wait for prospective incoming configuration;
/// their absence from this machine is not a publication of a deletion.
fn owns_stream(roots: &Roots, tracked: &TrackedSet, branch_path: &str) -> bool {
    match roots.locate(branch_path) {
        Located::Tracked { path, variant } => tracked
            .entry_for(&path)
            .is_some_and(|entry| entry.variant == variant),
        Located::Config(path) => tracked
            .entry_for(&path)
            .is_some_and(|entry| entry.variant.is_none()),
        Located::Marker | Located::Unmapped => false,
    }
}

/// Streams the incoming commit recorded as not captured: a directory the
/// saving machine skipped (a cache, a nested repository) or could not read.
/// They stay portable stream names, variant included, so a skip in one
/// variant never matches a path of another and no local spelling of the
/// home directory enters the comparison. A commit from an older mise, or
/// one whose record cannot be read, names none, which is how sync behaved
/// before.
fn uncaptured_upstream(
    repo: &crate::history::shadow::HistoryRepo,
    upstream: &reconcile::Upstream,
) -> Vec<String> {
    let Some(commit) = &upstream.commit else {
        return vec![];
    };
    repo.uncaptured_streams(commit).unwrap_or_default()
}

/// **What the saving machine skipped is not a deletion.** Another machine
/// that tags a directory as a cache stops saving it, so its next commit
/// lacks files this machine still has and still tracks (it has no tag).
/// Applying that absence would delete them here; the commit records the
/// skip, and a plain deletion under it is left alone. An omission counts
/// only for the entry owning the path, as when a save retains files
/// (`omission_covers`), so a file deleted under a separately tracked entry
/// inside the skipped directory is still deleted.
fn uncaptured_deletion(
    roots: &Roots,
    tracked: &TrackedSet,
    uncaptured: &[String],
    plan: &PathPlan,
) -> bool {
    if uncaptured.is_empty()
        || !matches!(plan.apply, Some(None))
        || plan.publish.is_some()
        || plan.conflict.is_some()
    {
        return false;
    }
    let under = |stream: &str| {
        plan.branch_path == stream
            || plan
                .branch_path
                .strip_prefix(stream)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    // only omissions of this very stream; both sides then locate through
    // the same roots, so the owning-entry comparison sees one spelling
    let covering: Vec<PathBuf> = uncaptured
        .iter()
        .filter(|stream| under(stream))
        .filter_map(|stream| roots.locate(stream).path().map(Path::to_path_buf))
        .collect();
    if covering.is_empty() {
        return false;
    }
    let located = roots.locate(&plan.branch_path);
    let Some(path) = located.path() else {
        return false;
    };
    tracked.entry_for(path).is_some_and(|entry| {
        crate::history::checkpoint::omission_covers(&covering, path, &entry.path)
    })
}

// Legacy pointers produce only skip diagnostics, so their owning stream
// remains reportable even when live nested content is ineligible for apply.
///
/// **Declared is not the same as selected, and only a selected path can
/// be deleted.** A path the exclude lists drop is still covered by its
/// entry, so ownership alone says "managed here" about a file the
/// setup deliberately stopped capturing. Reconciliation then reads its
/// absence from the incoming snapshot as a deletion and removes the
/// local copy — narrowing on one machine deleting files on every other
/// one. `exclude` is asked here, against the same incoming set whose
/// snapshot the absence is being read from, so the two agree: a path
/// missing because selection no longer covers it is unmanaged, while a
/// path missing although selection still covers it was deleted, and
/// that deletion is propagated as before.
pub(super) fn eligible(
    roots: &Roots,
    tracked: &TrackedSet,
    exclude: &ExcludeSet,
    branch_path: &str,
) -> bool {
    match roots.locate(branch_path) {
        Located::Tracked { path, variant } => match tracked.entry_for(&path) {
            Some(entry) => {
                entry.variant == variant
                    && !tracked.excluded_by_lists(exclude, &path, Asked::Exactly)
            }
            None => false,
        },
        Located::Config(path) => {
            tracked
                .entry_for(&path)
                .is_some_and(|entry| entry.variant.is_none())
                && !tracked.excluded_by_lists(exclude, &path, Asked::Exactly)
        }
        Located::Marker => false,
        Located::Unmapped => false,
    }
}

/// Files a save can record while a pull is paused on incoming enrollment.
///
/// Status and pull already treat those paths as tracked, but this machine's
/// config is not updated until the pull applies. Saving has to see the same
/// files: otherwise `mise dot save` reports that nothing changed, and
/// `--keep-local` cannot publish a version this machine never recorded.
///
/// The local set stays the authority for declarations, policies, and
/// exclusions. Incoming entries are added only when this machine does not
/// already track the path, and only after a local checkpoint exists.
/// A machine with no history of its own keeps a differing file by saving
/// it on top of the adopted history; capturing it first would create an
/// unrelated root.
pub fn tracking_for_save(store: &Store, tracked: &TrackedSet) -> TrackedSet {
    let Some(repo) = store.repo() else {
        return tracked.clone();
    };
    let Ok(Some(_)) = repo.ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF) else {
        return tracked.clone();
    };
    let Ok(incoming) = incoming_tracking(repo, tracked) else {
        return tracked.clone();
    };
    let incoming_recipients = incoming.manifest.recipients.clone();
    let mut save = tracked.clone();
    for entry in incoming.entries {
        // A parent added earlier in this loop must not hide a nested
        // incoming entry. Only this machine's current set decides coverage.
        if tracked.entry_for(&entry.path).is_some() {
            continue;
        }
        // A path this machine disabled stays out even when the setup enrolls it.
        let target = crate::history::tracked::normalize_target(&entry.path);
        if tracked
            .disabled
            .iter()
            .any(|disabled| target.starts_with(disabled))
        {
            continue;
        }
        save.save_incoming.push(entry.path.clone());
        save.entries.push(entry);
    }
    if save.save_incoming.is_empty() {
        return save;
    }
    save.keep_local_out();
    // An incoming parent's walk would save a disabled descendant under the
    // parent's policy, with or without an incoming entry naming it.
    save.exclude_paths(&tracked.disabled);
    save.save_incoming
        .retain(|path| save.entries.iter().any(|entry| entry.path == *path));
    if save.save_incoming.is_empty() {
        return save;
    }
    // Local config has no recipients until the pull applies the incoming
    // encryption setup. The save still has to encrypt those incoming files.
    if save.manifest.recipients.is_empty()
        && save.save_incoming.iter().any(|path| {
            save.entries
                .iter()
                .any(|entry| entry.path == *path && entry.policy.encrypt)
        })
    {
        save.manifest.recipients = incoming_recipients;
    }
    // Checkpoint creation rebuilds a set that still has local declarations
    // from the saved history, which would drop these incoming entries.
    // The pull that accepts them writes the enrollment.
    save.declarations = None;
    save
}

/// A fresh store gets its explicit inventory from the fetched ordinary branch.
/// Do not create an unrelated local root just to discover incoming files.
pub(super) fn incoming_tracking(
    repo: &crate::history::shadow::HistoryRepo,
    tracked: &TrackedSet,
) -> Result<TrackedSet> {
    use crate::history::manifest::Manifest;
    let heads = super::graph::Heads::read(repo)?;
    let Some(remote) = &heads.remote else {
        return Ok(tracked.clone());
    };
    let remote = Manifest::read(repo, remote)?
        .ok_or_else(|| jdx_err::err!("setup repository has no enrollment metadata"))?;
    let manifest = match (&heads.local, &heads.base) {
        (None, _) => remote,
        (Some(local), Some(base)) => Manifest::merge(
            &Manifest::read(repo, base)?.unwrap_or_default(),
            &Manifest::read(repo, local)?.unwrap_or_default(),
            &remote,
        )?,
        (Some(_), None) => bail!(
            "multiple merge bases require explicit Git reconciliation before applying enrollment"
        ),
    };
    let mut incoming = manifest.tracking()?;
    incoming.required_sources = tracked.required_sources.clone();
    incoming.invalid = tracked.invalid.clone();
    // a path kept local here is never written from the repository, even
    // when another machine shares it
    incoming.local = tracked.local.clone();
    incoming.keep_local_out();
    Ok(incoming)
}

/// Complete-tree changes outside active native files still need adoption:
/// enrollment, inactive variants, and ordinary repository documentation.
pub(super) fn incoming_repository_tree(
    repo: &crate::history::shadow::HistoryRepo,
    tracked: &TrackedSet,
) -> Result<Option<String>> {
    let heads = super::graph::Heads::read(repo)?;
    let (Some(local), Some(remote)) = (&heads.local, &heads.remote) else {
        return Ok(None);
    };
    if heads.base.as_ref() == Some(remote) {
        return Ok(None);
    }
    let (merged, conflicts) = repo.merge_tree(local, remote)?;
    let tree = tracked.manifest.write(repo, &merged)?;
    let roots = Roots::current();
    let exclude = tracked.exclude_set()?;
    if repo.output_tree_of(local)? == tree && conflicts.is_empty() {
        return Ok(None);
    }
    let unresolved: Vec<_> = conflicts
        .into_iter()
        .filter(|path| {
            path != crate::history::manifest::PATH && !eligible(&roots, tracked, &exclude, path)
        })
        .collect();
    if !unresolved.is_empty() {
        bail!(
            "repository application paused: reconcile repository conflicts first: {}",
            unresolved.join(", ")
        );
    }
    Ok(Some(tree))
}

/// A bootstrap finished: the declarations that arrived through sync are
/// applied now, so `status` stops asking for one.
pub fn bootstrap_completed() {
    // the declarations that arrived can be in the file mise ignores
    if super::super::config::ignored_layer().is_some() {
        return;
    }
    let state_dir: &Path = &super::super::local::root();
    let status = match read_status(state_dir) {
        Ok(status) => status,
        Err(err) => {
            warn!("history: could not record that the bootstrap ran: {err:#}");
            return;
        }
    };
    if !status.declarations_changed {
        return;
    }
    // under the sync lock, changing only this: a sync that finished during
    // the bootstrap keeps its conflicts, pending changes, and uploads
    if let Err(err) = update_status(state_dir, STATUS_LOCK_WAIT, |status| {
        status.declarations_changed = false;
    }) {
        debug!("history: could not record that the bootstrap ran: {err}");
    }
}

/// Manual-save entries whose live file differs from the saved version:
/// an incoming change there is held instead of applied.
fn unsaved_paths(
    repo: &crate::history::shadow::HistoryRepo,
    tracked: &TrackedSet,
    shared: &share::ShareReport,
) -> Result<BTreeSet<String>> {
    let Some(checkpoint) = shared.checkpoint.as_deref() else {
        return Ok(BTreeSet::new());
    };
    let walk = tracked.walk()?;
    let mut unsaved = BTreeSet::new();
    for (branch_path, file) in &shared.files {
        let Some((_, policy)) = walk.files.get(&file.local) else {
            continue;
        };
        if policy.autosave {
            continue;
        }
        let live = match super::apply::live_object(repo, &file.local) {
            Ok(live) => live,
            Err(_) => {
                // A changed type or unreadable live file must hold incoming
                // application, not abort fetching.
                unsaved.insert(branch_path.clone());
                continue;
            }
        };
        if !super::apply::same_object(&live, &Some((file.mode.clone(), file.oid.clone()))) {
            debug!(
                "history sync: {} has unsaved edits (checkpoint {})",
                display_path(&file.local),
                checkpoint
            );
            unsaved.insert(branch_path.clone());
        }
    }
    Ok(unsaved)
}

#[cfg(test)]
mod capture_tests {
    use super::*;

    #[test]
    fn publication_checks_live_variant_encryption_even_without_a_new_capture() -> Result<()> {
        use crate::history::tracked::TrackedEntry;
        let temp = tempfile::tempdir()?;
        let store = Store::open_in(temp.path())?;
        let repo = store.repo().unwrap();
        let mut policy = crate::files::FilePolicy::for_mode(crate::files::FileMode::Track);
        policy.encrypt = true;
        let mut entry = TrackedEntry::new(
            Roots::current().home.join("variant-secret"),
            "track",
            policy,
        );
        entry.variant = Some("macos".into());
        let path = entry.tree_path(&entry.path)?;
        assert_eq!(path, "home@macos/variant-secret");
        let tree = repo.write_tree(&[("100644".into(), repo.hash_blob(b"plaintext")?, path)])?;
        // No encrypted manifest was captured yet: the live policy alone must
        // protect the stream when capture was skipped or failed.
        let head = repo.commit_tree(&tree, vec![], "previous plaintext version")?;
        let tracked = TrackedSet {
            entries: vec![entry],
            ..Default::default()
        };
        assert!(audit_publication(repo, &head, &tracked).is_err());
        Ok(())
    }

    #[test]
    fn unsaved_observation_only_conflicts_when_there_is_an_incoming_write() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open_in(temp.path())?;
        let repo = store.repo().ok_or_else(|| jdx_err::err!("git required"))?;
        let path = format!("home/.mise-test-{}", crate::history::store::new_uuid());
        let saved = ("100644".into(), repo.hash_blob(b"saved")?);
        let incoming = ("100644".into(), repo.hash_blob(b"incoming")?);
        let shared = BTreeMap::from([(path.clone(), saved.clone())]);
        let upstream = reconcile::Upstream::default();
        let mut status = SyncStatus::default();
        let mut plans = vec![PathPlan {
            branch_path: path,
            publish: Some(Some(saved)),
            ..Default::default()
        }];
        // The missing live file differs from its saved object, just as an
        // autosave edit still waiting in the debounce queue does. Publishing
        // saved commits must not inspect it when no incoming write is planned.
        apply_resolutions(repo, &mut status, &shared, &upstream, &mut plans)?;
        assert!(plans[0].conflict.is_none());
        assert!(plans[0].publish.is_some());

        // Conversely, exempting autosave entries from the check would lose
        // their pending edits when there really is an incoming write.
        plans[0].apply = Some(Some(incoming));
        apply_resolutions(repo, &mut status, &shared, &upstream, &mut plans)?;
        assert_eq!(
            plans[0].conflict.as_ref().map(|c| c.kind),
            Some(reconcile::ConflictKind::UnsavedEdits)
        );
        Ok(())
    }

    #[test]
    fn a_directory_in_the_way_is_not_reported_as_a_type_change() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open_in(temp.path())?;
        let repo = store.repo().ok_or_else(|| jdx_err::err!("git required"))?;
        let roots = Roots::current();
        // The live side is a directory: nothing changed type on either side
        // of the repository, so neither resolution applies until it is gone.
        let live = tempfile::Builder::new()
            .prefix(".mise-unusable-test-")
            .tempdir_in(&roots.home)?;
        let branch_path = roots
            .branch_path(live.path(), None)
            .ok_or_else(|| jdx_err::err!("path is not under a root"))?;
        let saved = ("100644".into(), repo.hash_blob(b"saved")?);
        let incoming = ("100644".into(), repo.hash_blob(b"incoming")?);
        let shared = BTreeMap::from([(branch_path.clone(), saved.clone())]);
        let upstream = reconcile::Upstream::default();
        let mut status = SyncStatus::default();
        let mut plans = vec![PathPlan {
            branch_path,
            apply: Some(Some(incoming)),
            ..Default::default()
        }];
        apply_resolutions(repo, &mut status, &shared, &upstream, &mut plans)?;
        assert_eq!(
            plans[0].conflict.as_ref().map(|c| c.kind),
            Some(reconcile::ConflictKind::UnusableLive)
        );
        Ok(())
    }

    #[test]
    fn sync_capture_does_not_observe_an_active_write_operation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open_in(temp.path())?;
        let repo = store.repo().ok_or_else(|| jdx_err::err!("git required"))?;
        let roots = Roots::current();
        let live = tempfile::Builder::new()
            .prefix(".mise-lock-test-")
            .tempdir_in(&roots.home)?;
        let path = live.path().join("config");
        std::fs::write(&path, "explicitly enrolled")?;
        let tracked = crate::history::manifest::Manifest {
            enrollment: vec![crate::history::manifest::Enrollment {
                path: roots.branch_path(&path, None).unwrap(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![],
                exclude: None,
                include: None,
                merge: None,
            }],
            ..Default::default()
        }
        .tracking()?;
        let operation = crate::history::scope::take_operation_lock(&store, &tracked)?;
        capture_now(&store, &tracked);
        assert_eq!(
            repo.ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF)?,
            None
        );
        drop(operation);
        capture_now(&store, &tracked);
        assert!(
            repo.ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF)?
                .is_some()
        );
        Ok(())
    }
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    fn conflict(path: &str) -> Conflict {
        Conflict {
            branch_path: path.into(),
            kind: reconcile::ConflictKind::SameHunk,
            local: None,
            remote: None,
            base: None,
        }
    }

    #[test]
    fn one_notification_per_pause_and_another_after_recovery() {
        let mut status = SyncStatus {
            conflicts: vec![conflict("tracked/home/.zshrc")],
            ..Default::default()
        };
        let mut calls = 0;
        notify_conflicts_with(&mut status, true, |title, body| {
            assert!(title.contains("dotfile sync paused"));
            assert!(body.contains(".zshrc"));
            calls += 1;
        });
        status.conflicts.push(conflict("tracked/home/.gitconfig"));
        notify_conflicts_with(&mut status, true, |_, _| calls += 1);
        status.conflicts.remove(0);
        notify_conflicts_with(&mut status, true, |_, _| calls += 1);
        assert_eq!(calls, 1);
        status.conflicts.clear();
        notify_conflicts_with(&mut status, true, |_, _| calls += 1);
        assert!(!status.conflict_pause_observed);
        status.conflicts.push(conflict("tracked/home/.gitconfig"));
        notify_conflicts_with(&mut status, true, |_, _| calls += 1);
        assert_eq!(calls, 2);
    }

    #[test]
    fn notification_keeps_the_action_visible_for_long_or_unusual_paths() {
        let mut status = SyncStatus {
            conflicts: vec![
                conflict(&format!("tracked/home/\n{}", "x".repeat(200))),
                conflict("tracked/home/.gitconfig"),
            ],
            ..Default::default()
        };
        notify_conflicts_with(&mut status, true, |_, body| {
            assert!(body.contains("… and 1 other file"));
            assert!(body.contains("Local saves still work."));
            assert!(body.ends_with("mise dot status"));
            assert_eq!(body.lines().count(), 3);
            assert!(body.chars().count() < 250);
        });
    }

    #[test]
    fn explicit_opt_out_is_preserved() {
        let mut status = SyncStatus {
            conflicts: vec![conflict("tracked/home/.zshrc")],
            ..Default::default()
        };
        notify_conflicts_with(&mut status, false, |_, _| panic!("notifications disabled"));
        assert!(status.conflict_pause_observed);
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    fn conflict() -> Conflict {
        Conflict {
            branch_path: "tracked/home/.zshrc".to_string(),
            kind: reconcile::ConflictKind::SameHunk,
            local: None,
            remote: None,
            base: None,
        }
    }

    #[test]
    fn a_refused_publication_and_a_failed_sync_are_recorded_apart() {
        let refuse = |status: &mut SyncStatus, text: &str| {
            let err = jdx_err::Report::new(publish::Refused(text.to_string()));
            status.note_refusal(&err);
            status.record_failure(&err);
        };
        let unreachable = jdx_err::err!("origin unavailable");
        let mut status = SyncStatus::default();
        status.note_refusal(&unreachable);
        status.record_failure(&unreachable);
        assert_eq!(status.publish_refusal, None);
        assert_eq!(status.consecutive_failures, 1);

        // the earlier failures do not count towards the refusal
        refuse(&mut status, "a secret");
        let refusal = status.publish_refusal.clone().unwrap();
        assert_eq!(refusal.error, "cannot publish: a secret");
        assert_eq!(refusal.attempts, 1);
        assert_eq!(status.last_error, None);
        assert_eq!(status.failing_since, None);
        assert_eq!(status.consecutive_failures, 0);

        // nor does a sync that fails otherwise, or works, touch it
        status.record_failure(&unreachable);
        assert_eq!(status.last_error.as_deref(), Some("origin unavailable"));
        assert_eq!(status.consecutive_failures, 1);
        assert_eq!(status.publish_refusal.as_ref(), Some(&refusal));
        status.record_success();
        assert_eq!(status.last_error, None);
        assert_eq!(status.publish_refusal.as_ref(), Some(&refusal));

        refuse(&mut status, "another secret");
        let next = status.publish_refusal.unwrap();
        assert_eq!(next.error, "cannot publish: another secret");
        assert_eq!((next.since, next.attempts), (refusal.since, 2));
    }

    #[test]
    fn omitted_failure_fields_default_to_no_failures() {
        let status: SyncStatus = serde_json::from_str("{}").unwrap();
        assert_eq!(status.failing_since, None);
        assert_eq!(status.consecutive_failures, 0);
        let text = serde_json::to_string(&status).unwrap();
        assert!(!text.contains("consecutive_failures"));
    }

    #[test]
    fn an_update_changes_only_its_field_in_the_current_record() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let mut status = SyncStatus {
            declarations_changed: true,
            last_error: Some("unreachable".to_string()),
            ..Default::default()
        };
        write_status(state_dir, &status).unwrap();
        // a sync finishes meanwhile and records a conflict: the update reads
        // that record, not the one it started from
        status.conflicts.push(conflict());
        write_status(state_dir, &status).unwrap();
        update_status(state_dir, Duration::ZERO, |status| {
            status.declarations_changed = false;
        })
        .unwrap();
        let current = read_status(state_dir).unwrap();
        assert!(!current.declarations_changed);
        assert_eq!(current.conflicts.len(), 1);
        assert_eq!(current.last_error.as_deref(), Some("unreachable"));
    }

    #[test]
    fn an_update_gives_way_to_a_running_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        std::fs::create_dir_all(hstore::store_dir_in(state_dir)).unwrap();
        let held = lock_in(state_dir).unwrap();
        let err = update_status(state_dir, Duration::ZERO, |status| {
            status.declarations_changed = false;
        })
        .unwrap_err();
        assert!(err.to_string().contains("another setup sync or pull"));
        drop(held);
        update_status(state_dir, Duration::ZERO, |status| {
            status.declarations_changed = false;
        })
        .unwrap();
    }
}

#[cfg(test)]
mod nested_repository_tests {
    use super::*;
    use crate::files::{FileMode, FilePolicy};
    use crate::history::tracked::{TrackedEntry, normalize};

    #[test]
    fn a_peer_skipped_directory_is_not_deleted_here() {
        let temp = tempfile::tempdir().unwrap();
        let home = normalize(temp.path());
        let roots = Roots {
            home: home.clone(),
            config_dir: home.join(".config/mise"),
        };
        let policy = FilePolicy::for_mode(FileMode::Track);
        let mut tracked = TrackedSet::default();
        tracked.push(TrackedEntry::new(home.join("project"), "track", policy));
        tracked.push(TrackedEntry::new(
            home.join("project/target/config"),
            "track",
            policy,
        ));
        let uncaptured = vec!["home/project/target".to_string()];
        let plan = |path: &str, apply: Option<Option<Object>>| PathPlan {
            branch_path: path.into(),
            apply,
            ..Default::default()
        };
        // a deletion under the peer's skipped cache is left alone
        let deletion = plan("home/project/target/build.o", Some(None));
        assert!(uncaptured_deletion(
            &roots,
            &tracked,
            &uncaptured,
            &deletion
        ));
        // outside it, or under a separately tracked entry inside it, a
        // deletion is still a deletion
        for path in [
            "home/project/other.toml",
            "home/project/target/config/a.toml",
        ] {
            let deletion = plan(path, Some(None));
            assert!(!uncaptured_deletion(
                &roots,
                &tracked,
                &uncaptured,
                &deletion
            ));
        }
        // an incoming write is never held back
        let write = plan(
            "home/project/target/build.o",
            Some(Some(("100644".into(), "0".repeat(40)))),
        );
        assert!(!uncaptured_deletion(&roots, &tracked, &uncaptured, &write));
        // a skip in one variant says nothing about another's stream, either
        // way round
        let deletion = plan("home@linux/project/target/build.o", Some(None));
        assert!(!uncaptured_deletion(
            &roots,
            &tracked,
            &uncaptured,
            &deletion
        ));
        let variant_skip = vec!["home@macos/project/target".to_string()];
        let deletion = plan("home/project/target/build.o", Some(None));
        assert!(!uncaptured_deletion(
            &roots,
            &tracked,
            &variant_skip,
            &deletion
        ));
        let deletion = plan("home@macos/project/target/build.o", Some(None));
        assert!(uncaptured_deletion(
            &roots,
            &tracked,
            &variant_skip,
            &deletion
        ));
        // a sibling whose name only starts the same is not under the skip
        let deletion = plan("home/project/target2/build.o", Some(None));
        assert!(!uncaptured_deletion(
            &roots,
            &tracked,
            &uncaptured,
            &deletion
        ));
    }

    #[test]
    fn incoming_files_leave_live_nested_repositories_alone() {
        let temp = tempfile::tempdir().unwrap();
        let home = normalize(temp.path());
        let roots = Roots {
            home: home.clone(),
            config_dir: home.join(".config/mise"),
        };
        for (parent, prefix) in [
            (home.join("plugins"), "home/plugins"),
            (roots.config_dir.join("plugins"), "config/plugins"),
        ] {
            let nested = parent.join("checkout");
            std::fs::create_dir_all(nested.join(".git")).unwrap();
            std::fs::write(nested.join("local.txt"), "local").unwrap();
            let policy = FilePolicy::for_mode(FileMode::Track);
            let mut tracked = TrackedSet::default();
            tracked.push(TrackedEntry::new(parent, "track", policy));
            let exclude = tracked.exclude_set().unwrap();
            for suffix in ["checkout", "checkout/local.txt", "checkout/incoming.txt"] {
                let path = format!("{prefix}/{suffix}");
                assert!(!eligible(&roots, &tracked, &exclude, &path), "{path}");
            }
            assert!(eligible(
                &roots,
                &tracked,
                &exclude,
                &format!("{prefix}/ordinary.txt")
            ));
            tracked.push(TrackedEntry::new(nested, "track", policy));
            assert!(eligible(
                &roots,
                &tracked,
                &exclude,
                &format!("{prefix}/checkout/incoming.txt")
            ));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::files::{FileMode, FilePolicy};
    use crate::history::tracked::TrackedEntry;

    /// Declared is not selected. A path the exclude lists drop is not
    /// managed here, so its absence from an incoming snapshot is the
    /// setup having stopped capturing it — never a deletion to replay.
    #[test]
    fn an_excluded_path_is_not_eligible_for_deletion() {
        let roots = Roots {
            home: "/home/u".into(),
            config_dir: "/config/mise".into(),
        };
        let policy = FilePolicy::for_mode(FileMode::Track);
        let mut entry = TrackedEntry::new("/home/u/.sample".into(), "track", policy);
        entry.exclude = Some(vec!["leave".into()]);
        let tracked = TrackedSet {
            entries: vec![entry],
            exclude: vec!["*.log".into()],
            ..Default::default()
        };
        let exclude = tracked.exclude_set().unwrap();
        assert!(eligible(&roots, &tracked, &exclude, "home/.sample/keep"));
        assert!(!eligible(&roots, &tracked, &exclude, "home/.sample/leave"));
        // the global list answers the same question
        assert!(!eligible(
            &roots,
            &tracked,
            &exclude,
            "home/.sample/app.log"
        ));
        // and a path no entry covers is still not eligible
        assert!(!eligible(&roots, &tracked, &exclude, "home/.elsewhere"));
    }

    /// Synchronization asks the strict question, the same one retention
    /// asks. A local copy whose kind cannot be read — it is gone, or it
    /// sits under a directory this machine cannot search — is not
    /// managed here unless the lists actually select it. Answered
    /// permissively, a name-only `include` pattern prunes nothing, the
    /// path looks managed, and a narrowing made on another machine
    /// deletes it here.
    #[test]
    fn a_path_with_no_readable_kind_is_not_eligible_for_deletion() {
        let roots = Roots {
            home: "/home/u".into(),
            config_dir: "/config/mise".into(),
        };
        let policy = FilePolicy::for_mode(FileMode::Track);
        let mut entry = TrackedEntry::new("/home/u/.sample".into(), "track", policy);
        entry.include = Some(vec!["keep".into()]);
        let tracked = TrackedSet {
            entries: vec![entry],
            ..Default::default()
        };
        let exclude = tracked.exclude_set().unwrap();
        // nothing of this test exists on disk, so every path below has
        // no kind to read
        assert!(eligible(&roots, &tracked, &exclude, "home/.sample/keep"));
        assert!(!eligible(
            &roots,
            &tracked,
            &exclude,
            "home/.sample/nested/leave"
        ));
    }
}
