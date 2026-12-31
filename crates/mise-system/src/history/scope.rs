//! The operation a mutating command records into.
//!
//! An [`OperationScope`] is opened at the start of a mutating command and
//! finished at its end. It owns the operation lock for its whole lifetime,
//! writes the recovery marker and the pending outcome record before any
//! mutation, takes the protective `*-before` checkpoint, and captures the
//! outcome at the end. A bootstrap that records no file history does all of
//! that only when it first journals a write, and runs unjournaled instead of
//! failing when another process holds the lock. It is process-global so the apply code deep inside
//! `system::*` can append journal entries through [`record`] without every
//! signature threading a writer, and it exports [`ENV_VAR`] so child `mise`
//! processes spawned by hooks attach to the parent's operation instead of
//! opening their own.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use jdx_err::{Result, bail};

use super::checkpoint::{Draft, Outcome, Store};
use super::journal::JournalEntry;
use super::store::{
    self, Changes, Checkpoint, DescriptionSource, Operation, OperationKind, OperationMarker,
    OperationStatus, Pending, Summary, TreeInfo, Trigger,
};
use super::tracked::TrackedSet;
use mise_settings::Settings;
use mise_util::dirs;
use mise_util::env;
use mise_util::lock_file::LockFile;

/// Set in the environment while an operation is open; a child mise that
/// sees it records nothing of its own.
pub const ENV_VAR: &str = "__MISE_HISTORY_OPERATION";

struct Writer {
    store: Store,
    tracked: TrackedSet,
    /// Held from the marker on: see [`store::own_operation_in`]. Declared
    /// before the lock so that it is let go first: an operation that still
    /// says it runs after it released the lock could pass for the next one
    /// to take it.
    _owner: Option<store::OperationOwner>,
    /// Held for the operation's lifetime.
    _lock: fslock::LockFile,
    before: Option<(u64, String)>,
    /// Branch observed under the operation lock, before our own boundary.
    starting_head: Option<String>,
    pending: Pending,
    /// Paths the outcome capture reads live and promotes (the affected
    /// paths of a rollback, undo, or apply).
    promote: Vec<PathBuf>,
}

type Shared = Arc<Mutex<Writer>>;

/// What a bootstrap that records no file history needs to open its journal.
/// Its journal protects only the files the run is about to rewrite, so the
/// operation lock, marker, and state directory wait for the first of them.
struct LazyStart {
    kind: OperationKind,
    command: String,
    tracked: TrackedSet,
}

enum Current {
    /// `None` once the run gave up on a journal (the lock was busy).
    Lazy(Option<Arc<LazyStart>>),
    Started(Shared),
}

static CURRENT: Mutex<Option<Current>> = Mutex::new(None);
/// Serializes opening a lazy journal, so `CURRENT` is never held across it.
static STARTING: Mutex<()> = Mutex::new(());
static INITIALIZING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Appends an entry to the open operation's journal, if any, and persists
/// it. Returns the entry's index, or an error when it could not be written
/// to disk (the caller decides whether to proceed).
pub(crate) fn record(entry: JournalEntry) -> Result<Option<u32>> {
    Ok(record_all(vec![entry])?.map(|seqs| seqs.start))
}

/// [`record`] for several entries, persisted with one write. Persisting the
/// pending record rewrites all of it and syncs it, so an entry per write
/// costs the square of the journal's length. Returns the indices the entries
/// were given, or nothing when no operation is open.
pub(crate) fn record_all(entries: Vec<JournalEntry>) -> Result<Option<std::ops::Range<u32>>> {
    match started() {
        Some(shared) => lock_unpoisoned(&shared).record_all(entries).map(Some),
        None => Ok(None),
    }
}

/// The open operation whose journal is writable.
fn started() -> Option<Shared> {
    match &*lock_unpoisoned(&CURRENT) {
        Some(Current::Started(shared)) => Some(shared.clone()),
        _ => None,
    }
}

/// Whether an operation with a journal is open in this process.
pub fn is_active() -> bool {
    started().is_some()
}

/// Opens the journal of a bootstrap that records no file history, which is
/// deferred until something is about to be rewritten. Returns whether
/// changes are journaled. Another process holding the operation lock does
/// not fail such a run (parallel jobs sharing a state dir): it proceeds
/// without a journal, as bootstrap already does when it cannot save a
/// recovery copy.
pub(crate) fn ensure_started() -> Result<bool> {
    // the open does filesystem work: keep it from stalling an async worker
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| open_lazy(std::time::Duration::ZERO))
        }
        _ => open_lazy(std::time::Duration::ZERO),
    }
}

/// Opens the journal of a lazy scope that has none yet. `CURRENT` is only
/// held to read and to publish the result, never while the journal opens or
/// waits for the lock.
fn open_lazy(wait: std::time::Duration) -> Result<bool> {
    let _serial = lock_unpoisoned(&STARTING);
    let start = match &*lock_unpoisoned(&CURRENT) {
        Some(Current::Started(_)) => return Ok(true),
        Some(Current::Lazy(Some(start))) => Arc::clone(start),
        _ => return Ok(false),
    };
    let shared = start_lazy(&start, wait)?;
    let mut current = lock_unpoisoned(&CURRENT);
    // the scope may have ended while the journal opened
    // ... or ended and a later scope started: that one is not ours to touch
    let ours = matches!(
        &*current,
        Some(Current::Lazy(Some(now))) if Arc::ptr_eq(now, &start)
    );
    if !ours {
        drop(current);
        if let Some(shared) = shared {
            // nobody owns the journal that just opened: close it out
            env::remove_var(ENV_VAR);
            if let Err(err) = lock_unpoisoned(&shared).abandon() {
                warn!("history: could not mark the operation failed: {err:#}");
            }
        }
        return Ok(false);
    }
    match shared {
        Some(shared) => {
            *current = Some(Current::Started(shared));
            Ok(true)
        }
        None => {
            *current = Some(Current::Lazy(None));
            Ok(false)
        }
    }
}

