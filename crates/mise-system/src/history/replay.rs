//! Selective rollback and undo: returning tracked paths to the version a
//! checkpoint holds, with the previous state saved first.
//!
//! One engine serves both spellings. Path-first `rollback <path>…` picks,
//! per path, the newest checkpoint whose captured content differs from the
//! working tree (other files' checkpoints are never candidates);
//! checkpoint-first `rollback --to <ref> --all` selects everything that
//! checkpoint covers. `undo` restores exactly the paths an earlier
//! operation touched from the protective checkpoint it took, never a whole
//! snapshot, so unrelated work done since is preserved.
//!
//! Application is a recoverable transaction, not a filesystem-atomic one:
//! the complete write set is planned and its preimages captured first, the
//! pending record names the operation before anything is written, files are
//! written one at a time, and reload hooks run only after everything
//! succeeded.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use jdx_err::{Result, bail};

use super::checkpoint::Store;
use super::journal;
use super::scope::OperationScope;
use super::shadow::HistoryRepo;
use super::store::{Checkpoint, Entry, OperationKind, OperationSource, OperationStatus, Summary};
use super::tracked::{
    TrackedSet, display_to_tree_path, normalize, normalize_target, tree_path_to_display,
};
use mise_ui::prompt;
use mise_ui::table::MiseTable;
use mise_util::file::{self, display_path};

/// How many times the protective capture is retaken when files keep
/// changing while the plan is verified.
const VERIFY_ROUNDS: usize = 3;

pub struct RollbackRequest {
    /// Paths to roll back; empty with `all` = everything the checkpoint covers.
    pub paths: Vec<PathBuf>,
    /// The checkpoint to roll back to; per path, the newest differing one
    /// when absent.
    pub to: Option<String>,
    pub all: bool,
    pub dry_run: bool,
    pub yes: bool,
    pub force: bool,
}

pub struct UndoRequest {
    /// The operation to undo; the newest not yet undone when absent.
    pub reference: Option<String>,
    pub dry_run: bool,
    pub yes: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Write { mode: String, oid: String },
    Delete,
    RemoveEmptyDirectory,
    Unchanged,
    Skip(String),
    Conflict(String),
}

impl Action {
    fn label(&self) -> String {
        match self {
            Self::Write { .. } => "write".into(),
            Self::Delete => "delete".into(),
            Self::RemoveEmptyDirectory => "remove if empty".into(),
            Self::Unchanged => "unchanged".into(),
            Self::Skip(reason) => format!("skip: {reason}"),
            Self::Conflict(reason) => format!("conflict: {reason}"),
        }
    }

    fn mutates(&self) -> bool {
        matches!(
            self,
            Self::Write { .. } | Self::Delete | Self::RemoveEmptyDirectory
        )
    }
}

#[derive(Clone, Debug)]
struct Step {
    path: PathBuf,
    tree_path: String,
    action: Action,
    from: String,
    to: String,
    /// The permission bits the checkpoint recorded for the file (only
    /// modes git cannot express, `0600` say), and for the directories
    /// above it.
    bits: Option<u32>,
    dir_bits: Vec<(PathBuf, u32)>,
}

/// One checkpoint and the paths to take from it.
struct Target {
    entry: Entry,
    paths: Vec<PathBuf>,
}

pub async fn rollback(req: RollbackRequest) -> Result<()> {
    ensure_enabled()?;
    if req.all && !req.paths.is_empty() {
        bail!("choose explicit paths or `--all`, not both");
    }
    if req.paths.is_empty() && !(req.to.is_some() && req.all) {
        bail!(
            "name the paths to roll back, or `--to <ref> --all` for everything the checkpoint covers"
        );
    }
    if req.to.is_none() && req.all {
        bail!("`--all` needs `--to <ref>`");
    }
    let (store, tracked, entries) = crate::history::open().await?;
    // A rollback writes and removes live files, so it does not run on a
    // rule set that could not be fully built.
    tracked.refuse_unusable_exclusions()?;
    let repo = store
        .repo()
        .ok_or_else(|| jdx_err::err!("rolling back requires git"))?;
    let live = live_tree(repo, &tracked)?;
    let paths: Vec<PathBuf> = req
        .paths
        .iter()
        .map(|path| normalize_target(path))
        .collect();
    for path in &paths {
        if tracked.entry_for(path).is_none() {
            bail!(
                "{} is not tracked; `mise dot paths` lists what is",
                display_path(path)
            );
        }
        // a repository found inside a tracked directory is skipped by
        // every capture, so a rollback has nothing to put back there and
        // says so rather than quietly doing nothing
        if let Some(repository) = nested_repository_at_or_above(&tracked, path) {
            // the target may be the repository itself, and "X is inside
            // X" is not a sentence that helps anyone
            if repository == *path {
                warn!(
                    "history: {} is {}",
                    display_path(path),
                    super::tracked::NESTED_REPOSITORY_REASON
                );
            } else {
                warn!(
                    "history: {} is inside {}, {}",
                    display_path(path),
                    display_path(&repository),
                    super::tracked::NESTED_REPOSITORY_REASON
                );
            }
        }
    }
    let targets = match &req.to {
        Some(reference) => {
            let entry = crate::history::resolve(
                reference,
                &entries,
                (paths.len() == 1)
                    .then(|| display_path(&paths[0]))
                    .as_deref(),
            )?;
            refuse_unusable(&entry)?;
            let paths = if req.all {
                covered_paths(&entry.checkpoint)
            } else {
                paths.clone()
            };
            vec![Target { entry, paths }]
        }
        None => {
            let mut by_id: BTreeMap<u64, Target> = BTreeMap::new();
            for path in &paths {
                let Some(entry) = newest_differing(repo, &entries, &live, path, &tracked.local)?
                else {
                    info!(
                        "history: {} has no saved version that differs from the working tree",
                        display_path(path)
                    );
                    continue;
                };
                refuse_unusable(&entry)?;
                by_id
                    .entry(entry.id)
                    .or_insert_with(|| Target {
                        entry: entry.clone(),
                        paths: vec![],
                    })
                    .paths
                    .push(path.clone());
            }
            by_id.into_values().collect()
        }
    };
    if targets.is_empty() {
        info!("history: nothing to roll back");
        return Ok(());
    }
    // Without `--to`, the checkpoint picked is the newest one holding a
    // different version, which is often an unrelated save that only carried
    // that version along. The message names the checkpoint that saved it,
    // the one `mise dot history --path` lists; what is restored is the same.
    let mut versions: BTreeMap<u64, Vec<String>> = BTreeMap::new();
    for target in &targets {
        for path in &target.paths {
            // spelled the way checkpoints record their changes (the portable
            // root, not this machine's HOME), as `history --path` matches them
            let portable = tree_path_to_display(&repository_path(repo, &live, path)?);
            let id = match req.to {
                Some(_) => target.entry.id,
                None => saved_in(
                    entries
                        .iter()
                        .map(|entry| (entry.id, &entry.checkpoint.changes)),
                    target.entry.id,
                    &portable,
                ),
            };
            versions.entry(id).or_default().push(portable);
        }
    }
    let message = format!(
        "rolled back {}",
        versions
            .iter()
            .map(|(id, paths)| format!("{} to checkpoint {id}", paths.join(", ")))
            .collect::<Vec<_>>()
            .join("; ")
    );
    let command = format!(
        "bootstrap dotfiles rollback {}",
        shell_words::join(req.paths.iter().map(display_path))
    );
    let to = targets
        .first()
        .map(|target| target.entry.checkpoint.uuid.clone());
    let sources = sources_of(&targets);
    execute(
        Execution {
            kind: OperationKind::Rollback,
            command,
            targets,
            message,
            to,
            sources,
            undoes: None,
            restore_dirs: BTreeSet::new(),
            restore_modes: BTreeMap::new(),
            dry_run: req.dry_run,
            yes: req.yes,
            force: req.force,
        },
        &store,
        &tracked,
        &entries,
        live,
    )
    .await
}

