//! All-or-nothing application of incoming changes: `mise dot pull`.
//! The complete setup is preflighted; an incoming configuration file is validated
//! before it is written; a path with unsaved local edits, staged git
//! changes, or a genuine local edit is held for a decision. Application
//! is the same recoverable transaction as a rollback: the write set is
//! planned, its preimages captured in a protective checkpoint, every file
//! written one at a time and journaled, and reload hooks run only once
//! everything succeeded.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use jdx_err::{Result, bail};

use super::directories::Step as DirectoryStep;
use super::layout::Roots;
use super::reconcile::{Conflict, Object};
use super::run::{self, PendingApplication, SyncStatus};
use super::state::{self, SyncState};
use crate::history::checkpoint::Store;
use crate::history::journal;
use crate::history::replay;
use crate::history::scope::OperationScope;
use crate::history::shadow::HistoryRepo;
use crate::history::store::{OperationKind, Summary};
use crate::history::tracked::{TrackedSet, normalize_target};
use mise_ui::table::MiseTable;
use mise_util::file::display_path;

#[derive(Clone, Debug)]
pub struct ApplyRequest {
    /// Only these local paths (empty: everything pending).
    pub paths: Vec<PathBuf>,
    pub dry_run: bool,
    /// Resolve these conflicts with the upstream version.
    pub take_remote: Vec<PathBuf>,
    /// Resolve these conflicts by publishing the local version next.
    pub keep_local: Vec<PathBuf>,
    /// Resolve every conflict not named above with the upstream version.
    pub take_remote_all: bool,
    /// Resolve every conflict not named above by keeping the local version.
    pub keep_local_all: bool,
    /// The watcher applying in the background: no prompt, no plan on
    /// stdout, and held paths are a count, not a failure.
    pub automatic: bool,
    /// With `dry_run`: the plan is shown before a question, so no
    /// "nothing was changed" note.
    pub plan_only: bool,
    /// Return the plan in [`ApplyOutcome::plan`] instead of printing it.
    pub json: bool,
}

impl ApplyRequest {
    pub(crate) fn automatic() -> Self {
        Self {
            paths: vec![],
            dry_run: false,
            take_remote: vec![],
            keep_local: vec![],
            take_remote_all: false,
            keep_local_all: false,
            automatic: true,
            plan_only: false,
            json: false,
        }
    }
}

/// What an application did.
#[derive(Debug, Default, Clone)]
pub struct ApplyOutcome {
    /// Files written or removed.
    pub written: usize,
    /// Paths held for a decision (with their groups).
    pub held: usize,
    /// A configuration file was written: declarations may have changed.
    pub configuration: bool,
    /// A dry run's plan, path by path.
    pub plan: Vec<PlanEntry>,
}

/// One path of a pull's plan: a row of the `--dry-run` table, and an
/// element of its `--json` form.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PlanEntry {
    #[serde(serialize_with = "serialize_path")]
    pub path: PathBuf,
    pub action: PlanAction,
    /// Why the path is held or skipped.
    pub reason: Option<String>,
    /// The conflict that holds the path, when one does.
    pub conflict: Option<super::reconcile::ConflictKind>,
    /// What the path is applied together with: `configuration`, `setup`,
    /// or its own setup-branch path.
    pub group: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlanAction {
    Write,
    Create,
    Delete,
    /// The file stays as it is here; it is saved and shared next.
    Keep,
    Permissions,
    Skipped,
    Held,
}

impl PlanAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Create => "create",
            Self::Delete => "delete",
            Self::Keep => "keep",
            Self::Permissions => "permissions",
            Self::Skipped => "skipped",
            Self::Held => "held",
        }
    }
}

fn serialize_path<S: serde::Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}

impl PlanEntry {
    fn new(path: &Path, action: PlanAction, group: impl Into<String>) -> Self {
        Self {
            path: path.to_path_buf(),
            action,
            reason: None,
            conflict: None,
            group: group.into(),
        }
    }

    fn because(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }
}

fn plan_table(entries: &[PlanEntry]) -> MiseTable {
    let mut table = MiseTable::new(false, &["Path", "Action", "Group"]);
    for entry in entries {
        let action = match &entry.reason {
            Some(reason) => format!("{}: {reason}", entry.action.as_str()),
            None => entry.action.as_str().to_string(),
        };
        table.add_row(vec![display_path(&entry.path), action, entry.group.clone()]);
    }
    table
}

/// Why a pending application is not written now.
#[derive(Clone, Debug)]
struct Hold {
    path: PathBuf,
    reason: String,
}

struct Step {
    pending: PendingApplication,
    path: PathBuf,
    group: String,
    exists: bool,
    /// The complete live object when planned, verified before each write.
    before: Option<Object>,
    permissions: Option<std::fs::Permissions>,
    before_mode: Option<u32>,
    desired_mode: Option<u32>,
    /// A fresh adoption keeps this machine's file (`--keep-local`): it is
    /// saved on top of the adopted history instead of written.
    keep: bool,
}

pub async fn apply(
    store: &Store,
    tracked: &TrackedSet,
    req: &ApplyRequest,
) -> Result<ApplyOutcome> {
    let _sync_lock = run::lock(store)?;
    apply_locked(store, tracked, req).await
}

/// Applies a prepared synchronization while the caller holds the sync lock.
pub(crate) async fn apply_locked(
    store: &Store,
    tracked: &TrackedSet,
    req: &ApplyRequest,
) -> Result<ApplyOutcome> {
    apply_locked_with_scope(store, tracked, req, None).await
}

/// The conflict choices of one pull: what `--take-remote`, `--keep-local` and
/// the blanket flags decided, and what a blanket choice could not.
struct Decisions {
    take_remote: BTreeSet<PathBuf>,
    keep_local: BTreeSet<PathBuf>,
    /// Which conflicts a blanket choice spoke for.
    blanket_chosen: BTreeSet<PathBuf>,
    /// Why a blanket choice could not speak for the rest.
    blanket_held: Vec<String>,
}

/// What every phase of one pull reads and none changes.
struct Pull<'a> {
    store: &'a Store,
    repo: &'a HistoryRepo,
    tracked: &'a TrackedSet,
    req: &'a ApplyRequest,
    roots: Roots,
    state_dir: &'a Path,
    planned_head: Option<String>,
}