fn start_lazy(start: &LazyStart, wait: std::time::Duration) -> Result<Option<Shared>> {
    match Writer::begin(
        &super::local::root(),
        start.kind,
        &start.command,
        start.tracked.clone(),
        wait,
        false,
    ) {
        Ok(writer) => {
            let uuid = writer.pending.checkpoint.uuid.clone();
            debug!("history: recording operation {uuid}");
            env::set_var(ENV_VAR, uuid);
            Ok(Some(Arc::new(Mutex::new(writer))))
        }
        // only a first write may go on unjournaled; a run that must record
        // its outcome waited for the lock and reports why it could not take it
        Err(err) if wait.is_zero() && err.downcast_ref::<OperationLockBusy>().is_some() => {
            warn!("history: {err}; continuing without recovery data for this run");
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// History-driven writes require recoverable preimages. Ordinary bootstrap
/// retains its existing ability to deploy large files and special targets.
pub(crate) fn requires_recovery_preimage() -> bool {
    started().is_some_and(|writer| lock_unpoisoned(&writer).kind() != OperationKind::Bootstrap)
}

/// RAII handle for the operation a command records into. Inactive scopes
/// (dry runs, recording disabled, nested commands) are no-ops so callers
/// never branch on them.
#[must_use = "finish the scope so the operation is recorded"]
pub struct OperationScope {
    /// The journal this scope opened itself.
    shared: Option<Shared>,
    /// Opened on demand: the journal, if any, is in [`CURRENT`].
    lazy: bool,
}

impl OperationScope {
    /// Opens an operation for `command` unless nothing should be recorded.
    /// Fails when another history operation holds the operation lock.
    pub async fn begin(command: &str, dry_run: bool) -> Result<Self> {
        Self::begin_kind(OperationKind::Bootstrap, command, dry_run).await
    }

    pub async fn begin_kind(kind: OperationKind, command: &str, dry_run: bool) -> Result<Self> {
        Self::begin_with_wait(kind, command, dry_run, operation_lock_wait(), false).await
    }

    /// The watcher retries contention later rather than delaying its event loop.
    pub(crate) async fn begin_automatic_apply() -> Result<Self> {
        Self::begin_with_wait(
            OperationKind::Apply,
            "dotfiles pull",
            false,
            std::time::Duration::ZERO,
            false,
        )
        .await
    }

    /// Holds the operation lock across a history replacement. The incoming
    /// application is planned as a fresh adoption, so no local checkpoint may
    /// be created before the old branch is detached.
    pub(crate) async fn begin_replacement_apply() -> Result<Self> {
        Self::begin_with_wait(
            OperationKind::Apply,
            "bootstrap --adopt --replace-history",
            false,
            operation_lock_wait(),
            true,
        )
        .await
    }

    async fn begin_with_wait(
        kind: OperationKind,
        command: &str,
        dry_run: bool,
        wait: std::time::Duration,
        fresh_adoption: bool,
    ) -> Result<Self> {
        if dry_run {
            return Ok(Self::inactive());
        }
        // a capture is asked for by name, so one that cannot read the tracking
        // configuration goes on to say why
        let records = match kind {
            OperationKind::Bootstrap => super::config::can_record(),
            OperationKind::Capture => Settings::get().history.enabled,
            _ => true,
        };
        if !records {
            debug!("history: this run is not recorded");
            return Ok(Self::inactive());
        }
        let _initializing = INITIALIZING.lock().await;
        if std::env::var_os(ENV_VAR).is_some() {
            debug!("history: attached to the parent mise operation");
            return Ok(Self::inactive());
        }
        if lock_unpoisoned(&CURRENT).is_some() {
            debug!("history: an operation is already open");
            return Ok(Self::inactive());
        }
        let tracked = TrackedSet::effective().await?;
        let command = command.to_owned();
        if kind == OperationKind::Bootstrap && !would_record_blocking(&tracked, kind).await? {
            debug!("history: nothing to record; journaling waits for the first write");
            // child mise processes (hooks) still attach to this run, as they
            // do for a run that journals from the start
            env::set_var(ENV_VAR, store::new_uuid());
            *lock_unpoisoned(&CURRENT) = Some(Current::Lazy(Some(Arc::new(LazyStart {
                kind,
                command,
                tracked,
            }))));
            return Ok(Self {
                shared: None,
                lazy: true,
            });
        }
        let writer = tokio::task::spawn_blocking(move || {
            Writer::begin(
                &super::local::root(),
                kind,
                &command,
                tracked,
                wait,
                fresh_adoption,
            )
        })
        .await??;
        let uuid = writer.pending.checkpoint.uuid.clone();
        debug!("history: recording operation {uuid}");
        let shared = Arc::new(Mutex::new(writer));
        *lock_unpoisoned(&CURRENT) = Some(Current::Started(shared.clone()));
        env::set_var(ENV_VAR, uuid);
        Ok(Self {
            shared: Some(shared),
            lazy: false,
        })
    }

    fn inactive() -> Self {
        Self {
            shared: None,
            lazy: false,
        }
    }

    /// The journal this scope writes to, once it exists.
    fn writer(&self) -> Option<Shared> {
        match &self.shared {
            Some(shared) => Some(shared.clone()),
            None if self.lazy => started(),
            None => None,
        }
    }

    /// Reloads the tracked set so the outcome capture covers what the
    /// operation declared or removed (a new track entry, a new destination).
    pub async fn refresh_tracked(&self) {
        if self.shared.is_none() && !self.lazy {
            return;
        }
        let tracked = match crate::host::reload_config().await {
            Ok(config) => TrackedSet::from_config(&config),
            Err(err) => Err(err),
        };
        match tracked {
            Ok(tracked) => {
                if self.lazy {
                    self.start_if_recording(&tracked).await;
                }
                if let Some(shared) = self.writer() {
                    let mut writer = lock_unpoisoned(&shared);
                    writer.tracked = tracked;
                }
            }
            Err(err) => warn!("history: keeping the tracked set from before the run: {err:#}"),
        }
    }

    /// A run that started with nothing to record may have declared tracking
    /// (a pulled configuration, say). Its outcome is then recorded, which
    /// needs the journal and the operation lock after all.
    async fn start_if_recording(&self, tracked: &TrackedSet) {
        let kind = OperationKind::Bootstrap;
        match would_record_blocking(tracked, kind).await {
            Ok(false) => return,
            Ok(true) => {}
            Err(err) => {
                warn!("history: could not tell whether this run is recorded: {err:#}");
                return;
            }
        }
        let wait = operation_lock_wait();
        let started = tokio::task::spawn_blocking(move || open_lazy(wait)).await;
        match started {
            Ok(Ok(true)) => {}
            // an earlier write already ran without a journal; no second try
            Ok(Ok(false)) => {
                warn!("history: this run's outcome is not recorded: it ran without a journal")
            }
            Ok(Err(err)) => warn!("history: this run's outcome is not recorded: {err:#}"),
            Err(err) => warn!("history: this run's outcome is not recorded: {err}"),
        }
    }

    /// Runs `f` inside an operation for `command`, a single-part command,
    /// and finishes it with the outcome.
    pub async fn wrap<T, F>(command: &str, dry_run: bool, f: F) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        let scope = Self::begin(command, dry_run).await?;
        let result = f.await;
        scope.refresh_tracked().await;
        let summary = Summary { message: None };
        scope.finish(
            result.as_ref().err().map(|err| format!("{err:#}")),
            Some(summary),
        );
        result
    }

    /// Changes the pending outcome record (its `to`, `undoes`, `affected`,
    /// message) before it is written.
    pub(crate) fn with_operation(&self, f: impl FnOnce(&mut Operation)) {
        if let Some(shared) = self.writer() {
            let mut writer = lock_unpoisoned(&shared);
            f(writer.operation_mut());
            if let Err(err) = writer.write_pending() {
                warn!("history: could not persist the operation record: {err:#}");
            }
        }
    }

    /// External commands cannot journal individual writes. Capture all tracked
    /// entries live (including manual-save files) and keep the label on the
    /// pending record so crash recovery can identify the operation too.
    pub fn prepare_capture(&self, label: Option<&str>) {
        if let Some(shared) = self.writer() {
            let mut writer = lock_unpoisoned(&shared);
            writer.promote = writer
                .tracked
                .entries
                .iter()
                .map(|entry| entry.path.clone())
                .collect();
            writer.pending.checkpoint.labels = label.into_iter().map(str::to_owned).collect();
            writer.operation_mut().message = label.map(str::to_owned);
            if let Err(err) = writer.write_pending() {
                warn!("history: could not persist the capture label: {err:#}");
            }
        }
    }

    /// The id of the operation this scope records, which [`ENV_VAR`] names
    /// to child processes. `None` for a scope that records nothing itself.
    pub fn operation_id(&self) -> Option<String> {
        self.writer()
            .map(|shared| lock_unpoisoned(&shared).pending.checkpoint.uuid.clone())
    }

    /// The protective checkpoint this operation took, if any.
    pub fn before(&self) -> Option<(u64, String)> {
        self.writer()
            .and_then(|shared| lock_unpoisoned(&shared).before.clone())
    }

    /// The id reserved for this operation's outcome checkpoint.
    pub(crate) fn outcome_id(&self) -> Option<u64> {
        self.writer()
            .map(|shared| lock_unpoisoned(&shared).pending.id)
    }

    /// Whether local history is still at `expected`, the head the caller
    /// planned against, as this operation began.
    pub(crate) fn starting_head_is(&self, expected: Option<&str>) -> Result<bool> {
        let Some(shared) = self.writer() else {
            jdx_err::bail!("incoming application requires an active recovery operation");
        };
        let writer = lock_unpoisoned(&shared);
        Ok(writer.starting_head.as_deref() == expected)
    }

    /// Takes the protective checkpoint again for a plan made inside this
    /// operation, which [`Self::starting_head_is`] then judges like the first
    /// one: against the head found before the checkpoint.
    ///
    /// Fails when the checkpoint could not be taken. The earlier one may hold
    /// older versions of the files the new plan replaces, and `undo` would
    /// bring those back.
    pub(crate) fn protect_again(&self) -> Result<()> {
        if let Some(shared) = self.writer() {
            let mut writer = lock_unpoisoned(&shared);
            writer.starting_head = writer
                .store
                .repo()
                .map(|repo| repo.ref_oid(super::shadow::HistoryRepo::HISTORY_REF))
                .transpose()?
                .flatten();
        }
        if !self.recapture_before(&[])? {
            bail!(
                "could not save the files here before writing incoming changes; nothing was applied. Fix the problem reported above, then run `mise dot pull` again"
            );
        }
        Ok(())
    }

    /// Retakes the protective checkpoint, replacing the earlier one, when
    /// files changed between it and the verified plan. Returns whether it was
    /// taken: a failure is warned about and keeps the earlier one.
    pub(crate) fn recapture_before(&self, paths: &[PathBuf]) -> Result<bool> {
        let Some(shared) = self.writer() else {
            return Ok(false);
        };
        let mut writer = lock_unpoisoned(&shared);
        // held across the reservation, the capture, and the removal: the
        // capture writes the index and a checkpoint ref, which a concurrent
        // `mise dot save` must not interleave with
        let _store_lock = writer.store.lock()?;
        let previous = writer.before.take();
        let id = writer.store.reserve_id()?;
        writer.capture_before(id, paths);
        let taken = writer.before.is_some();
        match (taken, previous) {
            // Keep the earlier boundary as ordinary history.
            (true, Some(_)) => {}
            // it did not: keep the earlier protective checkpoint, which is
            // still what the pending record points at
            (false, Some(previous)) => {
                writer.operation_mut().before = Some(previous.1.clone());
                writer.before = Some(previous);
            }
            (_, None) => {}
        }
        Ok(taken)
    }

    /// Marks paths the outcome capture reads live and promotes.
    pub(crate) fn promote(&self, paths: &[PathBuf]) {
        if let Some(shared) = self.writer() {
            lock_unpoisoned(&shared)
                .promote
                .extend(paths.iter().cloned());
        }
    }

    /// Captures the outcome and marks the operation completed, or failed
    /// when `error` is set.
    pub fn finish(self, error: Option<String>, summary: Option<Summary>) {
        self.finish_with_writes(error, summary, true);
    }

    /// [`Self::finish`], saying whether the outcome was recorded. A failure
    /// to record it is warned about, never returned.
    pub(crate) fn finish_recorded(self, error: Option<String>, summary: Option<Summary>) -> bool {
        self.finish_with_writes(error, summary, true)
    }

    /// The failed batch could not be safely recovered. Keep its journal until
    /// recovery succeeds; an ordinary failed command does not imply this.
    pub(crate) fn finish_incomplete(self, error: Option<String>, summary: Option<Summary>) {
        self.finish_with_writes(error, summary, false);
    }

    fn finish_with_writes(
        mut self,
        error: Option<String>,
        summary: Option<Summary>,
        writes_finished: bool,
    ) -> bool {
        let Some(shared) = self.close() else {
            return false;
        };
        if let Err(err) = lock_unpoisoned(&shared).finish(error, summary, writes_finished) {
            warn!("history: could not finish the operation record: {err:#}");
            return false;
        }
        true
    }

    /// Ends this scope's hold on the process-wide operation, returning the
    /// journal it wrote, if it ever opened one.
    fn close(&mut self) -> Option<Shared> {
        if let Some(shared) = self.shared.take() {
            self.lazy = false;
            Self::clear_current();
            return Some(shared);
        }
        if !self.lazy {
            return None;
        }
        self.lazy = false;
        // read and clear in one step, so a journal published meanwhile is
        // either returned here or sees the cleared state and closes itself
        let current = lock_unpoisoned(&CURRENT).take();
        env::remove_var(ENV_VAR);
        match current {
            Some(Current::Started(shared)) => Some(shared),
            _ => None,
        }
    }

    fn clear_current() {
        *lock_unpoisoned(&CURRENT) = None;
        env::remove_var(ENV_VAR);
    }
}

impl Drop for OperationScope {
    fn drop(&mut self) {
        let Some(shared) = self.close() else {
            return;
        };
        if std::thread::panicking() {
            return;
        }
        if let Err(err) = lock_unpoisoned(&shared).abandon() {
            warn!("history: could not mark the operation failed: {err:#}");
        }
    }
}

impl Writer {
    fn begin(
        state_dir: &Path,
        kind: OperationKind,
        command: &str,
        tracked: TrackedSet,
        wait: std::time::Duration,
        fresh_adoption: bool,
    ) -> Result<Self> {
        let store = Store::open_in(state_dir)?;
        let lock = take_operation_lock_with_wait(&store, &tracked, wait)?;
        let argv: Vec<String> = env::ARGS.read().unwrap().iter().skip(1).cloned().collect();
        // What the user typed is the better label; the caller's name is the
        // fallback for in-process callers with no argv (tests).
        let command = if argv.is_empty() {
            command.to_string()
        } else {
            shell_words::join(&argv)
        };
        let uuid = store::new_uuid();
        let _store_lock = store.lock()?;
        let starting_head = if fresh_adoption {
            None
        } else {
            store
                .repo()
                .map(|repo| repo.ref_oid(super::shadow::HistoryRepo::HISTORY_REF))
                .transpose()?
                .flatten()
        };
        let before_id = store.reserve_id()?;
        let outcome_id = store.reserve_id()?;
        store::write_marker_in(
            state_dir,
            &OperationMarker {
                uuid: uuid.clone(),
                kind,
                started_at: store::now_rfc3339(),
                command: command.clone(),
            },
        )?;
        // Without it the operation still runs, and a watcher it stops waits
        // for it.
        let owner = store::own_operation_in(state_dir, &uuid)
            .inspect_err(|err| debug!("history: could not say which operation is running: {err:#}"))
            .ok();
        let operation = Operation {
            id: uuid.clone(),
            kind,
            status: OperationStatus::Pending,
            command,
            argv,
            cwd: dirs::CWD.clone().unwrap_or_default(),
            user: std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .ok(),
            finished_at: None,
            error: None,
            before: None,
            to: None,
            undoes: None,
            applied: None,
            affected: vec![],
            sources: vec![],
            directories: vec![],
            directory_modes: Default::default(),
            message: None,
            journal: vec![],
        };
        let pending = Pending {
            id: outcome_id,
            recovery: store::RecoveryState::Pending,
            checkpoint: Checkpoint {
                schema_version: store::SCHEMA_VERSION,
                uuid,
                machine: store.machine().clone(),
                created_at: store::now_rfc3339(),
                mise_version: mise_util::deprecation::VERSION_PLAIN.clone(),
                trigger: outcome_trigger(kind),
                description: String::new(),
                description_source: DescriptionSource::Computed,
                summary: String::new(),
                task: None,
                labels: vec![],
                tree: TreeInfo {
                    snapshot: None,
                    available: store.unavailable().is_none(),
                    reason: store.unavailable().map(str::to_string),
                    roots: vec![],
                    coverage: Default::default(),
                    modes: Default::default(),
                },
                changes: Changes::default(),
                operation: Some(operation),
            },
        };
        // the pending record exists before anything is mutated
        store::write_pending_in(state_dir, &pending)?;
        let mut writer = Self {
            store,
            tracked,
            _owner: owner,
            _lock: lock,
            before: None,
            starting_head,
            pending,
            promote: vec![],
        };
        // A fresh pull adopts origin's existing ancestry after its journaled
        // writes. An empty before commit here would create an unrelated root.
        if (kind != OperationKind::Apply || writer.starting_head.is_some())
            && records_file_history(&writer.store, &writer.tracked, Some(kind))?
        {
            writer.capture_before(before_id, &[]);
        }
        Ok(writer)
    }

    /// The protective checkpoint. A failure is recorded rather than
    /// propagated: the run must go on, and the outcome says what happened.
    fn capture_before(&mut self, id: u64, paths: &[PathBuf]) {
        let mut draft = Draft::new(before_trigger(self.kind()));
        draft.protective = true;
        // A tree equal to the newest checkpoint's is already protected by it:
        // the operation's `before` points there instead of recording a copy.
        draft.skip_unchanged =
            matches!(self.kind(), OperationKind::Bootstrap | OperationKind::Apply);
        // Restoration must protect the actual selected live files, including
        // unsaved manual entries, without saving unrelated manual edits.
        draft.explicit_paths = paths.to_vec();
        // `capture -- command` explicitly saves the tracked interval, including
        // manual-save entries. Ordinary bootstrap boundaries must not save
        // unrelated manual edits merely because an operation ran.
        if self.kind() == OperationKind::Capture {
            draft.explicit_paths = self
                .tracked
                .entries
                .iter()
                .map(|entry| entry.path.clone())
                .collect();
        }
        match self.store.attempt_locked(&self.tracked, draft, Some(id)) {
            Ok(Outcome::Created(entry)) => {
                self.operation_mut().before = Some(entry.checkpoint.uuid.clone());
                self.before = Some((entry.id, entry.checkpoint.uuid));
            }
            Ok(Outcome::Unchanged) => match self.store.latest_snapshot() {
                Ok(Some((id, uuid))) => {
                    self.operation_mut().before = Some(uuid.clone());
                    self.before = Some((id, uuid));
                }
                Ok(None) => {}
                Err(err) => warn!("history: cannot find the checkpoint to restore to: {err:#}"),
            },
            Ok(Outcome::Unavailable(reason)) => {
                warn!("history: no content snapshot before this run: {reason}");
                self.pending.checkpoint.tree.available = false;
                self.pending.checkpoint.tree.reason = Some(reason);
            }
            Err(err) => {
                warn!("history: snapshot before this run failed: {err:#}");
                self.pending.checkpoint.tree.available = false;
                self.pending.checkpoint.tree.reason = Some(format!("{err:#}"));
            }
        }
        if let Err(err) = self.write_pending() {
            warn!("history: could not persist the operation record: {err:#}");
        }
    }

    fn kind(&self) -> OperationKind {
        self.operation().kind
    }

    fn operation(&self) -> &Operation {
        self.pending
            .checkpoint
            .operation
            .as_ref()
            .expect("an operation record always has an operation")
    }

    fn operation_mut(&mut self) -> &mut Operation {
        self.pending
            .checkpoint
            .operation
            .as_mut()
            .expect("an operation record always has an operation")
    }

    fn record_all(&mut self, entries: Vec<JournalEntry>) -> Result<std::ops::Range<u32>> {
        let first = self.operation().journal.len() as u32;
        if entries.is_empty() {
            return Ok(first..first);
        }
        self.operation_mut().journal.extend(entries);
        let seqs = first..self.operation().journal.len() as u32;
        self.write_pending()
            .map_err(|err| jdx_err::err!("could not persist the operation journal: {err:#}"))?;
        let mut protected = false;
        for seq in seqs.clone() {
            if self.kind() == OperationKind::Bootstrap
                && let Some((_, before)) = &self.before
                && let JournalEntry::PathChanged { path, prior, .. } =
                    &self.operation().journal[seq as usize]
            {
                protected = true;
                match self.store.protect_manual_preimage(
                    before,
                    &self.tracked,
                    path,
                    prior,
                    &self.operation().journal[..seq as usize],
                ) {
                    Ok(Some(entry)) => {
                        self.operation_mut().before = Some(entry.checkpoint.uuid.clone());
                        self.before = Some((entry.id, entry.checkpoint.uuid));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        warn!(
                            "history: cannot preserve the operation's manual-file preimage: {err:#}; historical undo will be unavailable"
                        );
                        self.before = None;
                        self.operation_mut().before = None;
                    }
                }
            }
        }
        if protected {
            self.write_pending()?;
        }
        Ok(seqs)
    }

    fn write_pending(&self) -> Result<()> {
        store::write_pending_in(self.store.state_dir(), &self.pending)
    }

    fn finish(
        &mut self,
        error: Option<String>,
        summary: Option<Summary>,
        writes_finished: bool,
    ) -> Result<()> {
        // Completed writes remain in place on an ordinary command failure;
        // only entries without a matching completion need recovery. When the
        // caller reports incomplete application, retry the whole journal.
        self.pending.recovery = if writes_finished {
            store::RecoveryState::UnfinishedWrites
        } else {
            store::RecoveryState::Pending
        };
        let status = if error.is_some() {
            OperationStatus::Failed
        } else {
            OperationStatus::Completed
        };
        {
            let operation = self.operation_mut();
            operation.status = status;
            operation.finished_at = Some(store::now_rfc3339());
            operation.error = error;
            if let Some(summary) = summary {
                operation.message = summary.message;
            }
        }
        self.write_outcome()
    }

    fn abandon(&mut self) -> Result<()> {
        {
            let operation = self.operation_mut();
            operation.status = OperationStatus::Failed;
            operation.finished_at = Some(store::now_rfc3339());
            operation.error = Some("the command exited before finishing".into());
        }
        self.write_outcome()
    }

    /// Captures the outcome checkpoint and closes the operation.
    fn write_outcome(&mut self) -> Result<()> {
        let state_dir = self.store.state_dir().to_path_buf();
        let _store_lock = self.store.lock()?;
        // Persist the outcome before recovery. A failure or concurrent edit
        // must leave the only recovery record intact for a later retry.
        self.write_pending()?;
        recover_pending(&state_dir, &mut self.pending)?;
        let checkpoint = &self.pending.checkpoint;
        let operation = self.operation().clone();
        let mut draft = Draft::new(checkpoint.trigger);
        draft.uuid = Some(checkpoint.uuid.clone());
        draft.labels = checkpoint.labels.clone();
        draft.operation = Some(operation.clone());
        // A bootstrap or pull that succeeded without changing anything leaves
        // no trace worth a snapshot: the tree matches the checkpoint before
        // it, which for a pull is the merge it adopted.
        draft.skip_unchanged =
            matches!(self.kind(), OperationKind::Bootstrap | OperationKind::Apply)
                && operation.status == OperationStatus::Completed
                && operation.journal.is_empty();
        draft.explicit_paths = self.promote.clone();
        // Bootstrap writes are explicit saves of the paths it actually
        // changed, including manual-save destinations. Do not promote
        // unrelated manual edits merely because an operation ran.
        draft
            .explicit_paths
            .extend(operation.journal.iter().filter_map(|entry| {
                let JournalEntry::Committed { seq, .. } = entry else {
                    return None;
                };
                match operation.journal.get(*seq as usize) {
                    Some(JournalEntry::PathChanged { path, .. }) => Some(path.clone()),
                    _ => None,
                }
            }));
        if records_file_history(&self.store, &self.tracked, Some(self.kind()))?
            && let Outcome::Unavailable(reason) =
                self.store
                    .attempt_locked(&self.tracked, draft, Some(self.pending.id))?
        {
            warn!("history: operation completed without a Git history commit: {reason}");
        }
        let uuid = self.pending.checkpoint.uuid.clone();
        store::remove_pending_in(&state_dir, &uuid);
        super::recovery::discard(&state_dir, &operation.journal)?;
        store::remove_marker_in(&state_dir);

        Ok(())
    }
}

/// Bootstrap without enrollment still needs private write recovery, but must
/// not create an unrelated Git root before a later `--adopt` setup.
/// Explicit command captures can request labeled empty boundaries; existing
/// Git history also keeps its boundaries after all paths are untracked.
fn records_file_history(
    store: &Store,
    tracked: &TrackedSet,
    kind: Option<OperationKind>,
) -> Result<bool> {
    if !Settings::get().history.enabled {
        return Ok(false);
    }
    Ok(kind == Some(OperationKind::Capture)
        || !tracked.entries.is_empty()
        || !tracked.manifest.enrollment.is_empty()
        || store
            .repo()
            .map(|repo| repo.ref_oid(super::shadow::HistoryRepo::HISTORY_REF))
            .transpose()?
            .flatten()
            .is_some())
}

/// [`would_record`] off the async worker: it reads the filesystem.
async fn would_record_blocking(tracked: &TrackedSet, kind: OperationKind) -> Result<bool> {
    let tracked = tracked.clone();
    tokio::task::spawn_blocking(move || would_record(&super::local::root(), &tracked, kind)).await?
}

/// Whether a run of `kind` would record file history, decided without
/// creating the state directory's history store.
fn would_record(state_dir: &Path, tracked: &TrackedSet, kind: OperationKind) -> Result<bool> {
    if !Settings::get().history.enabled {
        return Ok(false);
    }
    if kind == OperationKind::Capture
        || !tracked.entries.is_empty()
        || !tracked.manifest.enrollment.is_empty()
    {
        return Ok(true);
    }
    if !super::shadow::HistoryRepo::path_in(state_dir).is_dir() {
        return Ok(false);
    }
    records_file_history(&Store::open_in(state_dir)?, tracked, Some(kind))
}

/// Held by the process that runs a capture, for as long as it lives.
///
/// A mise that the captured command runs leaves its save to the capture,
/// which holds the operation lock until the command has exited. Neither the
/// operation marker nor that lock says whether the capture is still there: a
/// capture that was killed leaves its marker behind, and whoever closes its
/// record holds the lock while doing so. This lock is the capture's alone.
pub struct CaptureAlive {
    _lock: fslock::LockFile,
    path: PathBuf,
    /// The entries the capture saves, for [`capture_tracks`].
    tracked: PathBuf,
}

impl Drop for CaptureAlive {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.tracked);
        let _ = std::fs::remove_file(&self.path);
    }
}