pub async fn undo(req: UndoRequest) -> Result<()> {
    ensure_enabled()?;
    let (store, tracked, entries) = crate::history::open().await?;
    let repo = store
        .repo()
        .ok_or_else(|| jdx_err::err!("undoing requires git"))?;
    let live = live_tree(repo, &tracked)?;
    // an operation counts as undone only when an undo actually changed
    // something for it: a declined or failed undo that touched nothing
    // leaves the original next in line
    // an operation counts as undone while an undo that changed something
    // points at it; undoing that undo puts its target back in line
    let mut undone: BTreeSet<String> = BTreeSet::new();
    let mut undoes_of: BTreeMap<String, String> = BTreeMap::new();
    for entry in &entries {
        let Some(op) = entry.checkpoint.operation.as_ref() else {
            continue;
        };
        let Some(target) = op.undoes.clone() else {
            continue;
        };
        if op.affected.is_empty() {
            continue;
        }
        undone.insert(target.clone());
        if let Some(reinstated) = undoes_of.get(&target) {
            undone.remove(reinstated);
        }
        undoes_of.insert(entry.checkpoint.uuid.clone(), target);
    }
    let operation = match &req.reference {
        Some(reference) => crate::history::resolve(reference, &entries, None)?,
        None => entries
            .iter()
            .rev()
            .find(|entry| {
                entry.checkpoint.operation.as_ref().is_some_and(|op| {
                    op.status != OperationStatus::Pending
                        && op.before.is_some()
                        && !op.affected.is_empty()
                }) && !undone.contains(&entry.checkpoint.uuid)
            })
            .cloned()
            .ok_or_else(|| jdx_err::err!("nothing to undo: no tracked-file operation is left"))?,
    };
    let Some(op) = operation.checkpoint.operation.clone() else {
        bail!("checkpoint {} is not an operation", operation.id);
    };
    // Undo restores tracked files only, never package or service state.
    if op.status == OperationStatus::Pending {
        bail!(
            "checkpoint {} is still running or was interrupted; nothing to undo",
            operation.id
        );
    }
    if op.status == OperationStatus::Failed && !op.affected.is_empty() {
        info!(
            "history: operation {} failed midway; reversing the {} path(s) it changed",
            operation.id,
            op.affected.len()
        );
    }
    let Some(before_uuid) = &op.before else {
        bail!(
            "checkpoint {} has no protective checkpoint to undo from",
            operation.id
        );
    };
    let Some(before) = entries
        .iter()
        .find(|entry| &entry.checkpoint.uuid == before_uuid)
        .cloned()
    else {
        bail!(
            "checkpoint {} is unavailable; cannot find the state before operation {}",
            before_uuid,
            operation.id
        );
    };
    if op.affected.is_empty() {
        info!("history: operation {} touched nothing", operation.id);
        return Ok(());
    }
    let paths: Vec<PathBuf> = op
        .affected
        .iter()
        .map(|path| normalize_target(Path::new(path)))
        .collect();
    let message = format!(
        "undid {} {} ({})",
        op.kind.as_str(),
        operation.id,
        op.affected.join(", ")
    );
    let restore_dirs: BTreeSet<PathBuf> = op
        .directories
        .iter()
        .map(|path| normalize_target(Path::new(path)))
        .collect();
    let targets = vec![Target {
        entry: before.clone(),
        paths,
    }];
    let sources = sources_of(&targets);
    execute(
        Execution {
            kind: OperationKind::Undo,
            command: format!("bootstrap dotfiles undo {}", operation.id),
            targets,
            message,
            to: Some(before.checkpoint.uuid.clone()),
            sources,
            undoes: Some(operation.checkpoint.uuid.clone()),
            restore_dirs,
            restore_modes: op.directory_modes.clone(),
            dry_run: req.dry_run,
            yes: req.yes,
            // the protective checkpoint is authoritative: whatever the
            // operation replaced, including a type change it forced, is
            // restored exactly
            force: true,
        },
        &store,
        &tracked,
        &entries,
        live,
    )
    .await
}

/// Restoring needs the store, which `history.enabled = false` closes.
fn ensure_enabled() -> Result<()> {
    if !mise_settings::Settings::get().history.enabled {
        bail!("history is disabled (history.enabled = false); nothing can be restored");
    }
    Ok(())
}

struct Execution {
    kind: OperationKind,
    command: String,
    targets: Vec<Target>,
    message: String,
    to: Option<String>,
    sources: Vec<OperationSource>,
    undoes: Option<String>,
    /// Directories to recreate after the plan is applied (an empty directory
    /// an operation replaced leaves no trace in a snapshot).
    restore_dirs: BTreeSet<PathBuf>,
    restore_modes: BTreeMap<String, u32>,
    dry_run: bool,
    yes: bool,
    force: bool,
}

fn sources_of(targets: &[Target]) -> Vec<OperationSource> {
    targets
        .iter()
        .map(|target| OperationSource {
            checkpoint: target.entry.checkpoint.uuid.clone(),
            paths: target.paths.iter().map(display_path).collect(),
        })
        .collect()
}

async fn execute(
    exec: Execution,
    store: &Store,
    tracked: &TrackedSet,
    entries: &[Entry],
    live: String,
) -> Result<()> {
    let repo = store.repo().expect("checked by the caller");
    let mut steps = plan(repo, &exec, &live, &tracked.local)?;
    print_plan(&steps, &exec, tracked)?;
    if exec.dry_run {
        return Ok(());
    }
    let conflicts: Vec<&Step> = steps
        .iter()
        .filter(|step| matches!(step.action, Action::Conflict(_)))
        .collect();
    if !conflicts.is_empty() {
        // `--force` answers a type change only (and undo already forces);
        // an occupant history never captured stays a conflict whatever is
        // passed, so it is not offered where it would not help
        let type_changes = conflicts.iter().any(
            |step| matches!(&step.action, Action::Conflict(reason) if reason.contains(" became ")),
        );
        let hint = if !exec.force && type_changes {
            "; pass --force to replace a path whose type changed"
        } else {
            ""
        };
        bail!(
            "{} path(s) conflict (see the plan above); resolve them first{hint}",
            conflicts.len()
        );
    }
    // a link to a directory is not the directory: it counts as work left
    let restores = exec
        .restore_dirs
        .iter()
        .filter(|dir| std::fs::symlink_metadata(dir).is_err())
        .count();
    if !steps.iter().any(|step| step.action.mutates()) && restores == 0 {
        info!("history: nothing to do");
        return Ok(());
    }
    // resolved from the trusted layers now, so nothing this operation writes
    // can change which commands run afterwards
    let reload = super::config::reload_commands()?;
    let scope = OperationScope::begin_kind(exec.kind, &exec.command, false).await?;
    scope.with_operation(|op| {
        op.to = exec.to.clone();
        op.sources = exec.sources.clone();
        op.undoes = exec.undoes.clone();
    });
    let result = apply_steps(&scope, repo, store, tracked, &exec, entries, &mut steps).await;
    let (error, summary) = match &result {
        Ok(touched) => {
            scope.promote(touched);
            (
                None,
                Summary {
                    message: Some(exec.message.clone()),
                },
            )
        }
        Err(err) => (
            Some(format!("{err:#}")),
            Summary {
                message: Some(format!("{} failed", exec.message)),
            },
        ),
    };
    let outcome = scope.outcome_id();
    let before = scope.before().map(|(id, _)| id);
    let recorded = scope.finish_recorded(error, Some(summary));
    let touched = result?;
    run_reload(&reload, &touched);
    config_hint(&touched);
    // an operation takes two checkpoints, and only the ones that change a
    // path show up under `mise dot history --path`; naming both accounts
    // for the numbers a listing skips. An outcome that failed to record
    // has no checkpoint to name.
    let recorded = match (outcome.filter(|_| recorded), before) {
        (Some(outcome), Some(before)) => format!(
            "; recorded as checkpoint {outcome}, with checkpoint {before} holding the state before it"
        ),
        (Some(outcome), None) => format!("; recorded as checkpoint {outcome}"),
        _ => String::new(),
    };
    info!("history: {}{recorded}", exec.message);
    Ok(())
}