impl Pull<'_> {
    fn interactive(&self) -> bool {
        !self.req.automatic && console::user_attended_stderr()
    }

    fn decisions(&self, status: &SyncStatus) -> Decisions {
        let req = self.req;
        let roots = &self.roots;
        let mut take_remote: BTreeSet<PathBuf> = req
            .take_remote
            .iter()
            .map(|path| normalize_target(path))
            .collect();
        let mut keep_local: BTreeSet<PathBuf> = req
            .keep_local
            .iter()
            .map(|path| normalize_target(path))
            .collect();
        // Which conflicts a blanket choice spoke for, and why it could not speak
        // for the rest.
        let mut blanket_chosen: BTreeSet<PathBuf> = BTreeSet::new();
        let blanket_held: Vec<String> = vec![];
        // A blanket choice covers the conflicts nothing else decided, so
        // `--take-remote-all --keep-local <path>` keeps that one exception.
        if req.take_remote_all || req.keep_local_all {
            let decided: BTreeSet<PathBuf> = req
                .take_remote
                .iter()
                .chain(req.keep_local.iter())
                .map(|path| normalize_target(path))
                .collect();
            for conflict in &status.conflicts {
                if let Some(path) = roots.locate(&conflict.branch_path).path()
                    && !decided.contains(path)
                {
                    blanket_chosen.insert(path.to_path_buf());
                }
            }
            let blanket = if req.take_remote_all {
                &mut take_remote
            } else {
                &mut keep_local
            };
            blanket.extend(blanket_chosen.iter().cloned());
        }
        Decisions {
            take_remote,
            keep_local,
            blanket_chosen,
            blanket_held,
        }
    }

    /// Stores choices without publishing or applying any part of the setup.
    fn record_resolutions(&self, status: &mut SyncStatus, decisions: &mut Decisions) -> Result<()> {
        let Self {
            store,
            repo,
            tracked,
            req,
            roots,
            planned_head,
            ..
        } = self;
        let Decisions {
            take_remote,
            keep_local,
            blanket_chosen,
            blanket_held,
        } = decisions;
        let shared_report = super::share::current(repo, tracked)?;
        let shared = shared_report.objects();
        let encrypted = super::files::encrypted_paths(repo, status.upstream_commit.as_deref())?;
        for conflict in &status.conflicts {
            let Some(local) = roots
                .locate(&conflict.branch_path)
                .path()
                .map(Path::to_path_buf)
            else {
                continue;
            };
            if take_remote.contains(&local) || keep_local.contains(&local) {
                if take_remote.contains(&local) && keep_local.contains(&local) {
                    bail!("choose only one resolution for {}", display_path(&local));
                }
                // A blanket choice cannot speak for a path whose live side is not
                // a file or symlink, and failing here would discard every other
                // decision this pass makes. Hold that one path and keep going; a
                // path named on the command line still reports the failure. The
                // check belongs on this read, so a path that changed since the
                // blanket choice was made is held too rather than aborting it.
                // Only the path's own fault is held: a repository failure on an
                // otherwise sound file is nobody's to fix by hand, so it stops
                // the pass with its own error.
                let live = match live_object(repo, &local) {
                    Ok(live) => live,
                    Err(err)
                        if blanket_chosen.contains(&local)
                            && err.downcast_ref::<UnusableLive>().is_some() =>
                    {
                        blanket_held.push(err.to_string());
                        take_remote.remove(&local);
                        keep_local.remove(&local);
                        continue;
                    }
                    Err(err) => return Err(err),
                };
                // **A machine with no history of its own keeps its file by
                // saving it on top of the adopted history.** There is no saved
                // version here to publish, so the repository's history is
                // adopted as if its version were taken, and the live file,
                // left as it is, is saved over it and shared by the next sync.
                let keep_live = planned_head.is_none()
                    && status.upstream_commit.is_some()
                    && keep_local.contains(&local);
                // a repository choice withdraws an earlier keep-local one
                if take_remote.contains(&local)
                    && !req.dry_run
                    && shared_report.unheld.contains_key(&conflict.branch_path)
                    && let Some(entry) = tracked.entry_for(&local)
                {
                    let _store_lock = store.lock()?;
                    let mut held = crate::history::held::Held::load(repo)?;
                    held.unkeep(&entry.tree_path(&entry.path)?);
                    held.save(repo)?;
                }
                // **Keeping this machine's version of a stream it never held
                // means saving it.** Its saved version is another machine's, so
                // there is nothing of this machine's to publish yet: hold the
                // stream, and the next save records the live files over it.
                if keep_local.contains(&local)
                    && !keep_live
                    && shared_report.unheld.contains_key(&conflict.branch_path)
                {
                    let entry = tracked.entry_for(&local).ok_or_else(|| {
                        jdx_err::err!("{} is not tracked here", display_path(&local))
                    })?;
                    // Holding a directory holds every file in it: a sibling
                    // missing here would be saved as a deletion, and a stale one
                    // over the newer shared version. Only a tracked file is
                    // kept on its own.
                    let advice = if entry.path != local {
                        format!(
                            "{path} is in a directory another machine saved while it was not selected here, so it cannot be kept on its own: take the repository's version with `mise dot pull --take-remote {path}`, then copy yours back and save it",
                            path = display_path(&local)
                        )
                    } else {
                        if !req.dry_run {
                            // captures update the same record under the store lock
                            let _store_lock = store.lock()?;
                            let mut held = crate::history::held::Held::load(repo)?;
                            held.keep(&entry.tree_path(&entry.path)?);
                            held.save(repo)?;
                        }
                        format!(
                            "{path} keeps this machine's version once it is saved: run `mise dot save {path}`, then `mise dot sync` publishes it",
                            path = display_path(&local)
                        )
                    };
                    if blanket_chosen.contains(&local) {
                        blanket_held.push(advice);
                        keep_local.remove(&local);
                        continue;
                    }
                    bail!("{advice}");
                }
                let saved = shared.get(&conflict.branch_path).cloned();
                let saved_mode = saved_permissions(
                    repo,
                    planned_head.as_deref(),
                    &conflict.branch_path,
                    saved.as_ref(),
                    &local,
                )?;
                if keep_local.contains(&local)
                    && !keep_live
                    && (!same_object(&live, &saved) || live_permissions(&local)? != saved_mode)
                {
                    // Keeping the local side resolves the conflict by publishing
                    // this machine's *saved* version, so there must be one, and it
                    // must be the file as it stands now. A freshly adopted machine
                    // has no baseline at all; an edited file has a stale one.
                    let reason = if saved.is_none() {
                        "has no saved version on this machine yet"
                    } else {
                        "has unsaved changes"
                    };
                    // The refusal stands either way, but as with an unusable live
                    // side a blanket choice holds just this path rather than
                    // discarding every decision it made alongside it. A path named
                    // on the command line is the user's own instruction, so it
                    // still fails the pass.
                    if blanket_chosen.contains(&local) {
                        blanket_held.push(format!(
                            "{path} {reason}, so run `mise dot save {path}` first",
                            path = display_path(&local)
                        ));
                        keep_local.remove(&local);
                        continue;
                    }
                    bail!(
                        "run `mise dot save {path}` first: --keep-local publishes this machine's saved version of {path}, and it {reason}",
                        path = display_path(&local)
                    );
                }
                let remote = match status.upstream_commit.as_deref() {
                    Some(head) => repo
                        .object_at(head, &conflict.branch_path)?
                        .map(|object| {
                            // a nested repository pointer names objects this
                            // repository does not hold: it cannot be taken
                            if take_remote.contains(&local)
                                && super::reconcile::is_gitlink(Some(&object))
                            {
                                bail!(
                                    "cannot take the repository's version of {path}: it is a nested repository pointer, whose files history does not hold. Keep this machine's files with `mise dot pull --keep-local {path}`, or replace them with a clone of that repository yourself",
                                    path = display_path(&local)
                                );
                            }
                            if !encrypted.contains(&conflict.branch_path) {
                                return Ok(object);
                            }
                            super::files::decrypt(
                                repo,
                                &conflict.branch_path,
                                &object,
                                !req.automatic && console::user_attended_stderr(),
                            )
                        })
                        .transpose()?,
                    None => None,
                };
                status.resolutions.insert(
                    conflict.branch_path.clone(),
                    run::Resolution {
                        local_mode: saved_mode,
                        remote_mode: permissions_at(
                            repo,
                            status.upstream_commit.as_deref(),
                            &conflict.branch_path,
                            remote.as_ref(),
                        )?,
                        live_mode: live_permissions(&local)?,
                        local: saved,
                        remote,
                        live,
                        take_remote: take_remote.contains(&local) || keep_live,
                        keep_live,
                    },
                );
            }
        }
        Ok(())
    }

    fn check_choices_are_conflicts(
        &self,
        status: &SyncStatus,
        decisions: &Decisions,
    ) -> Result<()> {
        let roots = &self.roots;
        for path in decisions
            .take_remote
            .iter()
            .chain(decisions.keep_local.iter())
        {
            let located = |branch_path: &String| roots.locate(branch_path).path() == Some(path);
            // **A choice an earlier pull recorded stands, and naming it again
            // is not an error.** Taking the repository's version exempts the
            // path from the conflict check, so when that pull then failed for
            // another reason the path was no longer listed, and repeating the
            // command that decided it said it "is not a conflict".
            let decided = status.resolutions.iter().any(|(branch_path, choice)| {
                located(branch_path)
                    && choice.writes_remote() == decisions.take_remote.contains(path)
            });
            if !decided
                && !status
                    .conflicts
                    .iter()
                    .any(|conflict| located(&conflict.branch_path))
            {
                bail!("{} is not a conflict", display_path(path));
            }
        }
        Ok(())
    }

    /// Unresolved conflicts pause the whole setup: nothing is applied.
    fn pause_for_conflicts(
        &self,
        status: &SyncStatus,
        decisions: &Decisions,
    ) -> Result<ApplyOutcome> {
        let req = self.req;
        let roots = &self.roots;
        let mut plan = vec![];
        if req.dry_run {
            // Preview the whole paused setup even when reconciliation
            // cannot yet produce an applicable write set.
            for conflict in &status.conflicts {
                if let Some(path) = roots.locate(&conflict.branch_path).path() {
                    let mut entry = PlanEntry::new(path, PlanAction::Held, &conflict.branch_path)
                        .because("unresolved conflict");
                    entry.conflict = Some(conflict.kind);
                    plan.push(entry);
                }
            }
            for pending in &status.pending_applications {
                if let Some(path) = roots.locate(&pending.branch_path).path() {
                    plan.push(
                        PlanEntry::new(path, PlanAction::Held, &pending.branch_path)
                            .because("sharing paused for the entire setup"),
                    );
                }
            }
            // paths sync leaves alone are listed with every plan
            for (path, reason) in self.skipped_paths(status) {
                plan.push(PlanEntry::new(&path, PlanAction::Skipped, "setup").because(reason));
            }
            if !req.json {
                plan_table(&plan).print()?;
            }
        }
        // A blanket choice promises to decide every conflict, so it has not
        // succeeded while one is still held -- whatever it decided alongside.
        // Those decisions are recorded above; naming the rest is what is left.
        if !decisions.blanket_held.is_empty() {
            if !req.dry_run && !req.automatic {
                bail!(
                    "sync paused: resolve all {count} conflict(s) before sharing resumes; a blanket choice cannot decide them all: {held}. Fix each of those paths, then pull again",
                    count = status.conflicts.len(),
                    held = decisions.blanket_held.join("; "),
                );
            }
            // A preview and a background pass both carry on, so this is the
            // only chance either gets to say why a path went undecided.
            warn!(
                "a blanket choice cannot decide {held}",
                held = decisions.blanket_held.join("; "),
            );
        }
        if decisions.take_remote.is_empty()
            && decisions.keep_local.is_empty()
            && !req.dry_run
            && !req.automatic
        {
            bail!(
                "sync paused: resolve all {} conflict(s) before sharing resumes; `mise dot pull --take-remote-all` chooses the repository's version for every conflict at once, and `mise dot status` says whether any path still needs a different fix",
                status.conflicts.len()
            );
        }
        info!(
            "sync paused: {} conflict(s) remain; no files applied or published. Once all are decided, a pull applies every incoming change, not only the paths you named",
            status.conflicts.len()
        );
        Ok(ApplyOutcome {
            held: status.conflicts.len(),
            plan,
            ..Default::default()
        })
    }

    /// Only after all version-bound choices are valid may they replace Git's
    /// conflict objects in the complete tree. Use the committed ciphertext,
    /// never the decrypted comparison objects held by the resolution record.
    fn overlay_resolutions(&self, status: &SyncStatus, tree: &str) -> Result<String> {
        let repo = self.repo;
        let mut overlays = vec![];
        for (path, choice) in &status.resolutions {
            let head = if choice.take_remote {
                status.upstream_commit.as_deref()
            } else {
                self.planned_head.as_deref()
            };
            overlays.push(crate::history::shadow::Overlay {
                path: path.clone(),
                object: head
                    .map(|head| repo.object_at(head, path))
                    .transpose()?
                    .flatten(),
            });
        }
        repo.compose(tree, &overlays)
    }

    fn plan_directories(
        &self,
        status: &SyncStatus,
        inventory_tree: Option<&str>,
    ) -> Result<Vec<DirectoryStep>> {
        let directory_tree = inventory_tree
            .or(status.upstream_commit.as_deref())
            .or(self.planned_head.as_deref());
        Ok(directory_tree
            .map(|tree| super::directories::plan(self.repo, self.tracked, tree))
            .transpose()?
            .unwrap_or_default())
    }

    fn plan_steps(&self, status: &SyncStatus) -> Result<Vec<Step>> {
        let repo = self.repo;
        let mut steps = vec![];
        for pending in &status.pending_applications {
            let Some(path) = self
                .roots
                .locate(&pending.branch_path)
                .path()
                .map(Path::to_path_buf)
            else {
                continue;
            };
            let group = if pending.configuration || pending.branch_path.starts_with("sources/") {
                "configuration".to_string()
            } else {
                pending.branch_path.clone()
            };
            steps.push(Step {
                before_mode: live_permissions(&path)?,
                desired_mode: self
                    .tracked
                    .manifest
                    .file_permissions(&pending.branch_path, pending.object.as_ref()),
                keep: status
                    .resolutions
                    .get(&pending.branch_path)
                    .is_some_and(|choice| choice.keep_live),
                pending: pending.clone(),
                exists: path.exists() || path.is_symlink(),
                before: live_object(repo, &path)?,
                permissions: std::fs::symlink_metadata(&path)
                    .ok()
                    .map(|meta| meta.permissions()),
                path,
                group,
            });
        }
        Ok(steps)
    }

    /// Paths sync leaves alone are shown with every plan, so a nested
    /// repository that never arrives is not mistaken for one still pending.
    fn skipped_paths(&self, status: &SyncStatus) -> Vec<(PathBuf, String)> {
        status
            .skipped
            .iter()
            .filter_map(|skipped| {
                self.roots
                    .locate(&skipped.branch_path)
                    .path()
                    .map(|path| (path.to_path_buf(), skipped.reason.clone()))
            })
            .collect()
    }

    /// Validates the complete batch before writing any member.
    fn find_holds(&self, status: &SyncStatus, steps: &[Step]) -> Result<Vec<Hold>> {
        let staged = staged_paths(steps.iter().map(|step| step.path.as_path()))?;
        let mut holds: Vec<Hold> = vec![];
        for step in steps {
            let take_remote = status
                .resolutions
                .get(&step.pending.branch_path)
                .is_some_and(|choice| choice.take_remote);
            if let Some(reason) = hold_reason(self.repo, self.tracked, step, take_remote, &staged)?
            {
                holds.push(Hold {
                    path: step.path.clone(),
                    reason,
                });
            }
        }
        Ok(holds)
    }

    /// The complete tree that will be adopted, with the ready steps' objects.
    fn overlay_ready(&self, status: &SyncStatus, tree: &str, ready: &[&Step]) -> Result<String> {
        let repo = self.repo;
        let parents: Vec<_> = self
            .planned_head
            .as_deref()
            .into_iter()
            .chain(status.upstream_commit.as_deref())
            .collect();
        let overlays = ready
            .iter()
            .map(|step| {
                Ok(crate::history::shadow::Overlay {
                    path: step.pending.branch_path.clone(),
                    object: step
                        .pending
                        .object
                        .as_ref()
                        .map(|object| {
                            super::files::commit_object(
                                repo,
                                &step.pending.branch_path,
                                object,
                                &self.tracked.manifest,
                                &parents,
                                self.interactive(),
                            )
                        })
                        .transpose()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        repo.compose(tree, &overlays)
    }
}

/// The steps of a plan, split into those that will be written and those held.
struct Plan<'a> {
    ready: &'a [&'a Step],
    held: &'a [&'a Step],
    holds: &'a [Hold],
    directories: &'a [DirectoryStep],
    skipped: &'a [(PathBuf, String)],
}