fn capture_file(state_dir: &Path, operation: &str, kind: &str) -> Option<PathBuf> {
    // the id reaches a child through its environment: only a plain one
    // names a file
    let plain = !operation.is_empty()
        && operation
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-');
    plain.then(|| store::store_dir_in(state_dir).join(format!("capture-{operation}.{kind}")))
}

fn capture_alive_path(state_dir: &Path, operation: &str) -> Option<PathBuf> {
    capture_file(state_dir, operation, "alive")
}

fn capture_tracked_path(state_dir: &Path, operation: &str) -> Option<PathBuf> {
    capture_file(state_dir, operation, "tracked")
}

/// Marks the capture recording `operation` in this process's history as
/// running, until the result is dropped. `tracked` are the entries it saves
/// whatever they are set to: the ones its own configuration declares, which
/// [`OperationScope::prepare_capture`] names once the command has finished.
pub fn hold_capture(operation: &str, tracked: &[PathBuf]) -> Result<CaptureAlive> {
    hold_capture_in(&super::local::root(), operation, tracked)
}

fn hold_capture_in(state_dir: &Path, operation: &str, tracked: &[PathBuf]) -> Result<CaptureAlive> {
    let (Some(path), Some(list)) = (
        capture_alive_path(state_dir, operation),
        capture_tracked_path(state_dir, operation),
    ) else {
        bail!("operation {operation:?} cannot be marked as running");
    };
    let Some(lock) = LockFile::at(&path).try_lock()? else {
        bail!("operation {operation} is already marked as running");
    };
    // dropped, and both files removed, when the list cannot be written
    let alive = CaptureAlive {
        _lock: lock,
        path,
        tracked: list,
    };
    write_capture_tracked(&alive.tracked, tracked_names(tracked))?;
    Ok(alive)
}