/// Writes the plan after the protective checkpoint exists and the plan and
/// its preimages are verified against the working tree.
async fn apply_steps(
    scope: &OperationScope,
    repo: &HistoryRepo,
    store: &Store,
    tracked: &TrackedSet,
    exec: &Execution,
    entries: &[Entry],
    steps: &mut Vec<Step>,
) -> Result<Vec<PathBuf>> {
    let _ = (store, entries);
    let mut round = 0;
    let mut live;
    loop {
        round += 1;
        // editors may have written while the prompt was open: re-plan
        live = live_tree(repo, tracked)?;
        let fresh = plan(repo, exec, &live, &tracked.local)?;
        let changed = actionable(&fresh) != actionable(steps);
        if changed {
            *steps = fresh.clone();
            miseprintln!("history: the working tree changed since the plan was shown:");
            print_plan(steps, exec, tracked)?;
            if steps
                .iter()
                .any(|step| matches!(step.action, Action::Conflict(_)))
            {
                bail!("the refreshed plan has conflicts; nothing was changed");
            }
            if !exec.yes && !mise_settings::Settings::get().yes {
                // the plan the caller saw is not the plan that would run, so
                // this is never implied
                if !prompt::confirm_destructive(
                    "history: apply the refreshed plan?",
                    &format!("mise {}", exec.command),
                )? {
                    bail!("declined; nothing was changed");
                }
            }
        }
        // completeness: every path about to be written or deleted that exists
        // now must be captured, as it is now, in the protective checkpoint
        let Some((before_id, _)) = scope.before() else {
            bail!("no protective checkpoint could be taken; nothing was changed");
        };
        let before = store::entry(store, before_id)?;
        let before_tree = before
            .checkpoint
            .tree
            .snapshot
            .clone()
            .ok_or_else(|| jdx_err::err!("the protective checkpoint has no content"))?;
        let mut missing = vec![];
        for step in steps.iter().filter(|step| step.action.mutates()) {
            let Some(current) = repo.restored_object_at(&live, &step.tree_path)? else {
                continue;
            };
            if repo.restored_object_at(&before_tree, &step.tree_path)? != Some(current) {
                missing.push(step.path.clone());
            }
        }
        if missing.is_empty() {
            break;
        }
        if round >= VERIFY_ROUNDS {
            bail!(
                "these paths keep changing while being protected; nothing was changed: {}",
                missing
                    .iter()
                    .map(display_path)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        warn!(
            "history: {} path(s) changed after the protective checkpoint; capturing again",
            missing.len()
        );
        scope.recapture_before(&missing)?;
    }
    // files no checkpoint holds go with a replaced directory and cannot be
    // undone: decide before the first mutation, so an unattended replay
    // without --yes fails with nothing changed instead of part way through
    let approved = approve_directory_removals(
        steps,
        tracked,
        exec.yes || mise_settings::Settings::get().yes,
        &format!("mise {}", exec.command),
    )?;
    let mut touched = vec![];
    // deletions deepest first, then writes shallowest first: a directory is
    // emptied before the file that replaces it is written, and a directory
    // that replaces a file exists before its files are written. Links come
    // last, so that what they point at is there to give them their kind
    let mut ordered: Vec<&Step> = steps.iter().filter(|step| step.action.mutates()).collect();
    ordered.sort_by(|a, b| {
        let rank = |step: &Step| match &step.action {
            Action::Write { mode, .. } if mode == "120000" => 2,
            Action::Write { .. } => 1,
            _ => 0,
        };
        rank(a).cmp(&rank(b)).then_with(|| {
            if rank(a) > 0 {
                a.path.cmp(&b.path)
            } else {
                b.path
                    .components()
                    .count()
                    .cmp(&a.path.components().count())
                    .then_with(|| b.path.cmp(&a.path))
            }
        })
    });
    for step in ordered {
        if matches!(step.action, Action::RemoveEmptyDirectory) {
            // Optional cleanup must never recursively remove contents that
            // were excluded, untracked, or created since the plan was made.
            if !step.path.is_dir() || step.path.is_symlink() {
                continue;
            }
            let bits = directory_mode(&step.path)?;
            let pending =
                journal::begin_changes("history", &display_path(&step.path), [step.path.clone()])?;
            let removed = match std::fs::remove_dir(&step.path) {
                Ok(()) => true,
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotFound
                    ) =>
                {
                    false
                }
                Err(err) => {
                    debug!(
                        "history: leaving optional directory cleanup {}: {err}",
                        display_path(&step.path)
                    );
                    false
                }
            };
            journal::commit_changes(pending);
            if removed {
                let affected = display_path(&step.path);
                scope.with_operation(|op| {
                    op.affected.push(affected.clone());
                    if let Some(bits) = bits {
                        op.directory_modes.insert(affected.clone(), bits);
                    }
                    op.directories.push(affected);
                });
                touched.push(step.path.clone());
            }
            continue;
        }
        // a file created or changed since the verified sample was never
        // protected: stop here; what was already written is recorded below
        // and undo can reverse it
        let expected = repo.restored_object_at(&live, &step.tree_path)?;
        if !same_object(&expected, &current_object(repo, &step.path)?) {
            bail!(
                "{} changed after it was protected; nothing more was changed",
                display_path(&step.path)
            );
        }
        let was_directory = step.path.is_dir() && !step.path.is_symlink();
        let mut empty_dirs = vec![];
        if was_directory && !matches!(&step.action, Action::Write { mode, .. } if mode == "040000")
        {
            // replacing or removing a directory removes everything inside
            // it: a file history would capture must be a step of this plan
            // (else it appeared after protection); a file history never
            // covers goes with it, said out loud; empty subdirectories
            // leave no trace in a snapshot and are recorded for undo
            let inside = directory_contents(&step.path, steps, tracked)?;
            if let Some(stray) = inside.appeared.first() {
                bail!(
                    "{} appeared after {} was protected; nothing more was changed",
                    display_path(stray),
                    display_path(&step.path)
                );
            }
            inside.check_approved(&step.path, &approved)?;
            if !inside.uncovered.is_empty() {
                // only reachable with --force (a type change): say what
                // goes with the directory that no checkpoint holds
                warn!(
                    "history: {} contains files history does not cover; they are removed with it and cannot be undone: {}",
                    display_path(&step.path),
                    inside
                        .uncovered
                        .iter()
                        .map(display_path)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            empty_dirs = inside.empty_dirs;
        }
        // recorded before anything is touched: a write that fails halfway
        // (the old file removed, the new one not written) is still undone
        let affected = display_path(&step.path);
        let directory_modes = if was_directory {
            std::iter::once(&step.path)
                .chain(empty_dirs.iter())
                .map(|dir| Ok((display_path(dir), directory_mode(dir)?)))
                .collect::<Result<Vec<_>>>()?
        } else {
            vec![]
        };
        scope.with_operation(|op| {
            op.affected.push(affected.clone());
            if was_directory {
                op.directories.push(affected.clone());
                op.directories.extend(empty_dirs.iter().map(display_path));
                for (dir, bits) in &directory_modes {
                    if let Some(bits) = bits {
                        op.directory_modes.insert(dir.clone(), *bits);
                    }
                }
            }
        });
        let pending =
            journal::begin_changes("history", &display_path(&step.path), [step.path.clone()])?;
        match &step.action {
            Action::Write { mode, oid } => write_object(repo, step, mode, oid)?,
            Action::Delete => remove(&step.path)?,
            _ => unreachable!("filtered to mutating steps"),
        }
        journal::commit_changes(pending);
        touched.push(step.path.clone());
    }
    for dir in &exec.restore_dirs {
        if dir.is_dir() && !dir.is_symlink() {
            continue;
        }
        if dir.exists() || dir.is_symlink() {
            bail!(
                "{} cannot be recreated as a directory: something else is there now; nothing more was changed",
                display_path(dir)
            );
        }
        if let Some(parent) = dir.parent() {
            file::create_dir_all(parent)?;
        }
        let bits = exec.restore_modes.get(&display_path(dir));
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            let mut builder = builder;
            if let Some(bits) = bits {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(*bits);
            }
            builder
        };
        #[cfg(not(unix))]
        if bits.is_some() {
            debug!("history: recorded directory mode is not restored on this platform");
        }
        // Fail if another process created an occupant; do not chmod or
        // traverse an object that was not created by this operation.
        builder.create(dir)?;
        #[cfg(unix)]
        if let Some(bits) = bits {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(*bits))?;
        }
        if !touched.contains(dir) {
            touched.push(dir.clone());
            let affected = display_path(dir);
            scope.with_operation(|op| op.affected.push(affected.clone()));
        }
    }
    // a link may point at a directory recreated above, or at another link
    retype_links(&touched)?;
    Ok(touched)
}

/// Gives the links among `paths` the kind of what they now point at. Windows
/// decides between a file and a directory link when the link is created.
pub(crate) fn retype_links(paths: &[PathBuf]) -> Result<()> {
    // one link may lead through another that only now gets its kind, so go
    // again while anything changes
    for _ in paths {
        let mut changed = false;
        for path in paths {
            if file::symlink_needs_retype(path) {
                // the link is removed and created again: journaled like any
                // write, so recovery can put it back
                let pending =
                    journal::begin_changes("history", &display_path(path), [path.to_path_buf()])?;
                let target = std::fs::read_link(path).ok();
                let retyped = file::retype_symlink(path);
                // a failure that left the same link is finished with too; anything else
                // found here is not this write's result, so it stays pending
                if retyped.is_ok() || std::fs::read_link(path).ok() == target {
                    journal::commit_changes(pending);
                }
                retyped?;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    Ok(())
}

/// What replacing or removing `dir` would take with it beyond the plan.
#[derive(Default)]
struct DirectoryContents {
    /// Files history would capture that no step accounts for: they
    /// appeared after protection.
    appeared: Vec<PathBuf>,
    /// Files history never covers (excluded, omitted, special, `.git`).
    uncovered: Vec<PathBuf>,
    /// Empty subdirectories, invisible to snapshots.
    empty_dirs: Vec<PathBuf>,
}

impl DirectoryContents {
    fn check_approved(&self, dir: &Path, approved: &[PathBuf]) -> Result<()> {
        if let Some(stray) = self.uncovered.iter().find(|path| !approved.contains(path)) {
            bail!(
                "{} appeared in {} after the removal was confirmed; nothing more was changed",
                display_path(stray),
                display_path(dir)
            );
        }
        Ok(())
    }
}

fn approve_directory_removals(
    steps: &[Step],
    tracked: &TrackedSet,
    yes: bool,
    command: &str,
) -> Result<Vec<PathBuf>> {
    let mut uncovered = vec![];
    // Empty-directory cleanup uses remove_dir, which leaves new files intact.
    for step in steps
        .iter()
        .filter(|step| matches!(step.action, Action::Write { .. } | Action::Delete))
    {
        let replaces_dir = step.path.is_dir()
            && !step.path.is_symlink()
            && !matches!(&step.action, Action::Write { mode, .. } if mode == "040000");
        if replaces_dir {
            uncovered.extend(directory_contents(&step.path, steps, tracked)?.uncovered);
        }
    }
    if !yes
        && !uncovered.is_empty()
        && !prompt::confirm_destructive(
            format!(
                "history: remove files history does not cover and cannot undo ({})?",
                uncovered
                    .iter()
                    .map(display_path)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            command,
        )?
    {
        bail!("declined; nothing was changed");
    }
    Ok(uncovered)
}

fn directory_contents(
    dir: &Path,
    steps: &[Step],
    tracked: &TrackedSet,
) -> Result<DirectoryContents> {
    // only a step that writes or deletes the file accounts for it; a file
    // the plan skips (omitted, not covered) goes with the directory and is
    // said out loud rather than silently removed
    let known: BTreeSet<&Path> = steps
        .iter()
        .filter(|step| step.action.mutates())
        .map(|step| step.path.as_path())
        .collect();
    let skipped: BTreeSet<&Path> = steps
        .iter()
        .filter(|step| !step.action.mutates())
        .map(|step| step.path.as_path())
        .collect();
    let mut out = DirectoryContents::default();
    for entry in walkdir::WalkDir::new(dir).min_depth(1).follow_links(false) {
        let entry = entry?;
        // the walked path itself: a link is the link, never its target
        let path = entry.path().to_path_buf();
        if entry.file_type().is_dir() {
            // an empty directory history would look at is recorded for undo;
            // one under an exclusion or a nested repository is not
            if std::fs::read_dir(entry.path())?.next().is_none() {
                if tracked.would_capture(&path)? {
                    out.empty_dirs.push(path);
                } else {
                    out.uncovered.push(path);
                }
            }
            continue;
        }
        if known.contains(path.as_path()) {
            continue;
        }
        let regular = entry.file_type().is_file() || entry.file_type().is_symlink();
        if regular && !skipped.contains(path.as_path()) && tracked.would_capture(&path)? {
            out.appeared.push(path);
        } else {
            out.uncovered.push(path);
        }
    }
    Ok(out)
}

/// What is on disk at `path` right now, as the (mode, object id) the
/// working tree sample would hold for it.
/// The permission bits git implies for a file mode; `None` for anything
/// that is not a regular file.
fn default_bits(git_mode: &str) -> Option<u32> {
    match git_mode {
        "100644" => Some(0o644),
        "100755" => Some(0o755),
        _ => None,
    }
}

/// The permission bits of a regular file when they differ from `default`
/// (the bits a checkpoint records), `None` when they are the default or
/// the path is not a regular file.
#[cfg(unix)]
fn live_bits(path: &Path, default: u32) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let bits = meta.permissions().mode() & 0o777;
    (bits != default).then_some(bits)
}

#[cfg(not(unix))]
fn live_bits(_path: &Path, _default: u32) -> Option<u32> {
    None
}

fn directory_mode(path: &Path) -> Result<Option<u32>> {
    let meta = std::fs::symlink_metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(meta.is_dir().then(|| meta.permissions().mode() & 0o777))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        Ok(None)
    }
}

fn current_object(repo: &HistoryRepo, path: &Path) -> Result<Option<(String, String)>> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(None);
    };
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path)?;
        // the spelling history stores: `/` separators on every platform
        let oid = repo.transient_blob_id(&crate::history::shadow::path_bytes(&target))?;
        return Ok(Some(("120000".into(), oid)));
    }
    if meta.is_dir() {
        // an empty directory is invisible to the sample; one with files is
        // marked so a directory that appeared after protection is noticed
        let empty = std::fs::read_dir(path)?.next().is_none();
        let marker = if empty { "" } else { "nonempty" };
        return Ok(Some(("040000".into(), marker.into())));
    }
    let oid = repo.transient_blob_id(&std::fs::read(path)?)?;
    Ok(Some(("100644".into(), oid)))
}