impl Plan<'_> {
    fn entries(&self) -> Vec<PlanEntry> {
        let mut entries = vec![];
        for step in self.ready {
            let action = match (&step.pending.object, step.exists) {
                _ if step.keep => PlanAction::Keep,
                (Some(_), true) => PlanAction::Write,
                (Some(_), false) => PlanAction::Create,
                (None, _) => PlanAction::Delete,
            };
            entries.push(PlanEntry::new(&step.path, action, &step.group));
        }
        for directory in self.directories {
            entries.push(PlanEntry::new(
                &directory.path,
                PlanAction::Permissions,
                "setup",
            ));
        }
        for (path, reason) in self.skipped {
            entries.push(PlanEntry::new(path, PlanAction::Skipped, "setup").because(reason));
        }
        for step in self.held {
            let reason = self
                .holds
                .iter()
                .find(|hold| hold.path == step.path)
                .map(|hold| hold.reason.clone())
                .unwrap_or_else(|| "sharing paused for the entire setup".to_string());
            entries.push(PlanEntry::new(&step.path, PlanAction::Held, &step.group).because(reason));
        }
        entries
    }
}

/// The transaction: the write set's preimages are protected, every file is
/// written and journaled one at a time, and the outcome is recorded.
struct Applying<'a> {
    pull: &'a Pull<'a>,
    scope: OperationScope,
    upstream_commit: Option<String>,
    ready: &'a [&'a Step],
    directories: &'a mut Vec<DirectoryStep>,
    inventory_tree: &'a Option<String>,
    fresh_adoption: bool,
    application_head: Option<String>,
    sync_state: &'a mut SyncState,
    reload: IndexMap<String, String>,
    held: usize,
    touched: Vec<PathBuf>,
    /// Branch paths of the steps that kept this machine's file.
    kept: Vec<String>,
    /// set when a fresh adoption saved the files it replaces
    protected_head: Option<String>,
    /// the repository's head, once a fresh adoption made it this machine's
    adopted_head: Option<String>,
}