/// The entries at `paths` as a capture lists them. One whose path is not
/// text is left out, and so is never left to a capture.
fn tracked_names(paths: &[PathBuf]) -> std::collections::BTreeSet<String> {
    paths
        .iter()
        .filter_map(|path| path.to_str().map(str::to_owned))
        .collect()
}

fn write_capture_tracked(list: &Path, tracked: std::collections::BTreeSet<String>) -> Result<()> {
    mise_util::file::write_atomic_unsynced(list, serde_json::to_string(&tracked)?)
}

fn read_capture_tracked(list: &Path) -> Result<std::collections::BTreeSet<String>> {
    Ok(serde_json::from_str(&mise_util::file::read_to_string(
        list,
    )?)?)
}

/// Whether the running capture recording `operation` in this process's
/// history saves every entry at `paths`. It saves the entries its own
/// configuration declares: a mise its command runs with another, such as a
/// different profile, may track files the capture does not, and so may the
/// capture itself, for an entry enrolled under a profile it does not use.
pub fn capture_tracks(operation: &str, paths: &[PathBuf]) -> bool {
    capture_tracks_in(&super::local::root(), operation, paths)
}

fn capture_tracks_in(state_dir: &Path, operation: &str, paths: &[PathBuf]) -> bool {
    let Some(list) = capture_tracked_path(state_dir, operation) else {
        return false;
    };
    match read_capture_tracked(&list) {
        Ok(tracked) => paths
            .iter()
            .all(|path| path.to_str().is_some_and(|path| tracked.contains(path))),
        Err(err) => {
            debug!("history: what the capture saves is not known: {err:#}");
            false
        }
    }
}