/// Same kind and content; a directory's tree id is not compared because its
/// files are verified as their own steps (and checked again before the
/// directory is replaced).
fn same_object(expected: &Option<(String, String)>, current: &Option<(String, String)>) -> bool {
    match (expected, current) {
        (None, None) => true,
        // an empty directory is invisible to the sample, as it is to the plan
        (None, Some((cmode, coid))) if cmode == "040000" && coid.is_empty() => true,
        (Some((emode, eoid)), Some((cmode, coid))) => {
            kind_of(emode) == kind_of(cmode) && (emode == "040000" || eoid == coid)
        }
        _ => false,
    }
}

fn actionable(steps: &[Step]) -> Vec<(PathBuf, Action)> {
    steps
        .iter()
        .filter(|step| step.action.mutates() || matches!(step.action, Action::Conflict(_)))
        .map(|step| (step.path.clone(), step.action.clone()))
        .collect()
}

mod store {
    use super::*;

    pub(super) fn entry(store: &Store, id: u64) -> Result<Entry> {
        store
            .list()?
            .into_iter()
            .find(|entry| entry.id == id)
            .ok_or_else(|| jdx_err::err!("no history checkpoint {id}"))
    }
}

/// The plan for every selected path of every target.
fn repository_path(repo: &HistoryRepo, tree: &str, path: &Path) -> Result<String> {
    if let Some(manifest) = super::manifest::Manifest::read(repo, tree)? {
        let tracked = manifest.tracking()?;
        if let Some(entry) = tracked.entry_for(&normalize_target(path)) {
            return entry.tree_path(&normalize_target(path));
        }
    }
    Ok(display_to_tree_path(&path.to_string_lossy()))
}

fn plan(repo: &HistoryRepo, exec: &Execution, live: &str, local: &[PathBuf]) -> Result<Vec<Step>> {
    let force = exec.force;
    let mut steps = vec![];
    for target in &exec.targets {
        let checkpoint = &target.entry.checkpoint;
        let Some(snapshot) = &checkpoint.tree.snapshot else {
            bail!("checkpoint {} has no content snapshot", target.entry.id);
        };
        for path in &target.paths {
            let tree_path = repository_path(repo, live, path)?;
            let mut files: BTreeSet<String> = BTreeSet::new();
            let mut live_files: BTreeSet<String> = BTreeSet::new();
            let mut snapshot_files: BTreeSet<String> = BTreeSet::new();
            // nested repositories in either tree: what is inside one is its
            // own, never written into or removed by a rollback
            let mut gitlinks: BTreeSet<String> = BTreeSet::new();
            for tree in [snapshot.as_str(), live] {
                let selected = repository_path(repo, tree, path)?;
                match repo.object_at(tree, &selected)? {
                    Some((mode, _)) if mode == "040000" => {
                        for entry in repo.ls_tree(&format!("{tree}:{selected}"))? {
                            let file = format!("{tree_path}/{}", entry.path);
                            if entry.mode == "160000" {
                                gitlinks.insert(file.clone());
                            }
                            if tree == live {
                                live_files.insert(file.clone());
                            } else {
                                snapshot_files.insert(file.clone());
                            }
                            files.insert(file);
                        }
                    }
                    Some((mode, _)) => {
                        if mode == "160000" {
                            gitlinks.insert(tree_path.clone());
                        }
                        files.insert(tree_path.clone());
                    }
                    None => {}
                }
            }
            let inside_gitlink = |file: &str| {
                gitlinks.iter().any(|link| {
                    file.strip_prefix(link.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
                })
            };
            let first_step = steps.len();
            for file in files {
                if inside_gitlink(&file) {
                    continue;
                }
                // a repository on disk the trees may not show (no commit
                // yet, say) is one too
                let abs_now = PathBuf::from(
                    tree_path_to_display(&file)
                        .replace("~/", &format!("{}/", mise_util::dirs::TILDE_HOME.display())),
                );
                // ancestors compared in the tracked set's form: with a
                // symlinked home the raw path and the normalized named path
                // differ in their prefix
                if abs_now
                    .ancestors()
                    .skip(1)
                    .filter(|dir| super::tracked::normalize(dir).starts_with(path))
                    .any(|dir| dir.join(".git").exists())
                {
                    continue;
                }
                let abs = PathBuf::from(
                    tree_path_to_display(&file)
                        .replace("~/", &format!("{}/", mise_util::dirs::TILDE_HOME.display())),
                );
                // the link itself, never its destination
                let abs = normalize_target(&abs);
                // a local-only path is the local history's: whatever this
                // history held there from before is never written back
                if local.iter().any(|local| abs.starts_with(local)) {
                    continue;
                }
                // An explicit child selection owns its subtree, even when
                // its differing checkpoint is older than its parent's.
                if exec
                    .targets
                    .iter()
                    .flat_map(|target| &target.paths)
                    .any(|selected| {
                        selected != path && selected.starts_with(path) && abs.starts_with(selected)
                    })
                {
                    continue;
                }
                let saved_path = repository_path(repo, snapshot, &abs)?;
                let saved = repo.restored_object_at(snapshot, &saved_path)?;
                let mut current = repo.restored_object_at(live, &file)?;
                // an empty directory is invisible to the tree; a directory
                // where the checkpoint holds a file is still a type change
                if current.is_none() && abs.is_dir() && !abs.is_symlink() {
                    current = Some(("040000".into(), String::new()));
                }
                // a file that exists but the live walk omitted (excluded,
                // over the size limit, an incomplete scan) is not missing:
                // it is not touched
                let present_uncaptured = current.is_none()
                    && std::fs::symlink_metadata(&abs).is_ok_and(|meta| !meta.is_dir());
                let (mut action, mut from, mut to) = if present_uncaptured {
                    (
                        Action::Skip("present but not captured (excluded or omitted)".into()),
                        "present".into(),
                        "?".into(),
                    )
                } else {
                    decide(checkpoint, &file, saved.clone(), current, force)
                };
                let mut bits = recorded_bits(checkpoint, &file, &abs);
                if abs.is_dir()
                    && !abs.is_symlink()
                    && local.iter().any(|local| local.starts_with(&abs))
                    && (matches!(&action, Action::Write { mode, .. } if mode != "040000")
                        || matches!(action, Action::Delete))
                {
                    action = Action::Conflict("directory contains local-only files".into());
                }
                // the same bytes under other permissions: a change too
                if matches!(action, Action::Unchanged)
                    && let Some((smode, soid)) = &saved
                    && let Some(default) = default_bits(smode)
                    && live_bits(&abs, default) != bits
                {
                    let recorded = bits.unwrap_or(default);
                    from = format!("mode {:o}", live_bits(&abs, default).unwrap_or(default));
                    to = format!("mode {recorded:o}");
                    action = Action::Write {
                        mode: smode.clone(),
                        oid: soid.clone(),
                    };
                    bits = Some(recorded);
                }
                let dir_bits = abs
                    .ancestors()
                    .skip(1)
                    .filter_map(|dir| {
                        let bits = checkpoint.tree.modes.get(&display_path(dir))?;
                        Some((dir.to_path_buf(), *bits))
                    })
                    .collect();
                steps.push(Step {
                    path: abs,
                    tree_path: file,
                    action,
                    from,
                    to,
                    bits,
                    dir_bits,
                });
            }
            // a directory the checkpoint knows nothing of (the named path
            // itself, or one below it) whose every file the plan deletes
            // goes with them, unless that would remove an unrecorded empty
            // descendant. Git snapshots cannot establish its prior state.
            let deleted: BTreeSet<String> = steps[first_step..]
                .iter()
                .filter(|step| matches!(step.action, Action::Delete))
                .map(|step| step.tree_path.clone())
                .collect();
            let under = |file: &str, dir: &str| {
                file.strip_prefix(dir)
                    .is_some_and(|rest| rest.starts_with('/'))
            };
            let mut emptied: BTreeSet<String> = BTreeSet::new();
            if path.is_dir()
                && !path.is_symlink()
                && std::fs::read_dir(path)?.next().is_none()
                && matches!(
                    classify(checkpoint, &tree_path_to_display(&tree_path)),
                    PathState::Absent
                )
            {
                emptied.insert(tree_path.clone());
            }
            for file in &deleted {
                let mut dir = file.as_str();
                while let Some((parent, _)) = dir.rsplit_once('/') {
                    if parent.len() < tree_path.len() {
                        break;
                    }
                    emptied.insert(parent.to_string());
                    dir = parent;
                }
            }
            for dir in emptied {
                if snapshot_files.iter().any(|file| under(file, &dir))
                    || repo.object_at(snapshot, &dir)?.is_some()
                    || live_files
                        .iter()
                        .any(|file| under(file, &dir) && !deleted.contains(file))
                    || gitlinks
                        .iter()
                        .any(|link| under(link, &dir) || *link == dir)
                {
                    continue;
                }
                let abs = normalize_target(&PathBuf::from(
                    tree_path_to_display(&dir)
                        .replace("~/", &format!("{}/", mise_util::dirs::TILDE_HOME.display())),
                ));
                if !abs.is_dir() || abs.is_symlink() {
                    continue;
                }
                // Cleanup is optional. An unreadable descendant is not proof
                // of absence, so preserve the directory if inspection fails.
                if has_empty_descendant(&abs).unwrap_or(true) {
                    continue;
                }
                steps.push(Step {
                    path: abs,
                    tree_path: dir,
                    action: Action::RemoveEmptyDirectory,
                    from: "a directory".into(),
                    to: "missing".into(),
                    bits: None,
                    dir_bits: vec![],
                });
            }
        }
    }
    steps.sort_by(|a, b| a.path.cmp(&b.path));
    steps.dedup_by(|a, b| a.path == b.path);
    occupied_restore_dirs(repo, exec, live, &mut steps)?;
    Ok(steps)
}

fn has_empty_descendant(dir: &Path) -> Result<bool> {
    for entry in walkdir::WalkDir::new(dir).min_depth(1).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_dir() && std::fs::read_dir(entry.path())?.next().is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A recorded empty directory whose path now holds a symlink or a file is
/// part of the plan, so it is decided before anything is written instead
/// of failing after other paths changed: a captured occupant is removed
/// like any other step (protected, journaled); one history does not
/// capture (excluded, say) cannot be protected, so it is a conflict that
/// `--force` does not override. An occupant inside a directory the plan
/// removes goes with it.
fn occupied_restore_dirs(
    repo: &HistoryRepo,
    exec: &Execution,
    live: &str,
    steps: &mut Vec<Step>,
) -> Result<()> {
    for dir in &exec.restore_dirs {
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            continue;
        };
        if meta.is_dir() {
            continue;
        }
        if steps
            .iter()
            .any(|step| &step.path == dir || (step.action.mutates() && dir.starts_with(&step.path)))
        {
            continue;
        }
        let kind = if meta.file_type().is_symlink() {
            "a symlink"
        } else {
            "a file"
        };
        let tree_path = repository_path(repo, live, dir)?;
        let action = match repo.restored_object_at(live, &tree_path)? {
            Some(_) => Action::Delete,
            None => Action::Conflict(format!(
                "{kind} history does not capture stands where a directory was; remove it first"
            )),
        };
        steps.push(Step {
            path: dir.clone(),
            tree_path,
            action,
            from: kind.into(),
            to: "an empty directory".into(),
            bits: None,
            dir_bits: vec![],
        });
    }
    steps.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(())
}

fn kind_of(mode: &str) -> &'static str {
    match mode {
        "120000" => "a symlink",
        "160000" => "a nested repository",
        "040000" => "a directory",
        _ => "a file",
    }
}