impl Applying<'_> {
    fn run(&mut self) -> Result<()> {
        self.check_planning_still_holds()?;
        self.validate_batch()?;
        self.protect_replaced_files()?;
        self.write_batch()?;
        self.adopt_history()
    }

    fn check_planning_still_holds(&self) -> Result<()> {
        let repo = self.pull.repo;
        let planned_head = &self.pull.planned_head;
        let scope = &self.scope;
        let ready = self.ready;
        if !scope.starting_head_is(planned_head.as_deref())? {
            let current = repo.ref_oid(HistoryRepo::HISTORY_REF)?;
            return Err(match (planned_head, &current) {
                (Some(planned), Some(current)) => stale_between(repo, planned, current)?,
                _ => stale(vec![]),
            });
        }
        if let (Some(tree), Some(local)) = (self.inventory_tree, planned_head) {
            let heads = super::graph::Heads::read(repo)?;
            let current = heads
                .local
                .as_deref()
                .ok_or_else(|| jdx_err::err!("local history disappeared"))?;
            // The operation's own protective commit may save the unsaved
            // versions that an explicit --take-remote decision will replace.
            // Permit only changes at those preflighted paths; any other saved
            // change requires a fresh complete plan.
            let restore_planned = ready
                .iter()
                .map(|step| {
                    Ok(crate::history::shadow::Overlay {
                        path: step.pending.branch_path.clone(),
                        object: repo.object_at(local, &step.pending.branch_path)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let planned_tree = repo.output_tree_of(local)?;
            let mut restored = repo.compose(&repo.output_tree_of(current)?, &restore_planned)?;
            // It records those paths' modes as well, in the manifest. Two are
            // not a later save, so restore them too: the live mode this pull
            // preflighted, which its own protective commit just saved (an
            // unsaved mode `--take-remote` replaces), and the mode the
            // incoming write sets anyway (a file an interrupted apply already
            // wrote). Any other saved mode is one, and must still stop it.
            if restored != planned_tree
                && let (Some(mut saved), Some(planned)) = (
                    crate::history::manifest::Manifest::read(repo, current)?,
                    crate::history::manifest::Manifest::read(repo, local)?,
                )
            {
                for step in ready {
                    let path = &step.pending.branch_path;
                    let incoming = saved.file_permissions(path, step.pending.object.as_ref())
                        == step.desired_mode;
                    let preflighted =
                        saved.file_permissions(path, step.before.as_ref()) == step.before_mode;
                    if !incoming && !preflighted {
                        continue;
                    }
                    match planned.permissions.get(path) {
                        Some(bits) => saved.permissions.insert(path.clone(), *bits),
                        None => saved.permissions.remove(path),
                    };
                }
                restored = saved.write(repo, &restored)?;
            }
            if restored != planned_tree {
                return Err(stale_between(repo, &planned_tree, &restored)?);
            }
            // Do not let a divergent text merge or a stale resolution differ
            // from the complete tree that will be adopted.
            for step in ready {
                if repo.restored_object_at(tree, &step.pending.branch_path)? != step.pending.object
                {
                    return Err(stale(vec![display_path(&step.path)]));
                }
            }
            let candidate = heads
                .candidate(repo, tree)?
                .ok_or_else(|| jdx_err::err!("setup branch disappeared"))?;
            audit_incoming_history(repo, &candidate.commit)?;
        }
        Ok(())
    }

    /// Validates the complete batch again after acquiring the operation
    /// lock, before the first write.
    fn validate_batch(&self) -> Result<()> {
        let repo = self.pull.repo;
        for directory in self.directories.iter() {
            directory.validate()?;
        }
        for step in self.ready {
            if live_object(repo, &step.path)? != step.before
                || live_permissions(&step.path)? != step.before_mode
            {
                bail!(
                    "{} changed before application; nothing was written",
                    display_path(&step.path)
                );
            }
        }
        Ok(())
    }

    /// Makes sure that `mise dot undo` can bring back what this pull replaces.
    ///
    /// A fresh adoption has no history of its own, so its operation took
    /// no protective checkpoint, and taking the repository's version of
    /// a file that exists here would leave the replaced contents nowhere.
    /// Adopt the repository's history first and save those files on top
    /// of it, so `mise dot undo` restores them.
    fn protect_replaced_files(&mut self) -> Result<()> {
        let repo = self.pull.repo;
        if !self.fresh_adoption {
            return self.protect_unsaved_edits();
        }
        let replaced: Vec<&Step> = self
            .ready
            .iter()
            .copied()
            .filter(|step| step.before.is_some() && step.before != step.pending.object)
            .collect();
        if !replaced.is_empty() {
            // Refuse a file history cannot save before anything changes,
            // so a retry plans from the same state.
            for step in &replaced {
                refuse_unsavable(step)?;
            }
            let heads = super::graph::Heads::read(repo)?;
            if heads.local != self.application_head || heads.remote != self.upstream_commit {
                bail!("setup history changed during adoption; retry pull");
            }
            let remote = heads
                .remote
                .as_deref()
                .ok_or_else(|| jdx_err::err!("setup branch disappeared during adoption"))?;
            audit_incoming_history(repo, remote)?;
            repo.update_history_head(remote, None)?;
            self.adopted_head = Some(remote.to_owned());
            // every path this pull writes, the ones it creates included,
            // and manual-save ones as they are now: undo puts back exactly
            // what was here
            let written: Vec<PathBuf> = self.ready.iter().map(|step| step.path.clone()).collect();
            self.scope.recapture_before(&written)?;
            self.protected_head = repo.ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF)?;
            // **A file is replaced only once that checkpoint holds it as it
            // is now.** History does not save every file (one larger than it
            // captures, for one), and a checkpoint that kept another version
            // in its place would leave `undo` nothing to restore.
            let Some((_, protective)) = self.scope.before() else {
                bail!(
                    "could not save this machine's files before replacing them; nothing was written"
                );
            };
            for step in &replaced {
                if repo.restored_object_at(&protective, &step.pending.branch_path)? != step.before {
                    bail!(
                        "could not save this machine's version of {} before replacing it (history does not save it, for example because it is too large); nothing was written. Move it aside and pull again",
                        display_path(&step.path)
                    );
                }
            }
        }
        Ok(())
    }

    /// **An unsaved edit is saved before it is replaced**, an edited mode
    /// included. The checkpoint this operation started with leaves out
    /// manual-save files and ones history does not save, and `undo` restores
    /// from history alone. Only history says what is saved: a path whose saved
    /// version is another machine's is planned with its live file as the saved
    /// version. Such a path cannot be saved here before the pull. One this
    /// machine has never saved is replaced with a warning; any other edit that
    /// history still does not hold stops the pull.
    fn protect_unsaved_edits(&mut self) -> Result<()> {
        let repo = self.pull.repo;
        let is_saved = |head: Option<&str>, step: &Step| -> Result<bool> {
            let saved = head
                .map(|head| repo.restored_object_at(head, &step.pending.branch_path))
                .transpose()?
                .flatten();
            Ok(same_object(&step.before, &saved)
                && step.before_mode
                    == saved_permissions(
                        repo,
                        head,
                        &step.pending.branch_path,
                        saved.as_ref(),
                        &step.path,
                    )?)
        };
        let planned = self.application_head.as_deref();
        let mut unsaved = vec![];
        for step in self.ready.iter().copied() {
            let replaced = step.before.is_some()
                && (step.before != step.pending.object || step.before_mode != step.desired_mode);
            if replaced && !is_saved(planned, step)? {
                unsaved.push(step);
            }
        }
        if unsaved.is_empty() {
            return Ok(());
        }
        // a file that is still as this machine last saved it, before another
        // machine saved a newer version, holds no edit
        let unheld = super::share::current(repo, self.pull.tracked)?.unheld;
        let mut edited = vec![];
        for step in unsaved {
            let untouched = match unheld.get(&step.pending.branch_path) {
                Some(base @ Some(_)) if same_object(&step.before, base) => {
                    self.has_last_saved_mode(step, planned)?
                }
                _ => false,
            };
            if !untouched {
                edited.push(step);
            }
        }
        let unsaved = edited;
        if unsaved.is_empty() {
            return Ok(());
        }
        for step in &unsaved {
            refuse_unsavable(step)?;
        }
        let paths: Vec<PathBuf> = unsaved.iter().map(|step| step.path.clone()).collect();
        if !self.scope.recapture_before(&paths)? {
            bail!("{COULD_NOT_SAVE}");
        }
        let head = repo.ref_oid(HistoryRepo::HISTORY_REF)?;
        let mut missing = vec![];
        for step in unsaved {
            if !is_saved(head.as_deref(), step)? {
                missing.push(step);
            }
        }
        if !missing.is_empty() {
            let walk = self.pull.tracked.walk()?;
            let left_out = |step: &Step, reasons: &[crate::history::store::PathReason]| {
                reasons
                    .iter()
                    .find(|left_out| {
                        step.path
                            .starts_with(mise_util::file::replace_path(&left_out.path))
                    })
                    .map(|left_out| left_out.reason.clone())
            };
            for step in missing {
                if let Some(reason) = left_out(step, &walk.omitted) {
                    return Err(unsavable(step, &reason));
                }
                // a scan that stopped early may never have reached the file,
                // whether or not it was saved before
                if !walk.files.contains_key(&step.path)
                    && let Some(reason) = left_out(step, &walk.incomplete)
                {
                    return Err(unsavable(step, &reason));
                }
                let branch_path = &step.pending.branch_path;
                match unheld.get(branch_path) {
                    Some(Some(_)) => {
                        return Err(unsavable(
                            step,
                            "it was edited here, and another machine has saved a newer version",
                        ));
                    }
                    Some(None) => {}
                    None => {
                        let saved_here = planned
                            .map(|head| repo.object_at(head, branch_path))
                            .transpose()?
                            .flatten()
                            .is_some();
                        if saved_here {
                            return Err(unsavable(step, "the checkpoint does not hold it"));
                        }
                    }
                }
                warn!(
                    "history: this machine's version of {} is not saved, so `mise dot undo` cannot bring it back",
                    display_path(&step.path)
                );
            }
        }
        self.application_head = head;
        // that checkpoint saved whatever else changed meanwhile, too
        self.check_planning_still_holds()
    }

    /// Whether a file that has the contents this machine last saved also has
    /// the mode it saved with them. Object ids do not carry permissions, so
    /// they come from the newest save that holds those contents.
    fn has_last_saved_mode(&self, step: &Step, head: Option<&str>) -> Result<bool> {
        let Some(head) = head.filter(|_| step.before_mode.is_some()) else {
            return Ok(true);
        };
        let repo = self.pull.repo;
        let branch_path = &step.pending.branch_path;
        for commit in repo.rev_list(head, usize::MAX)? {
            // a version that cannot be read here is not the one to compare
            let saved = repo.restored_object_at(&commit, branch_path).ok().flatten();
            if saved.is_some() && same_object(&step.before, &saved) {
                let mode = saved_permissions(
                    repo,
                    Some(&commit),
                    branch_path,
                    saved.as_ref(),
                    &step.path,
                )?;
                return Ok(mode == step.before_mode);
            }
        }
        Ok(false)
    }

    fn write_batch(&mut self) -> Result<()> {
        let repo = self.pull.repo;
        for directory in self.directories.iter_mut() {
            directory.apply()?;
        }
        // links come last, so that what they point at is there to give them
        // their kind
        let mut ready: Vec<_> = self.ready.iter().collect();
        ready.sort_by_key(
            |step| matches!(&step.pending.object, Some((mode, _)) if mode == "120000"),
        );
        for step in ready {
            // the file may have changed since the plan was made: an edit
            // that landed meanwhile is never overwritten (undo would bring
            // back the planned version, not it)
            if live_object(repo, &step.path)? != step.before
                || live_permissions(&step.path)? != step.before_mode
            {
                bail!(
                    "{} changed while the changes were being applied; nothing more was written. Run `mise dot pull` again",
                    display_path(&step.path)
                );
            }
            if step.keep {
                // the protective checkpoint saved it on top of the adopted
                // history; recorded as applied, it is published as this
                // machine's change by the next sync
                if self.protected_head.is_none() {
                    bail!(
                        "could not save this machine's version of {} over the adopted history; nothing more was written",
                        display_path(&step.path)
                    );
                }
                let mut next = step.pending.next.clone();
                next.applied = step.pending.object.clone();
                next.acknowledged = step.pending.object.clone();
                self.sync_state
                    .insert(step.pending.branch_path.clone(), next);
                self.kept.push(step.pending.branch_path.clone());
                continue;
            }
            let pending =
                journal::begin_changes("history", &display_path(&step.path), [step.path.clone()])?;
            self.touched.push(step.path.clone());
            let affected = display_path(&step.path);
            self.scope
                .with_operation(|op| op.affected.push(affected.clone()));
            match &step.pending.object {
                Some((mode, oid)) => {
                    replay::write_path_with_mode(repo, &step.path, mode, oid, step.desired_mode)?
                }
                None => replay::remove(&step.path)?,
            }
            journal::commit_changes(pending);
            let mut next = step.pending.next.clone();
            let oid = step.pending.object.clone();
            next.applied = oid.clone();
            next.acknowledged = oid;
            self.sync_state
                .insert(step.pending.branch_path.clone(), next);
        }
        // a link may point at another link written after it
        replay::retype_links(&self.touched)?;
        Ok(())
    }

    /// Advances Git to the complete adopted tree once the written batch is
    /// verified.
    fn adopt_history(&self) -> Result<()> {
        let repo = self.pull.repo;
        if self.fresh_adoption || self.inventory_tree.is_some() {
            // Verify the whole written batch again before advancing Git. A
            // concurrent edit must not become an apparently applied setup.
            for step in self.ready {
                let (object, mode) = if step.keep {
                    (&step.before, step.before_mode)
                } else {
                    (&step.pending.object, step.desired_mode)
                };
                if !same_object(&live_object(repo, &step.path)?, object)
                    || live_permissions(&step.path)? != mode
                {
                    bail!(
                        "{} changed during setup adoption; retry pull",
                        display_path(&step.path)
                    );
                }
            }
            for directory in self.directories.iter() {
                directory.verify_written()?;
            }
            let heads = super::graph::Heads::read(repo)?;
            if let Some(protected) = &self.protected_head {
                // the repository's history is already this machine's, with
                // the replaced files saved on top: the outcome checkpoint
                // records the applied ones after them
                if heads.local.as_ref() != Some(protected) || heads.remote != self.upstream_commit {
                    bail!("setup history changed during adoption; retry pull");
                }
                return Ok(());
            }
            if heads.local != self.application_head || heads.remote != self.upstream_commit {
                bail!("setup history changed during adoption; retry pull");
            }
            let remote = heads.remote.as_deref().unwrap();
            audit_incoming_history(repo, remote)?;
            let tree = self
                .inventory_tree
                .clone()
                .unwrap_or(repo.output_tree_of(remote)?);
            let candidate = heads
                .candidate(repo, &tree)?
                .ok_or_else(|| jdx_err::err!("setup branch disappeared during adoption"))?;
            candidate.adopt(repo)?;
        }
        Ok(())
    }

    /// **A plan that went stale before its first write is planned again,
    /// not a failed application.** Nothing was written, so there is
    /// nothing to restore and nothing to pause sharing over. Recording it
    /// as a failure stopped the watcher's automatic applies until someone
    /// pulled by hand, though all it had hit was a save landing while it
    /// planned.
    fn stale_before_first_write(&self, error: &jdx_err::Report) -> Option<StalePlan> {
        if self.fresh_adoption || !self.touched.is_empty() {
            return None;
        }
        error.downcast_ref::<StalePlan>().cloned()
    }

    /// Hands the operation back for the next plan. Its lock stays held, so no
    /// other operation saves in between.
    ///
    /// **A choice to take the repository's version survives a save of the edits
    /// it replaces.** A choice is bound to the saved version it was made
    /// against, and this operation's own checkpoint, or another operation
    /// before it, just saved those edits: the next plan would drop the choice,
    /// and could then merge the edits with the repository's version instead of
    /// taking it. Only a save of exactly what the choice was made for keeps
    /// it, and the next refresh still checks the live file and the
    /// repository's version against it.
    fn plan_again(self, status: &mut SyncStatus) -> Result<OperationScope> {
        let pull = self.pull;
        let head = pull.repo.ref_oid(HistoryRepo::HISTORY_REF)?;
        let report = super::share::current(pull.repo, pull.tracked)?;
        let saved = report.objects();
        for (branch_path, choice) in &mut status.resolutions {
            let Some(path) = pull.roots.locate(branch_path).path().map(Path::to_path_buf) else {
                continue;
            };
            if !choice.take_remote || saved.get(branch_path) != choice.live.as_ref() {
                continue;
            }
            choice.local = choice.live.clone();
            choice.local_mode = saved_permissions(
                pull.repo,
                head.as_deref(),
                branch_path,
                choice.live.as_ref(),
                &path,
            )?;
        }
        run::write_status(pull.state_dir, status)?;
        Ok(self.scope)
    }

    /// Restores what was written and pauses sharing until the failure is looked at.
    fn record_failure(self, error: &jdx_err::Report, status: &mut SyncStatus) -> Result<()> {
        let Self {
            pull,
            scope,
            ready,
            directories,
            fresh_adoption,
            application_head,
            touched,
            protected_head,
            adopted_head,
            ..
        } = self;
        let repo = pull.repo;
        let mut recovery_errors = vec![];
        let mut restored = vec![];
        for step in ready
            .iter()
            .rev()
            .filter(|step| touched.contains(&step.path))
        {
            match recover_step(repo, step) {
                Ok(true) => restored.push(step.path.clone()),
                Ok(false) => {}
                Err(err) => recovery_errors.push(format!("{err:#}")),
            }
        }
        for directory in directories.iter().rev() {
            if let Err(err) = directory.recover() {
                recovery_errors.push(format!("{err:#}"));
            }
        }
        // a link put back before what it points at was given the wrong kind
        if let Err(err) = replay::retype_links(&restored) {
            recovery_errors.push(format!("{err:#}"));
        }
        status.application_failure = Some(format!(
            "application failed ({:#}); {}. Sharing is paused. Inspect `mise dot history` and retry `mise dot pull`",
            error,
            if recovery_errors.is_empty() {
                "previous files restored".into()
            } else {
                recovery_errors.join("; ")
            }
        ));
        run::write_status(pull.state_dir, status)?;
        let summary = Some(Summary {
            message: Some("apply failed; recovery attempted".into()),
        });
        let mut operation_id = None;
        scope.with_operation(|op| operation_id = Some(op.id.clone()));
        if recovery_errors.is_empty() {
            scope.finish(status.application_failure.clone(), summary);
        } else {
            scope.finish_incomplete(status.application_failure.clone(), summary);
        }
        // **A fresh adoption that wrote nothing leaves nothing behind.** Its
        // failure would otherwise be recorded on top of the repository's
        // history, which this machine then holds as its own: a retry would
        // plan from that, with the repository's version of a file it never
        // wrote standing in for this machine's.
        if fresh_adoption
            && application_head.is_none()
            && touched.is_empty()
            && recovery_errors.is_empty()
        {
            // Only a head this operation recorded: the repository's head it
            // adopted or its own protective checkpoint on that, or its
            // failure checkpoint written straight on top of either (or as a
            // root, when there was none). The operation lock is released by
            // now, and a save that landed since is the user's to keep. The
            // deletion is a compare-and-swap on `head`.
            let base = protected_head.as_ref().or(adopted_head.as_ref());
            let recorded_by_this_operation = |head: &String| -> Result<bool> {
                if Some(head) == base {
                    return Ok(true);
                }
                let Some(id) = &operation_id else {
                    return Ok(false);
                };
                let recorded = repo
                    .read_meta(head)
                    .ok()
                    .and_then(|checkpoint| checkpoint.operation)
                    .is_some_and(|operation| &operation.id == id);
                Ok(recorded
                    && repo.parents_of(head)? == base.into_iter().cloned().collect::<Vec<_>>())
            };
            if let Some(head) = repo.ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF)?
                && recorded_by_this_operation(&head)?
                && repo.delete_history_head(&head).is_ok()
            {
                pull.store.rebuild_index()?;
            }
            status.application_failure = None;
            run::write_status(pull.state_dir, status)?;
        }
        Ok(())
    }

    /// Records the applied changes, runs the reload hooks and reports.
    fn record_success(self, status: &mut SyncStatus) -> Result<ApplyOutcome> {
        let Self {
            pull,
            scope,
            ready,
            directories,
            inventory_tree,
            fresh_adoption,
            sync_state,
            reload,
            held,
            touched,
            kept,
            ..
        } = self;
        let repo = pull.repo;
        let written = touched.len() + directories.len();
        scope.promote(&touched);
        // Name what this machine wrote: the merge before it already holds
        // the incoming tree, so the checkpoint's own diff is usually empty.
        let summary = Summary {
            message: crate::history::checkpoint::describe_written(&touched, directories.len()),
        };
        state::save(repo, sync_state, "applied")?;
        let applied: BTreeSet<String> = ready
            .iter()
            .filter(|step| touched.contains(&step.path))
            .map(|step| step.pending.branch_path.clone())
            .chain(kept)
            .collect();
        status
            .pending_applications
            .retain(|pending| !applied.contains(&pending.branch_path));
        status.resolutions.retain(|path, _| !applied.contains(path));
        status.application_failure = None;
        status.pending_repository = false;
        status.conflict_pause_observed = false;
        // the live declarations changed now: said until `mise bootstrap` ran
        let configuration_written = ready
            .iter()
            .any(|step| step.pending.configuration && touched.contains(&step.path));
        status.declarations_changed = status.declarations_changed
            || configuration_written
            || status
                .pending_applications
                .iter()
                .any(|pending| pending.configuration);
        if !touched.is_empty() || inventory_tree.is_some() || fresh_adoption {
            status.last_apply = Some(crate::history::store::now_rfc3339());
        }
        run::write_status(pull.state_dir, status)?;
        scope.finish(None, Some(summary));
        replay::run_reload(&reload, &touched);
        let configuration = ready.iter().any(|step| step.pending.configuration);
        if configuration && !pull.req.automatic {
            info!(
                "history: configuration changed; declarations may differ from the applied setup: run `mise bootstrap --dry-run`"
            );
        }
        if !pull.req.automatic {
            if written == 0 {
                info!("history: recorded incoming history; no files here changed");
            } else {
                info!("history: applied {written} incoming change(s)");
            }
        }
        Ok(ApplyOutcome {
            written,
            held,
            configuration,
            plan: vec![],
        })
    }
}

/// Refuse a `--take-remote` or `--keep-local` path that no tracked entry
/// covers and no conflict or recorded choice names, before the refresh.
///
/// **A mistyped path is answered before the slow part.** The refresh
/// walks every tracked directory, and on a large setup that took over a
/// minute only to end in "is not a conflict". A path outside every entry
/// cannot become a conflict during the refresh, so it is refused now;
/// one inside an entry is left to [`Pull::check_choices_are_conflicts`],
/// which judges it against the refreshed status. The status read here
/// may be stale, which only lets more through: a conflict it already
/// lists is never refused.
fn refuse_untracked_choices(
    tracked: &TrackedSet,
    status: &SyncStatus,
    req: &ApplyRequest,
    roots: &Roots,
) -> Result<()> {
    for path in req.take_remote.iter().chain(req.keep_local.iter()) {
        let path = normalize_target(path);
        if tracked.entry_for(&path).is_some() {
            continue;
        }
        let located = |branch_path: &String| roots.locate(branch_path).path() == Some(&path);
        let known = status
            .conflicts
            .iter()
            .any(|conflict| located(&conflict.branch_path))
            || status
                .resolutions
                .iter()
                .any(|(branch_path, _)| located(branch_path));
        if !known {
            bail!(
                "{} is not a conflict: no tracked entry covers it; `mise dot conflicts` lists the conflicts",
                display_path(&path)
            );
        }
    }
    Ok(())
}

/// The checkpoint that protects what a pull replaces could not be taken.
pub(crate) const COULD_NOT_SAVE: &str = "could not save the files here before writing incoming changes; nothing was applied. Fix the problem reported above, then run `mise dot pull` again";

/// How often one pull plans before it gives up on files that keep changing.
const MAX_PLANS: usize = 3;

/// How one plan of a pull ended.
enum Attempt {
    Done(ApplyOutcome),
    /// Nothing was written: the plan no longer matched local history.
    Stale(StalePlan),
}

/// Applies incoming changes, planning again when local history moved under the
/// plan.
///
/// **A pull's own protective checkpoint can make its plan stale.** Starting
/// the operation saves every unsaved edit, also those in files the pull does
/// not write. A plan made before that would drop them from the merged history,
/// so it is never applied. The file can change before every pull (a shell
/// history that records the pull itself), so running the command again met the
/// same refusal each time. The next plan is made on top of that checkpoint,
/// under the same operation.
pub(crate) async fn apply_locked_with_scope(
    store: &Store,
    tracked: &TrackedSet,
    req: &ApplyRequest,
    mut operation_scope: Option<OperationScope>,
) -> Result<ApplyOutcome> {
    let mut shown = None;
    for plan in 1..=MAX_PLANS {
        let replanning = plan > 1;
        let attempt = apply_once(
            store,
            tracked,
            req,
            &mut operation_scope,
            replanning,
            &mut shown,
        )
        .await;
        let result = match attempt {
            Ok(Attempt::Stale(stale)) if plan < MAX_PLANS => {
                if !req.automatic {
                    info!("history: {stale} changed while this pull was planned; planning again");
                }
                continue;
            }
            Ok(Attempt::Stale(stale)) => Err(jdx_err::err!(
                "{stale} kept changing while this pull was planned; nothing was applied. Close the program that writes there, then run `mise dot pull` again"
            )),
            Ok(Attempt::Done(outcome)) => Ok(outcome),
            Err(error) => Err(error),
        };
        // A later plan that ended without a transaction (a conflict, a held
        // path, files that keep changing) leaves the operation of the first
        // one open.
        if replanning && let Some(scope) = operation_scope.take() {
            scope.finish(
                result.as_ref().err().map(|error| format!("{error:#}")),
                Some(Summary {
                    message: Some("history changed while planning; nothing was applied".into()),
                }),
            );
        }
        return result;
    }
    unreachable!("the last plan always returns")
}

/// Plans and applies once. A stale plan leaves its operation in
/// `operation_scope` for the next one; `shown` is the plan printed last.
async fn apply_once(
    store: &Store,
    tracked: &TrackedSet,
    req: &ApplyRequest,
    operation_scope: &mut Option<OperationScope>,
    replanning: bool,
    shown: &mut Option<Vec<PlanEntry>>,
) -> Result<Attempt> {
    if !req.paths.is_empty() {
        bail!("partial pulls are not supported: apply the complete setup without PATH arguments");
    }
    // A pull deletes, and a rule it could not compile is a path it would
    // wrongly believe is selected here.
    tracked.refuse_unusable_exclusions()?;
    let repo = store
        .repo()
        .ok_or_else(|| jdx_err::err!("applying requires git"))?;
    let state_dir = store.state_dir();
    if operation_scope.is_none() && !req.dry_run {
        crate::history::scope::recover_before_planning(store, tracked)?;
    }
    let planned_head = repo.ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF)?;
    let incoming = run::incoming_tracking(repo, tracked)?;
    let tracked = &incoming;
    // Metadata changes must advance the same complete Git tree after live
    // application. They cannot be reduced to this machine's selected paths.
    let mut inventory_tree = run::incoming_repository_tree(repo, tracked)?;
    let mut status = run::read_status(state_dir)?;
    // A choice to keep a live file over an adoption stands only while this
    // machine has no history of its own: afterwards the file is a conflict
    // again, never silently given the repository's version.
    if planned_head.is_some() {
        status.resolutions.retain(|_, choice| !choice.keep_live);
    }
    refuse_untracked_choices(tracked, &status, req, &Roots::current())?;
    if req.automatic && status.application_failure.is_some() {
        return Ok(Attempt::Done(ApplyOutcome {
            held: status.pending_applications.len().max(1),
            ..Default::default()
        }));
    }
    run::refresh_with_interaction(
        store,
        tracked,
        &mut status,
        !req.automatic && console::user_attended_stderr(),
    )?;
    let pull = Pull {
        store,
        repo,
        tracked,
        req,
        roots: Roots::current(),
        state_dir,
        planned_head,
    };
    let mut decisions = pull.decisions(&status);

    let mut sync_state = state::load(repo)?;
    pull.record_resolutions(&mut status, &mut decisions)?;
    pull.check_choices_are_conflicts(&status, &decisions)?;
    run::refresh(store, tracked, &mut status)?;
    if !req.dry_run {
        run::write_status(state_dir, &status)?;
    }
    if !status.conflicts.is_empty() {
        return pull
            .pause_for_conflicts(&status, &decisions)
            .map(Attempt::Done);
    }

    if let Some(tree) = &inventory_tree {
        inventory_tree = Some(pull.overlay_resolutions(&status, tree)?);
    }

    // the write set
    let mut directories = pull.plan_directories(&status, inventory_tree.as_deref())?;
    let steps = pull.plan_steps(&status)?;
    let skipped = pull.skipped_paths(&status);
    let fresh_adoption = pull.planned_head.is_none() && status.upstream_commit.is_some();
    if steps.is_empty() && !fresh_adoption && inventory_tree.is_none() {
        if !req.dry_run && !req.automatic {
            status.application_failure = None;
            run::write_status(state_dir, &status)?;
        }
        if !req.automatic {
            for (path, reason) in &skipped {
                info!("history: {} skipped: {reason}", display_path(path));
            }
            info!("history: nothing to apply");
        }
        return Ok(Attempt::Done(ApplyOutcome {
            plan: skipped
                .iter()
                .map(|(path, reason)| {
                    PlanEntry::new(path, PlanAction::Skipped, "setup").because(reason)
                })
                .collect(),
            ..Default::default()
        }));
    }

    let holds = pull.find_holds(&status, &steps)?;
    // One unsafe path holds the complete batch; there is no partial apply.
    let (ready, held): (Vec<&Step>, Vec<&Step>) = if holds.is_empty() {
        (steps.iter().collect(), vec![])
    } else {
        (vec![], steps.iter().collect())
    };
    if held.is_empty()
        && let Some(tree) = &inventory_tree
    {
        inventory_tree = Some(pull.overlay_ready(&status, tree, &ready)?);
    }

    // the plan
    let plan = Plan {
        ready: &ready,
        held: &held,
        holds: &holds,
        directories: &directories,
        skipped: &skipped,
    };
    let entries = plan.entries();
    if !req.automatic && !req.json && shown.as_ref() != Some(&entries) {
        plan_table(&entries).print()?;
        *shown = Some(entries.clone());
    }
    if req.dry_run {
        if !req.plan_only && !req.json {
            miseprintln!("history: dry run; nothing was changed");
        }
        return Ok(Attempt::Done(ApplyOutcome {
            plan: entries,
            ..Default::default()
        }));
    }
    if ready.is_empty() && !((fresh_adoption || inventory_tree.is_some()) && held.is_empty()) {
        if req.automatic {
            return Ok(Attempt::Done(ApplyOutcome {
                held: held.len(),
                ..Default::default()
            }));
        }
        bail!("nothing can be applied until the held paths are decided");
    }

    // the transaction
    let reload = crate::history::config::reload_commands()?;
    let scope = if let Some(scope) = operation_scope.take() {
        // The files this plan replaces may have changed since the first
        // checkpoint: protect them as they are now, as a new operation would.
        if replanning && let Err(error) = scope.protect_again() {
            *operation_scope = Some(scope);
            return Err(error);
        }
        scope
    } else if req.automatic {
        OperationScope::begin_automatic_apply().await?
    } else {
        OperationScope::begin_kind(OperationKind::Apply, "dotfiles pull", false).await?
    };
    scope.with_operation(|op| {
        op.applied = status.upstream_commit.clone();
    });
    let application_head = repo.ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF)?;
    let mut applying = Applying {
        pull: &pull,
        scope,
        upstream_commit: status.upstream_commit.clone(),
        ready: &ready,
        directories: &mut directories,
        inventory_tree: &inventory_tree,
        fresh_adoption,
        application_head,
        sync_state: &mut sync_state,
        reload,
        held: held.len(),
        touched: vec![],
        kept: vec![],
        protected_head: None,
        adopted_head: None,
    };
    match applying.run() {
        Ok(()) => applying.record_success(&mut status).map(Attempt::Done),
        Err(error) => {
            if let Some(stale) = applying.stale_before_first_write(&error) {
                *operation_scope = Some(applying.plan_again(&mut status)?);
                return Ok(Attempt::Stale(stale));
            }
            applying.record_failure(&error, &mut status)?;
            Err(error)
        }
    }
}