/// Adds entries enrolled while the capture recording `operation` runs to the
/// ones it lists: it reloads what is tracked when its command finishes, and
/// saves these too. `local` names a capture in the local-only history.
pub fn capture_tracks_also(operation: &str, paths: &[PathBuf], local: bool) -> Result<()> {
    let state_dir = if local {
        super::local::local_root()
    } else {
        super::local::root()
    };
    capture_tracks_also_in(&state_dir, operation, paths)
}

fn capture_tracks_also_in(state_dir: &Path, operation: &str, paths: &[PathBuf]) -> Result<()> {
    let Some(list) = capture_tracked_path(state_dir, operation) else {
        return Ok(());
    };
    if !list.exists() {
        // no capture is there to remove a list made here
        return Ok(());
    }
    let mut tracked = read_capture_tracked(&list)?;
    tracked.extend(tracked_names(paths));
    write_capture_tracked(&list, tracked)
}

/// Whether the capture recording `operation` in this process's history is
/// still running.
pub fn capture_alive(operation: &str) -> Result<bool> {
    capture_alive_in(&super::local::root(), operation)
}

/// [`capture_alive`], for the capture recording `operation` in the local-only
/// history, whichever history this process works on.
pub fn local_capture_alive(operation: &str) -> Result<bool> {
    capture_alive_in(&super::local::local_root(), operation)
}