/// The permission bits a checkpoint recorded for a path. Captures key the
/// record by the display form of the walked (canonical) path, which with a
/// symlinked home is not the `~/…` the tree path renders to: both forms
/// are tried.
fn recorded_bits(checkpoint: &Checkpoint, tree_path: &str, abs: &Path) -> Option<u32> {
    checkpoint
        .tree
        .modes
        .get(&tree_path_to_display(tree_path))
        .or_else(|| checkpoint.tree.modes.get(&display_path(abs)))
        .copied()
}

fn decide(
    checkpoint: &Checkpoint,
    tree_path: &str,
    saved: Option<(String, String)>,
    current: Option<(String, String)>,
    force: bool,
) -> (Action, String, String) {
    let display = tree_path_to_display(tree_path);
    match (saved, current) {
        (Some((smode, soid)), Some((cmode, coid))) => {
            let from = if coid.is_empty() {
                kind_of(&cmode).to_string()
            } else {
                format!("{} {}", kind_of(&cmode), &coid[..7])
            };
            let to = format!("{} {}", kind_of(&smode), &soid[..7]);
            if smode == cmode && soid == coid {
                return (Action::Unchanged, from, to);
            }
            if smode == "160000" || cmode == "160000" {
                return (Action::Skip("nested repository".into()), from, to);
            }
            if kind_of(&smode) != kind_of(&cmode) && !force {
                return (
                    Action::Conflict(format!("{} became {}", kind_of(&smode), kind_of(&cmode))),
                    from,
                    to,
                );
            }
            (
                Action::Write {
                    mode: smode,
                    oid: soid,
                },
                from,
                to,
            )
        }
        (Some((smode, soid)), None) => {
            if smode == "160000" {
                return (
                    Action::Skip("nested repository".into()),
                    "missing".into(),
                    kind_of(&smode).into(),
                );
            }
            (
                Action::Write {
                    mode: smode.clone(),
                    oid: soid.clone(),
                },
                "missing".into(),
                format!("{} {}", kind_of(&smode), &soid[..7]),
            )
        }
        (None, Some((cmode, coid))) => {
            if coid.is_empty() {
                // an empty directory the checkpoint knows nothing about
                return (Action::Unchanged, "a directory".into(), "?".into());
            }
            if cmode == "160000" {
                // a nested repository is never removed by a rollback
                return (
                    Action::Skip("nested repository".into()),
                    "a nested repository".into(),
                    "missing".into(),
                );
            }
            let from = format!("{} {}", kind_of(&cmode), &coid[..7]);
            // one decision point: the state decides whether the file is
            // removed, and every answer but `Absent` keeps it
            match classify(checkpoint, &display).skip_reason(&checkpoint.uuid) {
                None => (Action::Delete, from, "missing".into()),
                Some(reason) => (Action::Skip(reason), from, "?".into()),
            }
        }
        (None, None) => (Action::Unchanged, "missing".into(), "missing".into()),
    }
}

pub(crate) enum PathState {
    /// The checkpoint positively covered this path and did not hold it,
    /// so it was absent. Only this answer permits removing a live file.
    Absent,
    Uncovered,
    Omitted(String),
    /// The checkpoint's own exclusion rules cannot be evaluated here, so
    /// whether it covered this path is unknown.
    ///
    /// **An exclusion rule that cannot be evaluated never causes a live
    /// file to be deleted.** A checkpoint records its globs as written,
    /// and one naming an environment variable resolves differently — or
    /// not at all — in another environment. Dropping such a rule is safe
    /// while capturing, where the cost is saving something unintended;
    /// here the cost would be destroying a file the snapshot never held.
    Unevaluable(String),
}

impl PathState {
    /// Why the live file is left alone, or `None` when the checkpoint
    /// positively covered the path and did not hold it.
    ///
    /// **`None` is the only answer that permits removing a live file.**
    /// Every reader of a `PathState` decides through this one method, so
    /// a new state cannot become a deleting one by omission.
    pub(crate) fn skip_reason(self, checkpoint: &str) -> Option<String> {
        match self {
            PathState::Absent => None,
            PathState::Uncovered => Some(format!("not covered by checkpoint {}", &checkpoint[..8])),
            PathState::Omitted(reason) | PathState::Unevaluable(reason) => Some(reason),
        }
    }
}

/// The repository a path lies in, when that repository is itself inside a
/// tracked directory rather than tracked in its own right.
fn nested_repository_at_or_above(tracked: &TrackedSet, path: &Path) -> Option<PathBuf> {
    let owner = tracked.entry_for(path)?;
    path.ancestors()
        .take_while(|ancestor| ancestor.starts_with(&owner.path) && *ancestor != owner.path)
        .find(|ancestor| ancestor.join(".git").exists())
        .map(Path::to_path_buf)
}

/// What a checkpoint says about a path it does not hold.
fn classify(checkpoint: &Checkpoint, display: &str) -> PathState {
    classify_coverage(&checkpoint.tree.coverage, display)
}