/// Fails for a file history cannot save, which a pull therefore never replaces.
fn refuse_unsavable(step: &Step) -> Result<()> {
    std::fs::symlink_metadata(&step.path)
        .map_err(|err| err.to_string())
        .and_then(|meta| crate::history::tracked::classify_file(&meta))
        .map(drop)
        .map_err(|reason| unsavable(step, &reason))
}

fn unsavable(step: &Step, reason: &str) -> jdx_err::Report {
    jdx_err::err!(
        "could not save this machine's version of {} before replacing it ({reason}); nothing was written. Move it aside and pull again",
        display_path(&step.path)
    )
}

fn audit_incoming_history(repo: &crate::history::shadow::HistoryRepo, head: &str) -> Result<()> {
    if mise_settings::Settings::get()
        .history
        .allow_plaintext_history
    {
        return Ok(());
    }
    super::files::audit_history(repo, head, &Default::default())
}

fn recover_step(repo: &crate::history::shadow::HistoryRepo, step: &Step) -> Result<bool> {
    let current = live_object(repo, &step.path)?;
    if same_object(&current, &step.before) && live_permissions(&step.path)? == step.before_mode {
        mise_util::file::remove_staged_symlinks(&step.path);
        return Ok(false);
    }
    // replacing a link may stop with the path empty, which is not a deletion
    let lost_link = current.is_none() && mise_util::file::symlink_was_interrupted(&step.path);
    if !lost_link
        && (!same_object(&current, &step.pending.object)
            || live_permissions(&step.path)? != step.desired_mode)
    {
        bail!(
            "{} changed during recovery; left untouched",
            display_path(&step.path)
        );
    }
    match &step.before {
        Some((mode, oid)) => {
            #[cfg(unix)]
            let bits = {
                use std::os::unix::fs::PermissionsExt;
                step.permissions.as_ref().map(|p| p.mode() & 0o777)
            };
            #[cfg(not(unix))]
            let bits = None;
            replay::write_path_with_mode(repo, &step.path, mode, oid, bits)?;
        }
        None => replay::remove(&step.path)?,
    }
    mise_util::file::remove_staged_symlinks(&step.path);
    if !step.path.is_symlink()
        && let Some(permissions) = &step.permissions
    {
        std::fs::set_permissions(&step.path, permissions.clone())?;
    }
    Ok(true)
}