fn capture_alive_in(state_dir: &Path, operation: &str) -> Result<bool> {
    let Some(path) = capture_alive_path(state_dir, operation) else {
        return Ok(false);
    };
    // Another process asking the same question holds the lock for a moment;
    // a capture holds it until it is gone.
    for attempt in 0..3 {
        if !path.exists() {
            return Ok(false);
        }
        if let Some(_free) = LockFile::at(&path).try_lock()? {
            if let Some(list) = capture_tracked_path(state_dir, operation) {
                let _ = std::fs::remove_file(list);
            }
            let _ = std::fs::remove_file(&path);
            return Ok(false);
        }
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
    Ok(true)
}

/// Takes the operation lock, or fails naming the operation that holds it.
/// A marker whose lock is free is stale: its pending record is closed as
/// failed first. Every write to the store that is not an operation of its
/// own (an explicit save) holds this for its duration too, so it never
/// interleaves with a bootstrap, rollback, or undo.
pub fn take_operation_lock(store: &Store, tracked: &TrackedSet) -> Result<fslock::LockFile> {
    take_operation_lock_with_wait(store, tracked, operation_lock_wait())
}

/// Network synchronization may skip a capture while a write operation owns
/// the files, but must never save an intermediate application state.
pub(crate) fn try_operation_lock(
    store: &Store,
    tracked: &TrackedSet,
) -> Result<Option<fslock::LockFile>> {
    let Some(lock) = LockFile::at(&store::operation_lock_in(store.state_dir())).try_lock()? else {
        return Ok(None);
    };
    recover_stale(store, tracked)?;
    Ok(Some(lock))
}

/// Closes the records of operations that died, before a pull plans.
///
/// **Recovery records a dead operation's outcome as a commit**, and taking
/// the lock to start the pull's own operation is what ran it: after the
/// plan was made. The pull then saw that commit as saved history changing
/// since planning and refused, so every pull after an interrupted one failed
/// with "local saved history changed since planning". Recovering first puts
/// the commit under the plan. A process already inside an operation, or one
/// that cannot take the lock, has nothing it may recover; starting the
/// operation reports a held lock as before.
pub(crate) fn recover_before_planning(store: &Store, tracked: &TrackedSet) -> Result<()> {
    if std::env::var_os(ENV_VAR).is_some() || lock_unpoisoned(&CURRENT).is_some() {
        return Ok(());
    }
    try_operation_lock(store, tracked).map(drop)
}

fn take_operation_lock_with_wait(
    store: &Store,
    tracked: &TrackedSet,
    wait: std::time::Duration,
) -> Result<fslock::LockFile> {
    let lock = acquire_operation_lock(store, wait)?;
    recover_stale(store, tracked)?;
    Ok(lock)
}

/// Recovery must be able to acquire the operation lock without first retrying
/// the very transaction whose concurrent edits require an explicit decision.
pub fn recovery_lock(store: &Store) -> Result<fslock::LockFile> {
    acquire_operation_lock(store, std::time::Duration::ZERO)
}

/// The operation lock is held by another process.
#[derive(Debug)]
struct OperationLockBusy(Option<store::OperationMarker>);

impl std::fmt::Display for OperationLockBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(marker) => write!(
                f,
                "another history operation is running: {} since {} ({})",
                marker.kind.as_str(),
                marker.started_at,
                marker.command
            ),
            None => f.write_str("another history operation is running"),
        }
    }
}

impl std::error::Error for OperationLockBusy {}

/// The operation lock, held without recording anything. For a step that must
/// not overlap a history operation but cannot open a scope, such as a pull of
/// the config the scope would have to read. Released on drop.
pub struct OperationLockGuard {
    _lock: Option<fslock::LockFile>,
}

/// Waits for the operation lock for `history.lock_wait` like a scope does,
/// and fails with the same error when another operation still holds it. Run
/// inside an operation of a parent mise, it takes nothing: the parent holds
/// the lock and waits for this process, as with `OperationScope::begin`.
pub async fn hold_operation_lock() -> Result<OperationLockGuard> {
    if std::env::var_os(ENV_VAR).is_some() {
        debug!("history: attached to the parent mise operation");
        return Ok(OperationLockGuard { _lock: None });
    }
    let wait = operation_lock_wait();
    let lock = tokio::task::spawn_blocking(move || {
        let store = Store::open_in(&super::local::root())?;
        acquire_operation_lock(&store, wait)
    })
    .await??;
    Ok(OperationLockGuard { _lock: Some(lock) })
}

fn acquire_operation_lock(store: &Store, wait: std::time::Duration) -> Result<fslock::LockFile> {
    let state_dir = store.state_dir();
    let path = store::operation_lock_in(state_dir);
    // a running operation (the watcher applying incoming changes, say) is
    // usually over in moments: wait for it a bounded while before failing
    let deadline = std::time::Instant::now() + wait;
    let mut announced = false;
    let lock = loop {
        if let Some(lock) = LockFile::at(&path).try_lock()? {
            break lock;
        }
        let marker = store::read_marker_in(state_dir)?;
        if std::time::Instant::now() >= deadline {
            return Err(OperationLockBusy(marker).into());
        }
        if !announced {
            announced = true;
            info!(
                "history: waiting for another history operation to finish{}",
                marker
                    .map(|marker| format!(": {} ({})", marker.kind.as_str(), marker.command))
                    .unwrap_or_default()
            );
        }
        std::thread::sleep(OPERATION_LOCK_POLL);
    };
    Ok(lock)
}

/// How long an operation waits for a running one (`history.lock_wait`), and
/// how often it looks. An unreadable value falls back to the default rather
/// than failing a command that only wanted to save.
fn operation_lock_wait() -> std::time::Duration {
    const DEFAULT: std::time::Duration = std::time::Duration::from_secs(30);
    match parse_lock_wait(&Settings::get().history.lock_wait) {
        Ok(wait) => wait,
        Err(err) => {
            warn!("history.lock_wait: {err}; using {DEFAULT:?}");
            DEFAULT
        }
    }
}

fn parse_lock_wait(value: &str) -> Result<std::time::Duration> {
    const MAX: std::time::Duration = std::time::Duration::from_secs(60 * 60);
    Ok(mise_util::duration::parse_duration(value)?.min(MAX))
}
const OPERATION_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// Closes the pending records of operations that died. Only the holder of
/// the operation lock may call this: a pending record whose operation is
/// still running is not stale, and closing it would leave two checkpoints
/// with one reserved id.
pub(crate) fn recover_stale(store: &Store, tracked: &TrackedSet) -> Result<()> {
    recover_records(store, tracked, store::list_pending_in(store.state_dir())?)
}

/// Retry a single operation under the caller's recovery lock. Accepting live
/// files is deliberately separate from ordinary automatic recovery.
pub fn recover_operation(
    store: &Store,
    tracked: &TrackedSet,
    uuid: &str,
    keep_current: bool,
) -> Result<()> {
    let mut pending = store::list_pending_in(store.state_dir())?
        .into_iter()
        .filter(|(_, record)| record.checkpoint.uuid == uuid)
        .collect::<Vec<_>>();
    if pending.is_empty() {
        bail!("no pending operation {uuid}");
    }
    if keep_current {
        for (_, record) in &mut pending {
            record.recovery = store::RecoveryState::Finished;
            if let Some(operation) = &mut record.checkpoint.operation {
                operation.status = OperationStatus::Failed;
                operation.finished_at = Some(store::now_rfc3339());
                operation.error =
                    Some("current live files explicitly accepted during recovery".into());
            }
            store::write_pending_in(store.state_dir(), record)?;
            // only once the decision is on disk: until then recovery needs them
            if let Some(operation) = &record.checkpoint.operation {
                super::recovery::discard_link_traces(&operation.journal);
            }
        }
    }
    recover_records(store, tracked, pending)
}

fn recover_records(
    store: &Store,
    tracked: &TrackedSet,
    pending: Vec<(PathBuf, Pending)>,
) -> Result<()> {
    let state_dir = store.state_dir();
    if pending.is_empty() {
        store::remove_marker_in(state_dir);
        return Ok(());
    }
    // An outcome commit may have reached Git before its derived index was
    // written. Rebuild before deciding whether recovery must record it.
    let index = store.rebuild_index()?;
    let _store_lock = store.lock()?;
    let mut recorded_operations = BTreeSet::new();
    for entry in &index.entries {
        if let Some(operation) = store::read_meta_cache_in(state_dir, &entry.uuid)?
            .and_then(|checkpoint| checkpoint.operation)
        {
            recorded_operations.insert(operation.id);
        }
    }
    for (path, mut record) in pending {
        let interrupted = record
            .checkpoint
            .operation
            .as_ref()
            .is_some_and(|operation| operation.status == OperationStatus::Pending);
        if record
            .checkpoint
            .operation
            .as_ref()
            .is_some_and(|op| recorded_operations.contains(&op.id))
        {
            warn!(
                "history: dropping a stale pending record for checkpoint {}, which was recorded",
                record.checkpoint.uuid
            );
            if let Some(operation) = &record.checkpoint.operation {
                super::recovery::discard_pending(
                    state_dir,
                    &operation.journal,
                    &record.checkpoint.uuid,
                )?;
            }
            std::fs::remove_file(&path)?;
            continue;
        }
        recover_pending(state_dir, &mut record)?;
        warn!(
            "history: recovering interrupted operation {}",
            record.checkpoint.uuid
        );
        if let Some(operation) = record.checkpoint.operation.as_mut()
            && interrupted
        {
            operation.status = OperationStatus::Failed;
            operation.finished_at = Some(store::now_rfc3339());
            operation.error = Some("the command exited before finishing; files observed during recovery may include later edits".into());
        }
        let mut draft = Draft::new(record.checkpoint.trigger);
        draft.uuid = Some(record.checkpoint.uuid.clone());
        draft.labels = record.checkpoint.labels.clone();
        if record
            .checkpoint
            .operation
            .as_ref()
            .is_some_and(|op| op.kind == OperationKind::Capture)
        {
            draft.explicit_paths = tracked
                .entries
                .iter()
                .map(|entry| entry.path.clone())
                .collect();
        }
        draft.operation = record.checkpoint.operation.clone();
        // the record is the only trace of what the crashed run changed:
        // keep it until the failed operation is recorded
        let captured = if records_file_history(
            store,
            tracked,
            record.checkpoint.operation.as_ref().map(|op| op.kind),
        )? {
            store.attempt_locked(tracked, draft, Some(record.id))
        } else {
            Ok(Outcome::Unchanged)
        };
        match captured {
            Ok(_) => {
                if let Some(operation) = &record.checkpoint.operation {
                    super::recovery::discard_pending(
                        state_dir,
                        &operation.journal,
                        &record.checkpoint.uuid,
                    )?;
                }
                std::fs::remove_file(&path)?;
            }
            Err(err) => warn!(
                "history: could not close operation {}; keeping {} for the next run: {err:#}",
                record.checkpoint.uuid,
                mise_util::file::display_path(&path)
            ),
        }
    }
    if store::list_pending_in(state_dir)?.is_empty() {
        store::remove_marker_in(state_dir);
    }
    Ok(())
}