/// The same question asked of a coverage record on its own, so the
/// answer can be compared with what a capture decided from the same set.
///
/// **`Absent` is returned only when the recorded coverage positively says
/// the path was covered and captured. Every other answer keeps the live
/// file.** The two that are not `Absent` say different things, and the
/// user sees the difference: `Omitted` carries the record's own
/// explanation for a path the checkpoint deliberately left out — most
/// often a repository it skipped, which is an explanation a user can act
/// on — while `Unevaluable` means this mise cannot interpret the record
/// at all, because a newer matcher wrote it or a rule in it cannot be
/// read. Either way the answer to a question that cannot be answered is
/// never "delete this file".
pub(crate) fn classify_coverage(coverage: &super::store::Coverage, display: &str) -> PathState {
    let under = |prefix: &str| super::tracked::display_under(display, prefix);
    // **A repository the checkpoint recorded as skipped is not something
    // it ever held.** The filesystem check finds one that still has its
    // `.git`; the record is what still answers after the user removes it,
    // which is the documented way to turn such a directory into ordinary
    // content — and without this, doing that turns the next rollback into
    // a deletion of files the checkpoint never had.
    for nested in &coverage.nested {
        if under(&nested.path) {
            return PathState::Omitted(nested.reason.clone());
        }
    }
    // the most-specific entry owns the path, exactly as
    // `TrackedSet::entry_for` decides during capture. Picking the first
    // declared ancestor instead would judge a nested entry's files by the
    // outer entry's root, and a replay would then call a file uncovered
    // that the checkpoint actually holds.
    let owner =
        super::tracked::owning_display(&coverage.entries, display, |entry| entry.path.as_str());
    // an omission speaks only for the entry whose walk recorded it: a
    // parent skipping a cache that holds a separately tracked entry says
    // nothing about that entry, whose own walk saw every file
    let applies = |omission: &str| {
        under(omission)
            && owner.is_none_or(|owner| super::tracked::display_under(omission, &owner.path))
    };
    for omitted in &coverage.omitted {
        if applies(&omitted.path) {
            return PathState::Omitted(omitted.reason.clone());
        }
    }
    for incomplete in &coverage.incomplete {
        if applies(&incomplete.path) {
            return PathState::Omitted(format!("scan incomplete: {}", incomplete.reason));
        }
    }
    let Some(owner) = owner else {
        return PathState::Uncovered;
    };
    let local = file::replace_path(Path::new(display));
    let root = file::replace_path(Path::new(&owner.path));
    // Recompile saved exclusions against the current filesystem. If a
    // symlink now expands a rule into an unusable glob, coverage is unknown.
    // A checkpoint written by another matcher read its lists
    // differently — an older one excluded more or selected less for some
    // patterns, and a newer one is simply unknown here. Either way, where
    // those patterns apply, what it covered cannot be reconstructed.
    // Only the owning entry's lists can affect this path.
    let has_patterns = !coverage.exclude.is_empty()
        || owner
            .exclude
            .as_ref()
            .is_some_and(|patterns| !patterns.is_empty())
        || owner
            .include
            .as_ref()
            .is_some_and(|patterns| !patterns.is_empty());
    let legacy = !super::tracked::matcher_reads_alike(coverage.matcher, owner.include.as_deref())
        && has_patterns;
    let exclude = super::tracked::ExcludeSet::new(&coverage.exclude)
        .ok()
        .filter(|exclude| exclude.unusable().is_empty());
    if let Some(exclude) = &exclude
        && !legacy
        && exclude.is_match(&local, &root)
    {
        return PathState::Uncovered;
    }
    // the entry's own lists, recorded with the checkpoint: a file either
    // of them left out was never known to be absent
    if super::tracked::excluded_by_entry(&root, owner.exclude.as_deref().unwrap_or(&[]), &local) {
        return PathState::Uncovered;
    }
    // **Unselected is not absent.** `Absent` is the one answer that
    // permits removing a live file, and it means the record positively
    // covered this path and did not hold it. A path an `include` list
    // does not select was never covered — including the entry's own
    // path, which no pattern can name — so a file that appears there
    // later is not something this checkpoint is entitled to delete.
    if let Some(include) = &owner.include {
        if local == root {
            return PathState::Omitted(
                "an include list selects paths inside this entry, not the entry itself".into(),
            );
        }
        if !super::tracked::included_by_entry(&root, include, &local) {
            return PathState::Uncovered;
        }
    }
    // everything readable says the checkpoint covered this path — but a
    // rule that could not be read, or one this checkpoint never recorded
    // the expansion of, makes that a guess, and a guess must not delete a
    // file
    if legacy {
        return PathState::Unevaluable(
            "this checkpoint's exclusions were read by a different matcher, so what it covered cannot be determined".into(),
        );
    }
    match exclude {
        None => PathState::Unevaluable("an exclusion cannot be read".into()),
        Some(_) => PathState::Absent,
    }
}