/// Why a step must wait: unsaved local edits, git changes in a user
/// checkout, an invalid incoming configuration file.
fn hold_reason(
    repo: &crate::history::shadow::HistoryRepo,
    tracked: &TrackedSet,
    step: &Step,
    take_remote: bool,
    staged: &BTreeSet<PathBuf>,
) -> Result<Option<String>> {
    let expected = step.pending.local.clone();
    if saved_object(repo, tracked, &step.path)? != expected {
        return Ok(Some(
            "local saved version changed since planning; run sync again".into(),
        ));
    }
    let live = live_object(repo, &step.path)?;
    let local_head = repo.ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF)?;
    // A live file that already is the incoming version has nothing for the
    // write to lose: a fresh adoption of files this machine already has,
    // or an apply interrupted after its write but before it was recorded.
    // Outside an adoption its mode must match too, or the write changes it.
    let already_incoming = same_object(&live, &step.pending.object)
        && (local_head.is_none() || live_permissions(&step.path)? == step.desired_mode);
    let expected_mode = saved_permissions(
        repo,
        local_head.as_deref(),
        &step.pending.branch_path,
        expected.as_ref(),
        &step.path,
    )?;
    if !take_remote
        && (!same_object(&live, &expected) || live_permissions(&step.path)? != expected_mode)
        && !already_incoming
    {
        return Ok(Some(
            "local file changed since planning; save or resolve it first".into(),
        ));
    }
    // an incoming configuration file must at least parse, unless it is
    // kept as it is here and never written
    if step.pending.configuration
        && !step.keep
        && step.path.extension().is_some_and(|ext| ext == "toml")
        && let Some((_, oid)) = &step.pending.object
    {
        let bytes = repo.cat_object(oid)?;
        if let Err(err) = toml::from_str::<toml::Value>(&String::from_utf8_lossy(&bytes)) {
            return Ok(Some(format!("invalid merge: {err}")));
        }
    }
    if !step.exists {
        return Ok(None);
    }
    // a directory is never replaced by a file from the repository
    if step.path.is_dir() && !step.path.is_symlink() {
        return Ok(Some(
            "needs decision: a directory stands where the repository has a file; move it away first"
                .into(),
        ));
    }
    // Saved/live comparison above is authoritative; preserve staged changes
    // independently, without consulting a machine's old application cache.
    if has_staged_changes(staged, &step.path) {
        return Ok(Some("needs decision: staged git changes".into()));
    }
    Ok(None)
}