fn recover_pending(state_dir: &Path, pending: &mut Pending) -> Result<()> {
    if let Some(operation) = &pending.checkpoint.operation {
        match pending.recovery {
            store::RecoveryState::Pending => {
                super::recovery::recover(state_dir, &operation.journal)?
            }
            store::RecoveryState::UnfinishedWrites => {
                super::recovery::recover_unfinished(state_dir, &operation.journal)?
            }
            store::RecoveryState::Finished => {
                // accepting the live files may have stopped before this
                super::recovery::discard_link_traces(&operation.journal);
                return Ok(());
            }
        }
    }
    pending.recovery = store::RecoveryState::Finished;
    store::write_pending_in(state_dir, pending)
}

fn before_trigger(kind: OperationKind) -> Trigger {
    match kind {
        OperationKind::Capture => Trigger::CaptureBefore,
        OperationKind::Bootstrap => Trigger::BootstrapBefore,
        OperationKind::Rollback => Trigger::RollbackBefore,
        OperationKind::Undo => Trigger::UndoBefore,
        OperationKind::Apply => Trigger::ApplyBefore,
    }
}

fn outcome_trigger(kind: OperationKind) -> Trigger {
    match kind {
        OperationKind::Capture => Trigger::Capture,
        OperationKind::Bootstrap => Trigger::Bootstrap,
        OperationKind::Rollback => Trigger::Rollback,
        OperationKind::Undo => Trigger::Undo,
        OperationKind::Apply => Trigger::Apply,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_is_alive_while_its_lock_is_held() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path();
        std::fs::create_dir_all(store::store_dir_in(state))?;
        let operation = "0190-abc";
        assert!(!capture_alive_in(state, operation)?);

        let tracked = [
            PathBuf::from("/home/me/.zshrc"),
            PathBuf::from("/home/me/.config/app"),
        ];
        let held = hold_capture_in(state, operation, &tracked)?;
        assert!(capture_alive_in(state, operation)?);
        assert!(hold_capture_in(state, operation, &[]).is_err());
        // another capture's lock says nothing about this one
        assert!(!capture_alive_in(state, "0190-def")?);

        // it saves the entries it listed and the ones enrolled since, and no
        // other: a mise with another configuration may track more
        let work = PathBuf::from("/home/me/.workrc");
        assert!(capture_tracks_in(state, operation, &tracked));
        assert!(capture_tracks_in(state, operation, &tracked[..1]));
        assert!(capture_tracks_in(state, operation, &[]));
        assert!(!capture_tracks_in(
            state,
            operation,
            &[tracked[0].clone(), work.clone()]
        ));
        assert!(!capture_tracks_in(state, "0190-def", &tracked));
        capture_tracks_also_in(state, operation, std::slice::from_ref(&work))?;
        assert!(capture_tracks_in(
            state,
            operation,
            &[tracked[0].clone(), work.clone()]
        ));
        // an enrollment makes no list for a capture that is not there
        capture_tracks_also_in(state, "0190-def", std::slice::from_ref(&work))?;
        assert!(!capture_tracks_in(
            state,
            "0190-def",
            std::slice::from_ref(&work)
        ));

        drop(held);
        assert!(!capture_alive_in(state, operation)?);
        assert!(!capture_tracks_in(state, operation, &tracked));

        // the file a killed capture leaves behind is unlocked, and removed
        let stale = capture_alive_path(state, operation).unwrap();
        let stale_list = capture_tracked_path(state, operation).unwrap();
        std::fs::write(&stale, "")?;
        std::fs::write(&stale_list, "[]")?;
        assert!(!capture_alive_in(state, operation)?);
        assert!(!stale.exists());
        assert!(!stale_list.exists());

        // an id that is no plain name is never a file
        for operation in ["", "../operation", "a/b", "a b"] {
            assert!(!capture_alive_in(state, operation)?);
            assert!(hold_capture_in(state, operation, &[]).is_err());
            assert!(!capture_tracks_in(state, operation, &[]));
        }
        Ok(())
    }
    use crate::history::shadow::HistoryRepo;

    #[test]
    fn a_batch_of_entries_is_persisted_with_one_write() -> Result<()> {
        use super::super::journal::{Capture, PathSnapshot};

        let temp = tempfile::tempdir()?;
        let live = temp.path().join("live");
        let mut writer = Writer::begin(
            temp.path(),
            OperationKind::Apply,
            "apply",
            TrackedSet::default(),
            std::time::Duration::ZERO,
            false,
        )?;
        let entries: Vec<_> = (0..50)
            .map(|i| JournalEntry::PathChanged {
                part: "files".into(),
                item: format!("item {i}"),
                path: live.join(i.to_string()),
                prior: PathSnapshot::capture_with(
                    temp.path(),
                    &live.join(i.to_string()),
                    Capture::Full,
                ),
            })
            .collect();
        let writes = || store::PENDING_WRITES.with(|writes| writes.get());
        let before = writes();
        assert_eq!(writer.record_all(entries)?, 0..50);
        assert_eq!(writes() - before, 1);
        assert_eq!(writer.record_all(vec![])?, 50..50);
        assert_eq!(writes() - before, 1);
        let seqs = writer.record_all(vec![JournalEntry::Note {
            message: "after".into(),
        }])?;
        assert_eq!(seqs, 50..51);
        let persisted = store::list_pending_in(temp.path())?;
        let journal = &persisted[0]
            .1
            .checkpoint
            .operation
            .as_ref()
            .unwrap()
            .journal;
        assert_eq!(journal.len(), 51);
        Ok(())
    }

    #[test]
    fn accepting_current_files_preserves_edits_and_other_pending_operations() -> Result<()> {
        use super::super::journal::{Capture, PathSnapshot, PathState};

        let temp = tempfile::tempdir()?;
        let live = temp.path().join("untracked");
        std::fs::write(&live, vec![b'x'; 70_000])?;
        let writer = Writer::begin(
            temp.path(),
            OperationKind::Bootstrap,
            "bootstrap",
            TrackedSet::default(),
            std::time::Duration::ZERO,
            false,
        )?;
        let mut pending = writer.pending.clone();
        let prior = PathSnapshot::capture_with(temp.path(), &live, Capture::Full);
        std::fs::write(&live, "operation contents")?;
        pending.checkpoint.operation.as_mut().unwrap().journal = vec![
            JournalEntry::PathChanged {
                part: "files".into(),
                item: "untracked".into(),
                path: live.clone(),
                prior,
            },
            JournalEntry::Committed {
                seq: 0,
                after: PathState::observe(&live),
            },
        ];
        store::write_pending_in(temp.path(), &pending)?;
        drop(writer);
        std::fs::write(&live, "later user edit")?;
        let store = Store::open_in(temp.path())?;
        assert!(recover_stale(&store, &TrackedSet::default()).is_err());
        assert_eq!(std::fs::read_to_string(&live)?, "later user edit");
        assert_eq!(store::list_pending_in(temp.path())?.len(), 1);

        let mut other = pending.clone();
        other.checkpoint.uuid = uuid::Uuid::new_v4().to_string();
        other.checkpoint.operation.as_mut().unwrap().id = other.checkpoint.uuid.clone();
        other.checkpoint.operation.as_mut().unwrap().journal.clear();
        store::write_pending_in(temp.path(), &other)?;
        recover_operation(
            &store,
            &TrackedSet::default(),
            &pending.checkpoint.uuid,
            true,
        )?;
        assert_eq!(std::fs::read_to_string(&live)?, "later user edit");
        let remaining = store::list_pending_in(temp.path())?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].1.checkpoint.uuid, other.checkpoint.uuid);
        assert_eq!(
            std::fs::read_dir(super::super::journal::blobs_dir_in(temp.path()))?.count(),
            0
        );
        assert!(
            store
                .repo()
                .unwrap()
                .ref_oid(HistoryRepo::HISTORY_REF)?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn committed_outcome_is_not_repeated_after_pending_cleanup_crashes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut writer = Writer::begin(
            temp.path(),
            OperationKind::Capture,
            "capture",
            TrackedSet::default(),
            std::time::Duration::ZERO,
            false,
        )?;
        let pending = writer.pending.clone();
        writer.finish(None, None, true)?;
        let head = writer
            .store
            .repo()
            .unwrap()
            .ref_oid(HistoryRepo::HISTORY_REF)?;
        let before = writer.store.list()?;
        // Simulate a crash after committing the outcome, before removing its
        // pending record. Lose the derived index too: only Git is authoritative.
        store::write_pending_in(temp.path(), &pending)?;
        std::fs::remove_file(store::index_dir_in(temp.path()).join("checkpoints.json"))?;
        drop(writer);
        let store = Store::open_in(temp.path())?;
        recover_stale(&store, &TrackedSet::default())?;
        assert!(store::list_pending_in(temp.path())?.is_empty());
        assert_eq!(
            store.repo().unwrap().ref_oid(HistoryRepo::HISTORY_REF)?,
            head
        );
        assert_eq!(store.list()?.len(), before.len());
        Ok(())
    }

    #[test]
    fn unenrolled_bootstrap_keeps_recovery_private_without_creating_history() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut writer = Writer::begin(
            temp.path(),
            OperationKind::Bootstrap,
            "bootstrap",
            TrackedSet::default(),
            std::time::Duration::ZERO,
            false,
        )?;
        assert!(
            writer
                .store
                .repo()
                .unwrap()
                .ref_oid(super::super::shadow::HistoryRepo::HISTORY_REF)?
                .is_none()
        );
        assert_eq!(store::list_pending_in(temp.path())?.len(), 1);
        writer.finish(None, None, true)?;
        assert!(
            writer
                .store
                .repo()
                .unwrap()
                .ref_oid(super::super::shadow::HistoryRepo::HISTORY_REF)?
                .is_none()
        );
        assert!(store::list_pending_in(temp.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn application_checks_head_from_before_its_own_protective_commit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open_in(temp.path())?;
        let repo = store.repo().unwrap();
        let tree =
            super::super::manifest::Manifest::default().write(repo, &repo.empty_object("tree")?)?;
        let planned = repo.commit_tree(&tree, vec![], "planned")?;
        repo.update_history_head(&planned, None)?;
        let saved = repo.commit_tree(&tree, vec![&planned], "concurrent save")?;
        repo.update_history_head(&saved, Some(&planned))?;
        let writer = Writer::begin(
            temp.path(),
            OperationKind::Apply,
            "pull",
            TrackedSet::default(),
            std::time::Duration::ZERO,
            false,
        )?;
        let scope = OperationScope {
            shared: Some(Arc::new(Mutex::new(writer))),
            lazy: false,
        };
        assert!(!scope.starting_head_is(Some(&planned))?);
        assert!(scope.starting_head_is(Some(&saved))?);
        assert_ne!(
            repo.ref_oid(super::super::shadow::HistoryRepo::HISTORY_REF)?
                .as_deref(),
            Some(saved.as_str())
        );
        Ok(())
    }

    #[test]
    fn nothing_to_record_creates_no_history_store() -> Result<()> {
        let temp = tempfile::tempdir()?;
        assert!(!would_record(
            temp.path(),
            &TrackedSet::default(),
            OperationKind::Bootstrap
        )?);
        assert!(!HistoryRepo::path_in(temp.path()).exists());
        assert!(!store::operation_lock_in(temp.path()).exists());
        Ok(())
    }

    #[test]
    fn existing_history_is_recorded() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open_in(temp.path())?;
        let repo = store.repo().unwrap();
        let tree =
            super::super::manifest::Manifest::default().write(repo, &repo.empty_object("tree")?)?;
        let root = repo.commit_tree(&tree, vec![], "existing")?;
        repo.update_history_head(&root, None)?;
        assert!(would_record(
            temp.path(),
            &TrackedSet::default(),
            OperationKind::Bootstrap
        )?);
        Ok(())
    }

    #[test]
    fn busy_lock_is_a_typed_error_only_when_held() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let _store = Store::open_in(temp.path())?;
        let held = LockFile::at(&store::operation_lock_in(temp.path()))
            .try_lock()?
            .unwrap();
        let busy = Writer::begin(
            temp.path(),
            OperationKind::Bootstrap,
            "bootstrap",
            TrackedSet::default(),
            std::time::Duration::ZERO,
            false,
        )
        .err()
        .unwrap();
        assert!(busy.downcast_ref::<OperationLockBusy>().is_some());
        drop(held);
        Ok(())
    }

    #[test]
    fn an_operation_says_it_runs_for_as_long_as_it_holds_the_lock() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let writer = Writer::begin(
            temp.path(),
            OperationKind::Bootstrap,
            "bootstrap",
            TrackedSet::default(),
            std::time::Duration::ZERO,
            false,
        )?;
        let uuid = writer.pending.checkpoint.uuid.clone();
        assert_eq!(store::running_operation_in(temp.path()), Some(uuid));
        drop(writer);
        // A process another test is starting on another thread has a copy of
        // every open file until it runs its program, so the lock can outlast
        // the operation by an instant here.
        let gone = (0..400).any(|_| {
            let gone = store::running_operation_in(temp.path()).is_none();
            if !gone {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            gone
        });
        assert!(gone);
        Ok(())
    }

    #[test]
    fn automatic_operation_lock_does_not_wait() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open_in(temp.path()).unwrap();
        let held = LockFile::at(&store::operation_lock_in(temp.path()))
            .try_lock()
            .unwrap()
            .unwrap();
        let started = std::time::Instant::now();
        let result = take_operation_lock_with_wait(
            &store,
            &TrackedSet::default(),
            std::time::Duration::ZERO,
        );
        assert!(result.is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        drop(held);
        assert!(
            take_operation_lock_with_wait(
                &store,
                &TrackedSet::default(),
                std::time::Duration::ZERO,
            )
            .is_ok()
        );
    }

    #[test]
    fn lock_wait_accepts_durations_and_caps_at_one_hour() -> Result<()> {
        assert_eq!(parse_lock_wait("5m")?.as_secs(), 300);
        assert_eq!(parse_lock_wait("45")?.as_secs(), 45);
        assert!(parse_lock_wait("0")?.is_zero());
        assert_eq!(parse_lock_wait("2h")?.as_secs(), 3600);
        assert!(parse_lock_wait("soon").is_err());
        Ok(())
    }
}