fn print_plan(steps: &[Step], exec: &Execution, tracked: &TrackedSet) -> Result<()> {
    let mut table = MiseTable::new(false, &["Path", "Action", "From", "To"]);
    for step in steps {
        if matches!(step.action, Action::Unchanged) {
            continue;
        }
        table.add_row(vec![
            display_path(&step.path),
            step.action.label(),
            step.from.clone(),
            step.to.clone(),
        ]);
    }
    // an occupied one is a step of the plan
    for dir in &exec.restore_dirs {
        if std::fs::symlink_metadata(dir).is_err() {
            table.add_row(vec![
                display_path(dir),
                "recreate".into(),
                "missing".into(),
                "an empty directory".into(),
            ]);
        }
    }
    let unchanged = steps
        .iter()
        .filter(|step| matches!(step.action, Action::Unchanged))
        .count();
    table.print()?;
    if unchanged > 0 {
        miseprintln!("  {unchanged} path(s) already match");
    }
    // a directory being replaced or removed takes files no checkpoint holds
    // with it: said before the plan is accepted, not after
    for step in steps.iter().filter(|step| step.action.mutates()) {
        let replaces_dir = step.path.is_dir()
            && !step.path.is_symlink()
            && !matches!(&step.action, Action::Write { mode, .. } if mode == "040000");
        if !replaces_dir {
            continue;
        }
        let inside = directory_contents(&step.path, steps, tracked)?;
        if !inside.uncovered.is_empty() {
            miseprintln!(
                "  {} contains files history does not cover; they are removed with it and cannot be undone: {}",
                display_path(&step.path),
                inside
                    .uncovered
                    .iter()
                    .map(display_path)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    if exec.dry_run {
        miseprintln!("history: dry run; nothing was changed");
    }
    Ok(())
}

/// The tracked set as it is on disk right now, as a tree in the repository
/// (objects only; nothing is recorded).
pub fn live_tree(repo: &HistoryRepo, tracked: &TrackedSet) -> Result<String> {
    let walk = tracked.walk()?;
    let recipients = if walk.files.values().any(|(_, policy)| policy.encrypt) {
        tracked.manifest.recipients.clone()
    } else {
        vec![]
    };
    let captured = repo.capture_live(&walk, &recipients, console::user_attended_stderr())?;
    if !captured.omitted.is_empty() {
        bail!(
            "cannot verify current files for restoration: {}",
            captured.warnings.join("; ")
        );
    }
    Ok(captured.tree)
}

/// The tracked paths whose working-tree contents differ from `snapshot`,
/// spelled the way checkpoints record their changes. `None` when the answer
/// would be a guess: a file could not be read (a partial capture reports it
/// as removed), or an encrypted file's contents could not be compared.
/// Like `mise dot history diff`, this reads and hashes every tracked file.
pub fn unsaved_paths(
    repo: &HistoryRepo,
    tracked: &TrackedSet,
    walk: &super::tracked::Walk,
    snapshot: &str,
) -> Result<Option<Vec<String>>> {
    // the walk leaves out a file it cannot read, and every file past the
    // point where a scan stopped (`incomplete`); the guard's intentional
    // omissions are not read failures
    if !walk.incomplete.is_empty()
        || walk
            .omitted
            .iter()
            .any(|omitted| omitted.reason.starts_with("unreadable"))
    {
        return Ok(None);
    }
    let recipients = if walk.files.values().any(|(_, policy)| policy.encrypt) {
        tracked.manifest.recipients.clone()
    } else {
        vec![]
    };
    // never prompts: a status report does not ask for a passphrase
    let captured = repo.capture_live(walk, &recipients, false)?;
    if !captured.omitted.is_empty() {
        return Ok(None);
    }
    let live = without_local(repo, &captured.tree, &tracked.local)?;
    let saved = without_local(repo, snapshot, &tracked.local)?;
    let mut encrypted = super::sync::files::encrypted_paths(repo, Some(&saved))?;
    encrypted.extend(super::sync::files::encrypted_paths(repo, Some(&live))?);
    // a save carries a path the walk omitted (too large, a special file)
    // rather than record it as removed, when the tracking rules still retain
    // it (`retain_omitted`)
    let carried: Vec<PathBuf> = tracked
        .coverage(walk)
        .omitted
        .iter()
        .map(|omitted| mise_util::file::replace_path(&omitted.path))
        .collect();
    // a stream another machine saved while it was not selected here is not
    // an edit a save records (see `super::held`)
    let unheld: Vec<String> = super::held::unheld_entries(repo, snapshot, walk)?
        .into_iter()
        .map(|(stream, _)| stream)
        .collect();
    let roots = super::sync::layout::Roots::current();
    let mut unsaved = vec![];
    for change in repo.changes(Some(&saved), &live)? {
        if change.path.starts_with(".mise-history/")
            || unheld.iter().any(|stream| {
                change.path == *stream || change.path.starts_with(&format!("{stream}/"))
            })
        {
            continue;
        }
        if change.status == 'D'
            && let Some(path) = roots.locate(&change.path).path()
            && tracked.entry_for(path).is_some_and(|entry| {
                super::checkpoint::omission_covers(&carried, path, &entry.path)
            })
            && tracked.would_retain(path)?
        {
            continue;
        }
        // encrypting unchanged contents again (the encryption cache is only
        // a cache) gives a new ciphertext, so two envelopes are compared by
        // what they decrypt to. One envelope and one plain file is a change of
        // `encrypt` the next save records, whatever the contents.
        if change.status == 'M' && encrypted.contains(&change.path) {
            let envelope = |tree: &str| -> Result<Option<(String, String)>> {
                Ok(repo.object_at(tree, &change.path)?.filter(|object| {
                    repo.blob_starts_with(&object.1, b"mise-encrypted-file-v1\n")
                        .unwrap_or(false)
                }))
            };
            if let (Some(saved), Some(live)) = (envelope(&saved)?, envelope(&live)?) {
                let decrypt =
                    |object| super::sync::files::decrypt(repo, &change.path, &object, false).ok();
                match (decrypt(saved), decrypt(live)) {
                    (Some(saved), Some(live)) if saved == live => continue,
                    (Some(_), Some(_)) => {}
                    _ => return Ok(None),
                }
            }
        }
        unsaved.push(tree_path_to_display(&change.path));
    }
    Ok(Some(unsaved))
}

/// The checkpoint that saved the version of `path` that checkpoint `id`
/// holds: the newest one at or before it that changed the path, or `id`
/// itself when none did. A truncated change list cannot say whether it
/// changed the path, so reaching one also answers `id`, which does hold
/// the version.
fn saved_in<'a>(
    changes: impl DoubleEndedIterator<Item = (u64, &'a super::store::Changes)>,
    id: u64,
    path: &str,
) -> u64 {
    changes
        .rev()
        .filter(|(entry, _)| *entry <= id)
        .find(|(_, changes)| changes.truncated || changes.touches(path))
        .filter(|(_, changes)| changes.touches(path))
        .map_or(id, |(entry, _)| entry)
}

/// The newest checkpoint whose captured content for `path` differs from the
/// working tree, if any.
fn newest_differing(
    repo: &HistoryRepo,
    entries: &[Entry],
    live: &str,
    path: &Path,
    local: &[PathBuf],
) -> Result<Option<Entry>> {
    let live = without_local(repo, live, local)?;
    let live = live.as_str();
    let tree_path = repository_path(repo, live, path)?;
    let current = repo.restored_object_at(live, &tree_path)?;
    for entry in entries.iter().rev() {
        let Some(snapshot) = &entry.checkpoint.tree.snapshot else {
            continue;
        };
        if entry.checkpoint.status() == Some(OperationStatus::Pending) {
            continue;
        }
        let snapshot = without_local(repo, snapshot, local)?;
        let snapshot = snapshot.as_str();
        let saved_path = repository_path(repo, snapshot, path)?;
        let saved = repo.restored_object_at(snapshot, &saved_path)?;
        if saved == current {
            // Git tree IDs do not encode non-executable permission changes
            // on descendants. Compare captured file modes for a directory
            // selection before treating an identical subtree as unchanged.
            if saved.as_ref().is_some_and(|(mode, _)| mode == "040000") {
                let prefix = format!("{tree_path}/");
                let changed = repo.ls_tree(snapshot)?.iter().any(|file| {
                    let child = normalize_target(Path::new(&tree_path_to_display(&file.path)));
                    file.path.starts_with(&prefix)
                        && default_bits(&file.mode).is_some_and(|default| {
                            live_bits(&child, default)
                                != recorded_bits(&entry.checkpoint, &file.path, &child)
                        })
                });
                if changed {
                    return Ok(Some(entry.clone()));
                }
            }
            if saved.is_none()
                && normalize_target(path).is_dir()
                && matches!(
                    classify(&entry.checkpoint, &tree_path_to_display(&tree_path)),
                    PathState::Absent
                )
            {
                return Ok(Some(entry.clone()));
            }
            // the same bytes under other permissions differ too
            let recorded = recorded_bits(&entry.checkpoint, &tree_path, &normalize_target(path));
            let differs = saved
                .as_ref()
                .and_then(|(mode, _)| default_bits(mode))
                .is_some_and(|default| live_bits(&normalize_target(path), default) != recorded);
            if !differs {
                continue;
            }
            return Ok(Some(entry.clone()));
        }
        // held content that differs, or a known absence while the path now
        // exists, are both versions to return to
        let differs = saved.is_some()
            || matches!(
                classify(&entry.checkpoint, &tree_path_to_display(&tree_path)),
                PathState::Absent
            );
        if differs {
            return Ok(Some(entry.clone()));
        }
    }
    Ok(None)
}

fn without_local(repo: &HistoryRepo, tree: &str, local: &[PathBuf]) -> Result<String> {
    if local.is_empty() {
        return Ok(tree.to_owned());
    }
    let roots = super::sync::layout::Roots::current();
    let overlays = repo
        .ls_tree(tree)?
        .into_iter()
        .filter(|entry| {
            roots
                .locate(&entry.path)
                .path()
                .is_some_and(|path| local.iter().any(|local| path.starts_with(local)))
        })
        .map(|entry| super::shadow::Overlay {
            path: entry.path,
            object: None,
        })
        .collect::<Vec<_>>();
    repo.compose(tree, &overlays)
}

fn refuse_unusable(entry: &Entry) -> Result<()> {
    if entry.checkpoint.status() == Some(OperationStatus::Pending) {
        bail!(
            "checkpoint {} did not finish; there is no state to roll back to",
            entry.id
        );
    }
    if entry.checkpoint.tree.snapshot.is_none() {
        bail!("checkpoint {} has no content snapshot", entry.id);
    }
    if entry.checkpoint.schema_version > super::store::SCHEMA_VERSION {
        bail!(
            "checkpoint {} was written by a newer mise (schema {})",
            entry.id,
            entry.checkpoint.schema_version
        );
    }
    Ok(())
}

/// Every path a checkpoint's coverage includes, as absolute paths.
fn covered_paths(checkpoint: &Checkpoint) -> Vec<PathBuf> {
    checkpoint
        .tree
        .coverage
        .entries
        .iter()
        .filter(|entry| entry.mode != "private")
        .map(|entry| normalize_target(Path::new(&entry.path)))
        .collect()
}

/// Puts the object a step names at its path. Permissions: a regular file
/// that is replaced keeps the bits it has (only the executable bit follows
/// the checkpoint), a file the checkpoint recorded a mode for gets exactly
/// that mode, and the bytes never exist under a wider mode in between.
fn write_object(repo: &HistoryRepo, step: &Step, mode: &str, oid: &str) -> Result<()> {
    let path = &step.path;
    // only a directory this restore creates gets its recorded mode; one
    // that already exists keeps the mode it has
    let created: Vec<(PathBuf, u32)> = step
        .dir_bits
        .iter()
        .filter(|(dir, _)| std::fs::symlink_metadata(dir).is_err())
        .cloned()
        .collect();
    if let Some(parent) = path.parent() {
        file::create_dir_all(parent)?;
    }
    restore_dir_modes(step, &created)?;
    if mode == "040000" {
        // a directory replaces a file or link; its files are their own steps
        if path.is_symlink() || path.is_file() {
            remove_file_or_link(path)?;
        }
        file::create_dir_all(path)?;
        // its own recorded mode, now, not once a child is written
        #[cfg(unix)]
        if let Some(bits) = step.bits {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits))?;
        }
        return Ok(());
    }
    let bytes = repo.cat_object(oid)?;
    if path.is_dir() && !path.is_symlink() {
        if mode == "120000" {
            // Windows may refuse the link: find out while the directory is still there
            let target = String::from_utf8_lossy(&bytes);
            file::check_symlink_creation(Path::new(target.as_ref()), path)?;
        }
        std::fs::remove_dir_all(path)?;
    } else if path.is_symlink() && mode != "120000" {
        remove_file_or_link(path)?;
    }
    if mode == "120000" {
        let target = String::from_utf8_lossy(&bytes).to_string();
        file::replace_symlink(Path::new(&target), path)?;
        return Ok(());
    }
    #[cfg(unix)]
    let bits = {
        use std::os::unix::fs::PermissionsExt;
        let existing = std::fs::symlink_metadata(path)
            .ok()
            .filter(|meta| meta.is_file())
            .map(|meta| meta.permissions().mode() & 0o777);
        let bits = match (step.bits, existing) {
            (Some(bits), _) => bits,
            (None, Some(bits)) if mode == "100755" => bits | ((bits & 0o444) >> 2),
            (None, Some(bits)) => bits & !0o111,
            (None, None) if mode == "100755" => 0o755,
            (None, None) => 0o644,
        };
        // the bytes never exist under a wider mode than the one they get:
        // a private file restored from deletion is created private, and an
        // existing wider file is restricted before it is rewritten (the
        // atomic write keeps an existing file's mode)
        match existing {
            None if bits & 0o077 != 0o044 => {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(bits & 0o666)
                    .open(path)?;
            }
            Some(current) if current & !bits != 0 => {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits))?;
            }
            _ => {}
        }
        bits
    };
    // a regular file is replaced in place: the atomic write keeps its mode
    file::write_atomic(path, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits))?;
    }
    Ok(())
}