pub(super) fn permissions_at(
    repo: &crate::history::shadow::HistoryRepo,
    commit: Option<&str>,
    path: &str,
    object: Option<&Object>,
) -> Result<Option<u32>> {
    Ok(commit
        .map(|head| crate::history::manifest::Manifest::read(repo, head))
        .transpose()?
        .flatten()
        .unwrap_or_default()
        .file_permissions(path, object))
}

/// The mode this machine saved for `local`.
///
/// A manifest records permissions only for enrolled streams. Saving an
/// incoming file before the pull enrolls it still records the live mode on
/// this machine, and that is the saved mode `--keep-local` compares.
pub(super) fn saved_permissions(
    repo: &crate::history::shadow::HistoryRepo,
    commit: Option<&str>,
    branch_path: &str,
    object: Option<&Object>,
    local: &Path,
) -> Result<Option<u32>> {
    let manifest = commit
        .map(|head| crate::history::manifest::Manifest::read(repo, head))
        .transpose()?
        .flatten()
        .unwrap_or_default();
    if !cfg!(unix) || manifest.owns_stream(branch_path) {
        return Ok(manifest.file_permissions(branch_path, object));
    }
    let Some(commit) = commit else {
        return Ok(manifest.file_permissions(branch_path, object));
    };
    // The repository lives at `<state>/history/repo.git`.
    let state_dir = repo
        .dir()
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| repo.dir());
    let display = display_path(local);
    let index = crate::history::store::load_index_in(state_dir)?;
    if let Some(line) = index
        .entries
        .iter()
        .rev()
        .find(|entry| entry.commit == commit)
        && let Some(checkpoint) = crate::history::store::read_meta_cache_in(state_dir, &line.uuid)?
        && let Some(bits) = checkpoint.tree.modes.get(&display)
    {
        return Ok(Some(*bits));
    }
    Ok(manifest.file_permissions(branch_path, object))
}

pub(super) fn live_permissions(path: &Path) -> Result<Option<u32>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => Ok(Some(meta.permissions().mode() & 0o777)),
            Ok(_) => Ok(None),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(None)
    }
}

/// The live side of a path cannot stand in for a shared object. The file is
/// the problem, not the machinery, so a blanket resolution may hold just this
/// path; every other failure is the repository's and must stop the pass.
#[derive(Debug)]
pub(super) struct UnusableLive(String);

impl std::fmt::Display for UnusableLive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnusableLive {}

/// The plan no longer matches local history, found before anything was
/// written: planning again is the whole remedy. Holds the files that changed.
#[derive(Clone, Debug)]
struct StalePlan(Vec<String>);

impl std::fmt::Display for StalePlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const NAMED: usize = 3;
        if self.0.is_empty() {
            return f.write_str("the saved setup");
        }
        f.write_str(&self.0[..self.0.len().min(NAMED)].join(", "))?;
        match self.0.len().saturating_sub(NAMED) {
            0 => Ok(()),
            more => write!(f, " and {more} more"),
        }
    }
}

impl std::error::Error for StalePlan {}

fn stale(changed: Vec<String>) -> jdx_err::Report {
    jdx_err::Report::new(StalePlan(changed))
}

/// A stale plan, naming what differs between the history it was made for and
/// the one found.
fn stale_between(repo: &HistoryRepo, planned: &str, found: &str) -> Result<jdx_err::Report> {
    let changes = crate::history::checkpoint::changes_between(repo, planned, found)?;
    Ok(stale(
        [changes.added, changes.modified, changes.removed].concat(),
    ))
}

/// Each of these names the path, because a blanket resolution repeats the
/// reason it could not decide one and by then the path is all it still has.
fn unusable(path: &Path, what: impl std::fmt::Display) -> jdx_err::Report {
    jdx_err::Report::new(UnusableLive(format!("{} {what}", display_path(path))))
}

/// Whether a live file read stands for a recorded object. NTFS has no
/// executable bit, so off Unix a file always reads back as `100644`: like
/// Git's `core.fileMode = false`, the bit is ignored when comparing there.
pub(super) fn same_object(live: &Option<Object>, recorded: &Option<Object>) -> bool {
    same_object_with(live, recorded, cfg!(not(unix)))
}

fn same_object_with(
    live: &Option<Object>,
    recorded: &Option<Object>,
    ignore_exec_bit: bool,
) -> bool {
    match (live, recorded) {
        (Some((lm, lo)), Some((rm, ro))) if ignore_exec_bit => {
            lo == ro && (lm == rm || (is_plain_file(lm) && is_plain_file(rm)))
        }
        _ => live == recorded,
    }
}

#[cfg(test)]
mod exec_bit_tests {
    use super::same_object_with;

    #[test]
    fn exec_bit_ignored_only_when_asked() {
        let a = Some(("100755".to_string(), "abc".to_string()));
        let b = Some(("100644".to_string(), "abc".to_string()));
        let c = Some(("100644".to_string(), "def".to_string()));
        assert!(same_object_with(&a, &b, true));
        assert!(!same_object_with(&a, &b, false));
        assert!(!same_object_with(&a, &c, true));
    }
}

fn is_plain_file(mode: &str) -> bool {
    matches!(mode, "100644" | "100755")
}