/// Puts back the recorded mode of the directories above a restored file
/// (a `0700` directory recreated by `create_dir_all` would be `0755`).
#[cfg(unix)]
fn restore_dir_modes(_step: &Step, created: &[(PathBuf, u32)]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for (dir, bits) in created {
        let metadata = std::fs::symlink_metadata(dir)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            bail!(
                "directory changed while restoring permissions: {}",
                display_path(dir)
            );
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(*bits))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn restore_dir_modes(step: &Step, _created: &[(PathBuf, u32)]) -> Result<()> {
    if step.bits.is_some() || !step.dir_bits.is_empty() {
        debug!(
            "history: {}: recorded permission bits are not restored on this platform",
            display_path(&step.path)
        );
    }
    Ok(())
}

/// Puts an object at a path outside a rollback plan (an incoming shared
/// change): no recorded permission bits, an existing file keeps its own.
pub(crate) fn write_path(repo: &HistoryRepo, path: &Path, mode: &str, oid: &str) -> Result<()> {
    write_path_with_mode(repo, path, mode, oid, None)
}

/// Restores a transaction preimage without temporarily widening its permissions.
pub(crate) fn write_path_with_mode(
    repo: &HistoryRepo,
    path: &Path,
    mode: &str,
    oid: &str,
    bits: Option<u32>,
) -> Result<()> {
    let step = Step {
        path: path.to_path_buf(),
        tree_path: display_to_tree_path(&display_path(path)),
        action: Action::Write {
            mode: mode.to_string(),
            oid: oid.to_string(),
        },
        from: String::new(),
        to: String::new(),
        bits,
        dir_bits: vec![],
    };
    write_object(repo, &step, mode, oid)
}

/// Removes a file or a link. Windows refuses `remove_file` for a directory link.
fn remove_file_or_link(path: &Path) -> Result<()> {
    if path.is_symlink() {
        file::remove_symlink_or_junction(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

pub(crate) fn remove(path: &Path) -> Result<()> {
    if path.is_symlink() || path.is_file() {
        remove_file_or_link(path)?;
    } else if path.is_dir() {
        std::fs::remove_dir_all(path)?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod permission_tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn directory_permission_recovery_rejects_replaced_paths() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("restored");
        let step = Step {
            path: path.join("config"),
            tree_path: String::new(),
            action: Action::Write {
                mode: "100644".into(),
                oid: String::new(),
            },
            from: String::new(),
            to: String::new(),
            bits: None,
            dir_bits: vec![(path.clone(), 0o700)],
        };
        assert!(restore_dir_modes(&step, &step.dir_bits).is_err());
        std::fs::create_dir(&path)?;
        restore_dir_modes(&step, &step.dir_bits)?;
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o700
        );
        std::fs::remove_dir(&path)?;
        let target = temp.path().join("unrelated");
        std::fs::create_dir(&target)?;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
        symlink(&target, &path)?;
        assert!(restore_dir_modes(&step, &step.dir_bits).is_err());
        assert_eq!(
            std::fs::metadata(&target)?.permissions().mode() & 0o777,
            0o755
        );
        Ok(())
    }
}

/// Runs the reload commands whose glob matches a touched path, each once,
/// best-effort.
pub fn run_reload(reload: &IndexMap<String, String>, touched: &[PathBuf]) {
    let mut commands: Vec<&String> = vec![];
    for (glob, command) in reload {
        // touched paths are normalized (a symlinked `$HOME` resolved), so
        // the glob's home is too; the home is literal, so a `[` in its name
        // is escaped, and only the rest of the pattern is glob syntax
        let expanded = match glob.strip_prefix("~/") {
            Some(rest) => {
                let home = super::tracked::normalize(&mise_util::dirs::TILDE_HOME);
                let home = globset::escape(&home.to_string_lossy());
                format!(
                    "{}{}{rest}",
                    home.trim_end_matches(['/', '\\']),
                    std::path::MAIN_SEPARATOR
                )
            }
            None => file::replace_path(Path::new(glob))
                .to_string_lossy()
                .into_owned(),
        };
        let Ok(pattern) = globset::Glob::new(&expanded) else {
            warn!("history: invalid [history.reload] glob {glob:?}");
            continue;
        };
        let matcher = pattern.compile_matcher();
        if touched.iter().any(|path| matcher.is_match(path)) && !commands.contains(&command) {
            commands.push(command);
        }
    }
    for command in commands {
        info!("history: reload: {command}");
        let status = if cfg!(windows) {
            std::process::Command::new("cmd")
                .args(["/C", command])
                .status()
        } else {
            std::process::Command::new("sh")
                .args(["-c", command])
                .status()
        };
        match status {
            Ok(status) if status.success() => {}
            Ok(status) => warn!("history: reload command failed ({status}): {command}"),
            Err(err) => warn!("history: could not run reload command {command:?}: {err}"),
        }
    }
}

/// The form [`run_reload`] matches a written path in: a symlinked `$HOME`
/// resolved like the globs' home, the rest kept as written so a file behind a
/// directory link mise itself created still matches a glob under the link.
pub fn reload_path(path: &Path) -> PathBuf {
    match path.strip_prefix(*mise_util::dirs::TILDE_HOME) {
        Ok(rest) => normalize(&mise_util::dirs::TILDE_HOME).join(rest),
        Err(_) => path.to_path_buf(),
    }
}

/// Restoring configuration never runs bootstrap: say when declarations may
/// now differ from the applied setup.
fn config_hint(touched: &[PathBuf]) {
    let config_dir = normalize(&super::tracked::global_config_dir());
    let config_files: Vec<String> = touched
        .iter()
        .filter(|path| {
            path.starts_with(&config_dir) && path.extension().is_some_and(|ext| ext == "toml")
        })
        .map(display_path)
        .collect();
    if !config_files.is_empty() {
        info!(
            "history: {} changed; declarations may differ from the applied setup — run `mise bootstrap --dry-run` to see",
            config_files.join(", ")
        );
    }
}

#[cfg(test)]
mod reload_tests {
    use super::*;

    /// A rollback names the checkpoint that changed the path, and falls back
    /// to the one it restores from when a truncated change list in between
    /// leaves that unknown.
    #[test]
    fn saved_in_names_the_checkpoint_that_changed_the_path() {
        use super::super::store::Changes;
        let touching = Changes {
            modified: vec!["~/.zshrc".into()],
            ..Default::default()
        };
        let other = Changes {
            modified: vec!["~/.other".into()],
            ..Default::default()
        };
        let truncated = Changes {
            modified: vec!["~/.other".into()],
            truncated: true,
            ..Default::default()
        };
        let versions = [(1, &touching), (2, &other), (3, &other), (4, &touching)];
        assert_eq!(saved_in(versions.into_iter(), 3, "~/.zshrc"), 1);
        assert_eq!(saved_in(versions.into_iter(), 4, "~/.zshrc"), 4);
        // nothing at or before it changed the path
        assert_eq!(saved_in(versions.into_iter(), 3, "~/.none"), 3);
        let versions = [(1, &touching), (2, &truncated), (3, &other)];
        assert_eq!(saved_in(versions.into_iter(), 3, "~/.zshrc"), 3);
    }

    #[test]
    fn excluded_empty_directories_require_removal_approval() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = normalize(temp.path());
        let excluded = dir.join("ignored");
        let captured = dir.join("included");
        std::fs::create_dir(&excluded)?;
        std::fs::create_dir(&captured)?;
        let mut entry = super::super::tracked::TrackedEntry::new(
            dir.clone(),
            "track",
            crate::files::FilePolicy::for_mode(crate::files::FileMode::Track),
        );
        entry.exclude = Some(vec!["/ignored".into()]);
        let tracked = TrackedSet {
            entries: vec![entry],
            ..Default::default()
        };
        let contents = directory_contents(&dir, &[], &tracked)?;
        assert_eq!(contents.uncovered, [excluded]);
        assert_eq!(contents.empty_dirs, [captured]);
        Ok(())
    }

    #[test]
    fn replay_yes_still_rejects_new_uncovered_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("replaced");
        std::fs::create_dir(&dir)?;
        let old = dir.join("existing.key");
        std::fs::write(&old, "existing")?;
        let steps = [Step {
            path: dir.clone(),
            tree_path: String::new(),
            action: Action::Delete,
            from: String::new(),
            to: String::new(),
            bits: None,
            dir_bits: vec![],
        }];
        let tracked = TrackedSet::default();
        let approved = approve_directory_removals(&steps, &tracked, true, "mise dot rollback")?;
        assert_eq!(approved, [old]);
        directory_contents(&dir, &steps, &tracked)?.check_approved(&dir, &approved)?;

        let late = dir.join("late.key");
        std::fs::write(&late, "keep this")?;
        let err = directory_contents(&dir, &steps, &tracked)?
            .check_approved(&dir, &approved)
            .unwrap_err();
        assert!(err.to_string().contains("late.key"));
        assert_eq!(std::fs::read_to_string(late)?, "keep this");
        Ok(())
    }

    #[test]
    fn reload_path_resolves_home_only() {
        let home = normalize(&mise_util::dirs::HOME);
        assert_eq!(
            reload_path(&mise_util::dirs::HOME.join(".config/hypr/monitors.conf")),
            home.join(".config/hypr/monitors.conf")
        );
        let outside = PathBuf::from("/etc/hosts");
        assert_eq!(reload_path(&outside), outside);
    }
}