pub(crate) fn live_object(
    repo: &crate::history::shadow::HistoryRepo,
    path: &Path,
) -> Result<Option<Object>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(unusable(path, format_args!("cannot be read: {err}"))),
    };
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path)
            .map_err(|err| unusable(path, format_args!("cannot be read: {err}")))?;
        return Ok(Some((
            "120000".into(),
            repo.transient_blob_id(crate::history::shadow::path_bytes(&target).as_ref())?,
        )));
    }
    if !meta.is_file() {
        return Err(unusable(path, "is not a regular file or symlink"));
    }
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    let contents =
        std::fs::read(path).map_err(|err| unusable(path, format_args!("cannot be read: {err}")))?;
    Ok(Some((
        if executable { "100755" } else { "100644" }.into(),
        repo.transient_blob_id(&contents)?,
    )))
}

fn saved_object(
    repo: &crate::history::shadow::HistoryRepo,
    tracked: &TrackedSet,
    path: &Path,
) -> Result<Option<Object>> {
    let Some(head) = repo.ref_oid(crate::history::shadow::HistoryRepo::HISTORY_REF)? else {
        return Ok(None);
    };
    let Some(entry) = tracked.entry_for(path) else {
        return Ok(None);
    };
    // the saved side as planning read it: see `super::share::current`
    let stream = entry.tree_path(&entry.path)?;
    let held = crate::history::held::Held::load(repo)?;
    if !held.always_holds(&stream)
        && !held.holds(&stream, repo.object_at(&head, &stream)?.as_ref())
        && let Some(live) = super::share::usable_live(repo, path)?
    {
        return Ok(live);
    }
    repo.restored_object_at(&head, &entry.tree_path(path)?)
}

/// Read each containing checkout's index once per preflight, not once per
/// incoming file. Never retain this observation across subsequent validation.
pub(super) fn staged_paths<'a>(paths: impl Iterator<Item = &'a Path>) -> Result<BTreeSet<PathBuf>> {
    let roots: BTreeSet<_> = paths
        .filter_map(|path| {
            path.ancestors()
                .find(|dir| dir.join(".git").exists())
                .map(Path::to_path_buf)
        })
        .collect();
    let mut staged = BTreeSet::new();
    if roots.is_empty() {
        return Ok(staged);
    }
    let Some(git) = mise_util::git::plumbing_binary() else {
        bail!("cannot check staged changes: git is unavailable");
    };
    for root in roots {
        let mut command = std::process::Command::new(git);
        mise_util::git::sanitize_git_command(&mut command);
        let output = command
            .arg("-C")
            .arg(&root)
            .args([
                "-c",
                "core.fsmonitor=false",
                "diff",
                "--cached",
                "--name-only",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--",
            ])
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(std::process::Stdio::null())
            .output()?;
        if !output.status.success() {
            bail!(
                "cannot check staged changes in {}: {}",
                display_path(&root),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        for name in output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
        {
            #[cfg(unix)]
            let relative = {
                use std::os::unix::ffi::OsStrExt;
                PathBuf::from(std::ffi::OsStr::from_bytes(name))
            };
            #[cfg(not(unix))]
            let relative = PathBuf::from(std::str::from_utf8(name)?);
            staged.insert(normalize_target(&root.join(relative)));
        }
    }
    Ok(staged)
}

pub(super) fn has_staged_changes(staged: &BTreeSet<PathBuf>, path: &Path) -> bool {
    staged
        .range(path.to_path_buf()..)
        .next()
        .is_some_and(|entry| entry.starts_with(path))
}

/// The conflicts as rows for `mise dot status`.
pub fn describe_conflicts(conflicts: &[Conflict]) -> Vec<(String, String)> {
    let roots = Roots::current();
    conflicts
        .iter()
        .map(|conflict| {
            let path = roots
                .locate(&conflict.branch_path)
                .path()
                .map(display_path)
                .unwrap_or_else(|| conflict.branch_path.clone());
            (path, conflict.kind.describe().to_string())
        })
        .collect()
}

pub fn resolution_advice(path: &str, reason: &str) -> String {
    if reason == super::reconcile::ConflictKind::Repository.describe() {
        "inspect the validation error, reconcile the repository with Git, then run `mise dot sync`"
            .into()
    } else if reason == super::reconcile::ConflictKind::UnusableLive.describe() {
        // Neither side of the repository is in question, so neither
        // resolution can be applied: the path itself is what has to change.
        format!(
            "move {path} away or make it a readable file, then run `mise dot pull`; --take-remote and --keep-local cannot decide it"
        )
    } else if reason == super::reconcile::ConflictKind::InvalidIncoming.describe() {
        // The setup is validated as a whole, so taking the repository's
        // version of any member leaves it as invalid as before.
        format!(
            "`mise dot status` shows the error; fix it on the machine that saved it and run `mise dot sync`. --take-remote cannot apply an invalid setup; `mise dot pull --keep-local {path}` keeps this machine's version if {path} is the cause"
        )
    } else {
        format!(
            "inspect with `mise dot conflicts {path}`; resolve with `mise dot pull --take-remote {path}` or `mise dot pull --keep-local {path}`"
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_choice_outside_every_tracked_entry_is_refused_before_the_refresh() {
        use crate::history::tracked::{Policy, TrackedEntry, TrackedSet};
        use std::path::PathBuf;
        let temp = tempfile::tempdir().unwrap();
        let root = crate::history::tracked::normalize_target(&temp.path().join(".pi"));
        let mut tracked = TrackedSet::default();
        tracked.push(TrackedEntry::new(
            root.clone(),
            "track",
            Policy::for_mode(crate::files::FileMode::Track),
        ));
        let status = super::SyncStatus::default();
        let roots = super::Roots::current();
        let request = |keep_local: PathBuf| super::ApplyRequest {
            keep_local: vec![keep_local],
            ..super::ApplyRequest::automatic()
        };
        // inside an entry: left to the check against the refreshed status
        super::refuse_untracked_choices(
            &tracked,
            &status,
            &request(root.join("agent-notes")),
            &roots,
        )
        .unwrap();
        // a mistyped path no entry covers is refused at once
        let typo = temp.path().join("pi/agent-notes");
        let err = super::refuse_untracked_choices(&tracked, &status, &request(typo), &roots)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not a conflict"), "{err}");
        assert!(err.contains("no tracked entry covers it"), "{err}");
    }

    #[test]
    fn staged_lookup_batches_checkouts_and_preserves_filename_boundaries() -> jdx_err::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = crate::history::tracked::normalize_target(temp.path());
        let git = mise_util::git::plumbing_binary().expect("git is required for history tests");
        let run = |args: &[&str]| -> jdx_err::Result<()> {
            let mut command = std::process::Command::new(git);
            mise_util::git::sanitize_git_command(&mut command);
            let output = command.arg("-C").arg(&root).args(args).output()?;
            jdx_err::ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        };
        run(&["init", "--quiet"])?;
        std::fs::create_dir(root.join("configs"))?;
        let staged_file = root.join("configs/with spaces");
        let untracked = root.join("configs/untracked");
        std::fs::write(&staged_file, "staged")?;
        std::fs::write(&untracked, "not staged")?;
        run(&["add", "--", "configs/with spaces"])?;
        #[cfg(unix)]
        {
            std::fs::write(root.join("configs/with\nnewline"), "staged")?;
            run(&["add", "--", "configs/with\nnewline"])?;
        }
        let paths = [&staged_file, &untracked];
        let staged = super::staged_paths(paths.into_iter().map(|path| path.as_path()))?;
        assert!(super::has_staged_changes(&staged, &staged_file));
        assert!(super::has_staged_changes(&staged, &root.join("configs")));
        assert!(!super::has_staged_changes(&staged, &untracked));
        #[cfg(unix)]
        assert!(staged.contains(&root.join("configs/with\nnewline")));
        // A fresh validation must observe changes to the index.
        run(&["rm", "--cached", "--", "configs/with spaces"])?;
        let staged = super::staged_paths(std::iter::once(staged_file.as_path()))?;
        assert!(!super::has_staged_changes(&staged, &staged_file));
        Ok(())
    }

    use super::*;
    use crate::history::shadow::HistoryRepo;

    #[test]
    fn recovery_restores_preimage_but_preserves_concurrent_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = HistoryRepo::open_or_init_in(dir.path())?.expect("git available");
        let path = dir.path().join("config");
        std::fs::write(&path, "before")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        let step = Step {
            before_mode: live_permissions(&path)?,
            desired_mode: cfg!(unix).then_some(0o644),
            keep: false,
            before: live_object(&repo, &path)?,
            permissions: Some(std::fs::metadata(&path)?.permissions()),
            path: path.clone(),
            group: "setup".into(),
            exists: true,
            pending: PendingApplication {
                branch_path: "home/config".into(),
                object: Some(("100644".into(), repo.hash_blob(b"incoming")?)),
                configuration: false,
                next: Default::default(),
                local: None,
            },
        };
        let (mode, oid) = step.pending.object.as_ref().unwrap();
        replay::write_path_with_mode(&repo, &path, mode, oid, step.desired_mode)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400))?;
            assert!(recover_step(&repo, &step).is_err());
            assert_eq!(std::fs::read_to_string(&path)?, "incoming");
            assert_eq!(live_permissions(&path)?, Some(0o400));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        }
        recover_step(&repo, &step)?;
        assert_eq!(std::fs::read_to_string(&path)?, "before");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path)?.permissions().mode() & 0o777,
                0o600
            );
        }
        // Recovery is idempotent after an earlier successful attempt.
        recover_step(&repo, &step)?;
        std::fs::write(&path, "concurrent edit")?;
        assert!(recover_step(&repo, &step).is_err());
        assert_eq!(std::fs::read_to_string(&path)?, "concurrent edit");
        Ok(())
    }
}
