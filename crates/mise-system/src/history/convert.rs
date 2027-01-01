//! Converting the local history to another Git object format.
//!
//! Git cannot fetch or push between a `sha1` and a `sha256` repository, so a
//! history follows the format of the setup repository it synchronizes with.
//! A new history takes the format Git gives any new repository; connecting a
//! repository of the other format rewrites every object of the history in
//! that format, keeping every checkpoint and its number. The original
//! repository is kept beside the converted one.

use jdx_err::{Result, WrapErr, bail};
use mise_util::file::display_path;
use mise_util::git::ObjectMap;

use super::checkpoint::Store;
use super::shadow::HistoryRepo;
use super::store::{self, Checkpoint, CommitRecord};
use super::sync::network::{FormatDiffers, Remote};
use super::sync::reconcile::Object;
use super::sync::run;

impl Store {
    /// Converts this history to `format`, the object format of the
    /// repository at `url`. The caller holds the synchronization lock and no
    /// history operation of its own.
    pub(crate) fn convert_object_format(&self, format: &str, url: &str) -> Result<()> {
        let repo = self
            .repo()
            .ok_or_else(|| jdx_err::err!("converting the history requires git"))?;
        let _lock = self.lock()?;
        // another process may have converted it while this one waited
        let current = repo.object_format()?;
        if current == format {
            return Ok(());
        }
        let state_dir = self.state_dir();
        // A running operation holds checkpoint ids in memory and commits
        // them when it finishes, so it must finish first.
        if let Some(marker) = store::read_marker_in(state_dir)? {
            bail!(
                "{url} uses Git's {format} object format, so the local history must be converted to it, but a history operation is running ({}); retry once it finishes",
                marker.command
            );
        }
        if !store::list_pending_in(state_dir)?.is_empty() {
            bail!(
                "{url} uses Git's {format} object format, so the local history must be converted to it, but an earlier history operation is unfinished; run `mise dot recover` first"
            );
        }
        let empty = repo.list_refs("refs/")?.is_empty();
        let backup = store::store_dir_in(state_dir).join(format!(
            "repo-{current}-{}.git",
            store::now_rfc3339().replace(':', "-")
        ));
        if !empty {
            info!(
                "history: converting the local history from Git's {current} object format to {format}, the format of {url}"
            );
        }
        // Each record kept only in the index cache, read before the swap.
        let mut checkpoints = vec![];
        for entry in store::load_index_in(state_dir)?.entries {
            if let Some(checkpoint) = store::read_meta_cache_in(state_dir, &entry.uuid)? {
                checkpoints.push(checkpoint);
            }
        }
        repo.convert(format, &backup, |map| {
            for checkpoint in &mut checkpoints {
                remap_checkpoint(checkpoint, map);
            }
            // recorded before the swap: an interrupted conversion is
            // finished by whoever opens the store next
            store::write_json(
                &pending_path(state_dir),
                &Pending {
                    format: format.to_string(),
                    backup: backup.clone(),
                    map: map.clone(),
                    status: Some(plan_status(state_dir, map, format)?),
                    checkpoints: std::mem::take(&mut checkpoints),
                },
            )
        })
        .wrap_err_with(|| {
            // Forgotten only while a repository is in place: an original
            // that could not be moved back is found from it on the next open.
            if HistoryRepo::path_in(state_dir).exists() {
                let _ = std::fs::remove_file(pending_path(state_dir));
            }
            format!("converting the local history to the {format} object format of {url}")
        })?;
        if empty {
            let _ = std::fs::remove_dir_all(&backup);
        } else {
            info!(
                "history: converted; the {current} original is kept at {}, which you may delete",
                display_path(&backup)
            );
        }
        finish_locked(self).wrap_err("moving the history's bookkeeping to the converted ids")
    }
}

/// Whether a conversion has recorded what is left to do.
pub(crate) fn is_pending(state_dir: &std::path::Path) -> bool {
    pending_path(state_dir).exists()
}

/// What a conversion needs to finish once the repository is swapped.
#[derive(serde::Serialize, serde::Deserialize)]
struct Pending {
    format: String,
    /// Where the original repository is moved before the copy takes its
    /// place.
    backup: std::path::PathBuf,
    map: ObjectMap,
    /// The sync status to write; `None` leaves it alone.
    #[serde(default)]
    status: Option<StatusMove>,
    /// The index cache's records, already moved to the new ids.
    checkpoints: Vec<Checkpoint>,
}

fn pending_path(state_dir: &std::path::Path) -> std::path::PathBuf {
    store::store_dir_in(state_dir).join("convert-pending.json")
}

/// Puts the original repository back when a conversion stopped after moving
/// it aside and before the copy took its place, so the store is never opened
/// without it. The conversion runs again when it is next needed. The caller
/// holds the store lock and has found no repository.
pub(crate) fn restore_interrupted_swap(state_dir: &std::path::Path) -> Result<()> {
    let path = pending_path(state_dir);
    let pending: Pending = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !pending.backup.exists() {
        return Ok(());
    }
    let repo = HistoryRepo::path_in(state_dir);
    std::fs::rename(&pending.backup, &repo).wrap_err_with(|| {
        format!(
            "restoring {} from an interrupted conversion",
            display_path(&repo)
        )
    })?;
    std::fs::remove_file(&path)?;
    warn!(
        "history: a conversion of the history's object format was interrupted; the original history is restored"
    );
    Ok(())
}

/// Finishes a conversion that was interrupted, for whoever opens the store
/// next. One that never replaced the repository is forgotten.
pub(crate) fn recover_interrupted(store: &Store) -> Result<()> {
    if store.repo().is_none() || !pending_path(store.state_dir()).exists() {
        return Ok(());
    }
    // taking the lock finishes it
    store.lock().map(drop)
}

/// Moves the bookkeeping to the converted ids, for a conversion that
/// recorded it. The caller holds the store lock; repeating it changes
/// nothing more.
pub(crate) fn finish_locked(store: &Store) -> Result<()> {
    let path = pending_path(store.state_dir());
    let pending: Pending = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let repo = store
        .repo()
        .ok_or_else(|| jdx_err::err!("converting the history requires git"))?;
    if repo.object_format()? == pending.format {
        let state_dir = store.state_dir();
        remap_state(store, &pending.map, &pending.checkpoints)
            .wrap_err("finishing a conversion of the history's object format")?;
        if let Some(plan) = &pending.status {
            write_status_move(state_dir, &pending.format, plan)?;
            // written once: a sync after this point records newer status,
            // which finishing again must not replace
            let mut done = pending;
            done.status = None;
            store::write_json(&path, &done)?;
        }
        if repo
            .ref_oid(super::shadow::HistoryRepo::HISTORY_REF)?
            .is_some()
        {
            store.rebuild_index_locked()?;
        }
    }
    std::fs::remove_file(&path)?;
    Ok(())
}

/// Fetches `branch` (only its tip with `tip`), converting the local history
/// first when the repository uses the other object format. The caller holds
/// the synchronization lock.
pub(crate) fn fetch(store: &Store, remote: &Remote<'_>, branch: &str, tip: bool) -> Result<bool> {
    let fetch = || {
        if tip {
            remote.fetch_tip(branch)
        } else {
            remote.fetch(branch)
        }
    };
    match fetch() {
        Err(error) => match error.downcast_ref::<FormatDiffers>() {
            Some(differs) => {
                store.convert_object_format(differs.format, &differs.url)?;
                fetch()
            }
            None => Err(error),
        },
        fetched => fetched,
    }
}

/// Moves the bookkeeping beside the repository to the converted ids.
fn remap_state(store: &Store, map: &ObjectMap, checkpoints: &[Checkpoint]) -> Result<()> {
    let state_dir = store.state_dir();
    let id = |old: &str| map.get(old).cloned().unwrap_or_else(|| old.to_string());

    // Checkpoint numbers are kept by uuid, which is the commit id; a record
    // made without git keeps its own uuid and exists only as its cache.
    let mut index = store::load_index_in(state_dir)?;
    index.annotation_head = index.annotation_head.as_deref().map(id);
    for entry in &mut index.entries {
        entry.uuid = id(&entry.uuid);
        entry.commit = id(&entry.commit);
    }
    store::write_index_in(state_dir, &index)?;
    store::clear_meta_caches_in(state_dir)?;
    for checkpoint in checkpoints {
        store::write_meta_cache_in(state_dir, checkpoint)?;
    }

    if let Some(repo) = store.repo() {
        let mut held = super::held::Held::load(repo)?;
        held.remap(|object| remap_object(object, map));
        held.save(repo)?;
    }

    // caches that name objects of the old format, each rebuilt when missing
    for cache in ["encryption.json", "declarations.json"] {
        let path = store::index_dir_in(state_dir).join(cache);
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).wrap_err_with(|| format!("removing {}", display_path(&path)));
            }
            _ => {}
        }
    }

    Ok(())
}

/// The sync status as the conversion leaves it, decided before the swap
/// and written as it is however often finishing is repeated.
#[derive(serde::Serialize, serde::Deserialize)]
struct StatusMove {
    status: run::SyncStatus,
    /// Decisions set aside, for the format converted from.
    set_aside: Decisions,
    from: String,
}

/// Plans moving the sync status to the converted ids.
fn plan_status(state_dir: &std::path::Path, map: &ObjectMap, to: &str) -> Result<StatusMove> {
    let id = |old: &str| map.get(old).cloned().unwrap_or_else(|| old.to_string());
    // Conflicts and pending applications are found again by the next sync.
    // A decision names the versions it chose by id, some of them only ever
    // computed (an encrypted file's plaintext), so it cannot be moved. It is
    // set aside instead, and valid again if the history returns to the
    // format it was made in, as when a new origin is refused.
    let mut status = run::read_status(state_dir)?;
    let set_aside = Decisions {
        resolutions: std::mem::take(&mut status.resolutions),
        conflicts: std::mem::take(&mut status.conflicts),
    };
    status.pending_applications.clear();
    status.upstream_commit = status.upstream_commit.as_deref().map(id);
    if let Ok(bytes) = std::fs::read(decisions_path(state_dir, to))
        && let Ok(decisions) = serde_json::from_slice::<Decisions>(&bytes)
    {
        status.resolutions = decisions.resolutions;
        status.conflicts = decisions.conflicts;
    }
    if !set_aside.resolutions.is_empty() {
        warn!(
            "history: {} conflict decision(s) were made before the conversion; `mise dot status` lists the conflicts to decide again",
            set_aside.resolutions.len()
        );
    }
    Ok(StatusMove {
        status,
        set_aside,
        from: if to == "sha256" { "sha1" } else { "sha256" }.to_string(),
    })
}

/// Writes a planned status move. Repeating it changes nothing more.
fn write_status_move(state_dir: &std::path::Path, to: &str, plan: &StatusMove) -> Result<()> {
    if !plan.set_aside.resolutions.is_empty() || !plan.set_aside.conflicts.is_empty() {
        store::write_json(&decisions_path(state_dir, &plan.from), &plan.set_aside)?;
    }
    run::write_status(state_dir, &plan.status)?;
    match std::fs::remove_file(decisions_path(state_dir, to)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Conflict decisions set aside by a conversion, valid in the format they
/// were made in.
#[derive(serde::Serialize, serde::Deserialize)]
struct Decisions {
    resolutions: std::collections::BTreeMap<String, run::Resolution>,
    conflicts: Vec<super::sync::reconcile::Conflict>,
}

fn decisions_path(state_dir: &std::path::Path, format: &str) -> std::path::PathBuf {
    store::store_dir_in(state_dir).join(format!("decisions-{format}.json"))
}

fn remap_checkpoint(checkpoint: &mut Checkpoint, map: &ObjectMap) {
    let remap = |value: &mut String| {
        if let Some(new) = map.get(value.as_str()) {
            *value = new.clone();
        }
    };
    remap(&mut checkpoint.uuid);
    checkpoint.tree.snapshot.as_mut().map(remap);
    checkpoint.changes.since.as_mut().map(remap);
    if let Some(operation) = &mut checkpoint.operation {
        for value in [
            &mut operation.before,
            &mut operation.to,
            &mut operation.undoes,
            &mut operation.applied,
        ] {
            value.as_mut().map(remap);
        }
        for source in &mut operation.sources {
            remap(&mut source.checkpoint);
        }
    }
}

fn remap_object(object: &mut Object, map: &ObjectMap) {
    if object.0 == "160000" {
        object.1 = mise_util::git::gitlink_id(&object.1, format_of(map));
    } else if let Some(new) = map.get(&object.1) {
        object.1 = new.clone();
    }
}

/// The new format, read from the length of any converted id.
fn format_of(map: &ObjectMap) -> &'static str {
    match map.values().next().map(String::len) {
        Some(64) => "sha256",
        _ => "sha1",
    }
}

/// Moves the references in a commit message's trailers to the converted
/// ids: the commits an operation record or an annotation names. The rest of
/// the message, a description included, is kept as it was written.
pub(crate) fn rewrite_message(text: &[u8], map: &ObjectMap) -> Vec<u8> {
    let Ok(message) = std::str::from_utf8(text) else {
        return text.to_vec();
    };
    let id = |old: &str| map.get(old).cloned().unwrap_or_else(|| old.to_string());
    let record = HistoryRepo::RECORD_TRAILER;
    let annotation = HistoryRepo::ANNOTATION_TRAILER;
    let mut lines: Vec<String> = message.split('\n').map(str::to_owned).collect();
    if let Some(position) = lines.iter().rposition(|line| line.starts_with(record))
        && let Ok(mut parsed) =
            serde_json::from_str::<CommitRecord>(&lines[position][record.len()..])
        && let Some(operation) = parsed.operation.as_mut()
    {
        for field in [
            &mut operation.before,
            &mut operation.to,
            &mut operation.undoes,
            &mut operation.applied,
        ] {
            *field = field.as_deref().map(id);
        }
        for source in &mut operation.sources {
            source.checkpoint = id(&source.checkpoint);
        }
        if let Ok(json) = serde_json::to_string(&parsed) {
            lines[position] = format!("{record}{json}");
        }
    }
    if let Some(position) = lines.iter().rposition(|line| line.starts_with(annotation))
        && let Ok(mut value) =
            serde_json::from_str::<serde_json::Value>(&lines[position][annotation.len()..])
        && let Some(target) = value.get_mut(0)
        && let Some(old) = target.as_str()
        && map.contains_key(old)
    {
        *target = serde_json::Value::String(id(old));
        if let Ok(json) = serde_json::to_string(&value) {
            lines[position] = format!("{annotation}{json}");
        }
    }
    lines.join("\n").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store with a few checkpoints, numbered by its index.
    fn store_with_checkpoints() -> Result<Option<(tempfile::TempDir, Store)>> {
        let temp = tempfile::tempdir()?;
        let store = Store::open_in(temp.path())?;
        let Some(repo) = store.repo() else {
            return Ok(None);
        };
        if repo.object_format()? != "sha1" {
            return Ok(None);
        }
        let tree = repo.empty_object("tree")?;
        for i in 0..3 {
            let checkpoint =
                super::super::checkpoint::test_checkpoint(&format!("checkpoint-{i}"), Some(&tree));
            repo.write_checkpoint(Some(&tree), &checkpoint)?;
        }
        store.rebuild_index()?;
        Ok(Some((temp, store)))
    }

    fn numbered(store: &Store) -> Result<Vec<(u64, usize)>> {
        Ok(store::load_index_in(store.state_dir())?
            .entries
            .iter()
            .map(|entry| (entry.id, entry.uuid.len()))
            .collect())
    }

    #[test]
    fn conversion_keeps_checkpoint_numbers() -> Result<()> {
        let Some((_temp, store)) = store_with_checkpoints()? else {
            return Ok(());
        };
        let before = numbered(&store)?;
        store.convert_object_format("sha256", "file:///origin.git")?;
        let after = numbered(&store)?;
        assert_eq!(after.len(), before.len());
        for ((old_id, old_len), (new_id, new_len)) in before.iter().zip(&after) {
            assert_eq!((old_id, *old_len, *new_len), (new_id, 40, 64));
        }
        assert!(!pending_path(store.state_dir()).exists());
        Ok(())
    }

    #[test]
    fn an_interrupted_conversion_is_finished_by_the_next_open() -> Result<()> {
        let Some((temp, store)) = store_with_checkpoints()? else {
            return Ok(());
        };
        let repo = store.repo().unwrap();
        let backup = temp.path().join("backup.git");
        // swapped, then stopped before the bookkeeping moved
        repo.convert("sha256", &backup, |map| {
            store::write_json(
                &pending_path(store.state_dir()),
                &Pending {
                    format: "sha256".into(),
                    backup: backup.clone(),
                    map: map.clone(),
                    status: None,
                    checkpoints: vec![],
                },
            )
        })?;
        assert!(numbered(&store)?.iter().all(|(_, len)| *len == 40));
        let reopened = Store::open_in(temp.path())?;
        assert!(numbered(&reopened)?.iter().all(|(_, len)| *len == 64));
        assert!(!pending_path(temp.path()).exists());
        Ok(())
    }

    #[test]
    fn a_conversion_stopped_between_its_renames_restores_the_original() -> Result<()> {
        let Some((temp, store)) = store_with_checkpoints()? else {
            return Ok(());
        };
        let before = numbered(&store)?;
        let repo = HistoryRepo::path_in(temp.path());
        let backup = store::store_dir_in(temp.path()).join("repo-sha1-backup.git");
        store::write_json(
            &pending_path(temp.path()),
            &Pending {
                format: "sha256".into(),
                backup: backup.clone(),
                map: ObjectMap::new(),
                status: None,
                checkpoints: vec![],
            },
        )?;
        // the original moved aside, the copy not yet in its place
        std::fs::rename(&repo, &backup)?;
        drop(store);
        let reopened = Store::open_in(temp.path())?;
        assert_eq!(reopened.repo().unwrap().object_format()?, "sha1");
        assert_eq!(numbered(&reopened)?, before);
        assert!(!backup.exists());
        assert!(!pending_path(temp.path()).exists());
        Ok(())
    }

    #[test]
    fn an_open_store_finishes_a_conversion_before_using_the_index() -> Result<()> {
        let Some((temp, store)) = store_with_checkpoints()? else {
            return Ok(());
        };
        let before = numbered(&store)?;
        let repo = store.repo().unwrap();
        // swapped by another store, which stopped before the bookkeeping
        repo.convert("sha256", &temp.path().join("backup.git"), |map| {
            store::write_json(
                &pending_path(store.state_dir()),
                &Pending {
                    format: "sha256".into(),
                    backup: temp.path().join("backup.git"),
                    map: map.clone(),
                    status: None,
                    checkpoints: vec![],
                },
            )
        })?;
        drop(store.lock()?);
        let after = numbered(&store)?;
        assert_eq!(
            after.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            before.iter().map(|(id, _)| *id).collect::<Vec<_>>()
        );
        assert!(after.iter().all(|(_, len)| *len == 64));
        Ok(())
    }

    #[test]
    fn decisions_set_aside_return_with_their_format() -> Result<()> {
        let Some((_temp, store)) = store_with_checkpoints()? else {
            return Ok(());
        };
        let state_dir = store.state_dir();
        let mut status = run::read_status(state_dir)?;
        status.resolutions.insert(
            "home/.file".into(),
            run::Resolution {
                local: Some(("100644".into(), "a".repeat(40))),
                remote: None,
                live: None,
                take_remote: true,
                local_mode: None,
                remote_mode: None,
                live_mode: None,
                keep_live: false,
            },
        );
        run::write_status(state_dir, &status)?;
        // a new origin of the other format, then the previous one again
        store.convert_object_format("sha256", "file:///new.git")?;
        assert!(run::read_status(state_dir)?.resolutions.is_empty());
        store.convert_object_format("sha1", "file:///previous.git")?;
        let status = run::read_status(state_dir)?;
        assert_eq!(status.resolutions.len(), 1);
        assert!(status.resolutions["home/.file"].take_remote);
        assert!(!decisions_path(state_dir, "sha1").exists());
        Ok(())
    }

    #[test]
    fn finishing_a_status_move_again_changes_nothing() -> Result<()> {
        let Some((_temp, store)) = store_with_checkpoints()? else {
            return Ok(());
        };
        let state_dir = store.state_dir();
        let mut status = run::read_status(state_dir)?;
        status.resolutions.insert(
            "home/.file".into(),
            run::Resolution {
                local: Some(("100644".into(), "a".repeat(40))),
                remote: None,
                live: None,
                take_remote: false,
                local_mode: None,
                remote_mode: None,
                live_mode: None,
                keep_live: false,
            },
        );
        run::write_status(state_dir, &status)?;
        store.convert_object_format("sha256", "file:///new.git")?;
        // converting back restores them; then the journal is replayed, as
        // after a stop between writing the status and removing the journal
        let repo = store.repo().unwrap();
        let backup = store::store_dir_in(state_dir).join("back.git");
        let _lock = store.lock()?;
        repo.convert("sha1", &backup, |map| {
            store::write_json(
                &pending_path(state_dir),
                &Pending {
                    format: "sha1".into(),
                    backup: backup.clone(),
                    map: map.clone(),
                    status: Some(plan_status(state_dir, map, "sha1")?),
                    checkpoints: vec![],
                },
            )
        })?;
        let journal = std::fs::read(pending_path(state_dir))?;
        for _ in 0..2 {
            std::fs::write(pending_path(state_dir), &journal)?;
            finish_locked(&store)?;
            let status = run::read_status(state_dir)?;
            assert_eq!(status.resolutions.len(), 1);
            assert!(!decisions_path(state_dir, "sha1").exists());
            assert!(!decisions_path(state_dir, "sha256").exists());
        }
        Ok(())
    }

    #[test]
    fn an_open_during_the_swap_waits_and_creates_nothing() -> Result<()> {
        let Some((temp, store)) = store_with_checkpoints()? else {
            return Ok(());
        };
        let before = numbered(&store)?;
        let repo = HistoryRepo::path_in(temp.path());
        let aside = store::store_dir_in(temp.path()).join("aside.git");
        // a conversion between its renames, holding the store lock
        let lock = store.lock()?;
        std::fs::rename(&repo, &aside)?;
        let state_dir = temp.path().to_path_buf();
        let opener = std::thread::spawn(move || Store::open_in(&state_dir).map(|_| ()));
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(
            !repo.exists(),
            "an open created a repository during the swap"
        );
        assert!(!opener.is_finished());
        std::fs::rename(&aside, &repo)?;
        drop(lock);
        opener.join().unwrap()?;
        assert_eq!(numbered(&Store::open_in(temp.path())?)?, before);
        Ok(())
    }

    #[test]
    fn a_capture_after_an_unfinished_conversion_keeps_checkpoint_numbers() -> Result<()> {
        use crate::history::checkpoint::{Draft, Outcome};
        use crate::history::store::Trigger;
        use crate::history::tracked::TrackedSet;
        let Some((temp, store)) = store_with_checkpoints()? else {
            return Ok(());
        };
        let before: Vec<u64> = numbered(&store)?.iter().map(|(id, _)| *id).collect();
        let repo = store.repo().unwrap();
        // swapped, then the index write failed; the store stays open, as a
        // watcher's does
        repo.convert("sha256", &temp.path().join("backup.git"), |map| {
            store::write_json(
                &pending_path(store.state_dir()),
                &Pending {
                    format: "sha256".into(),
                    backup: temp.path().join("backup.git"),
                    map: map.clone(),
                    status: None,
                    checkpoints: vec![],
                },
            )
        })?;
        let mut draft = Draft::new(Trigger::Agent);
        draft.description = Some("after the conversion".into());
        let Outcome::Created(entry) = store.attempt(&TrackedSet::default(), draft)? else {
            panic!("no checkpoint was created");
        };
        let after = numbered(&store)?;
        assert_eq!(
            after
                .iter()
                .map(|(id, _)| *id)
                .take(before.len())
                .collect::<Vec<_>>(),
            before
        );
        assert!(after.iter().all(|(_, len)| *len == 64));
        assert!(entry.id > *before.iter().max().unwrap());
        assert!(!pending_path(store.state_dir()).exists());
        Ok(())
    }

    #[test]
    fn opening_before_the_lock_never_creates_a_repository() -> Result<()> {
        let Some((temp, store)) = store_with_checkpoints()? else {
            return Ok(());
        };
        let repo = HistoryRepo::path_in(temp.path());
        let aside = store::store_dir_in(temp.path()).join("aside.git");
        let lock = store.lock()?;
        // an open that found the repository and is probing it when the
        // conversion moves it away
        let found = mise_util::git::GitPlumbing::new(repo.clone());
        std::fs::rename(&repo, &aside)?;
        assert!(
            found
                .run(mise_util::git::PlumbingCall::new([
                    "rev-parse",
                    "--is-bare-repository"
                ]))
                .is_err()
        );
        // and one that starts once it is gone
        assert!(HistoryRepo::open_existing_in(temp.path())?.is_none());
        assert!(
            !repo.exists(),
            "opening created a repository during the swap"
        );
        std::fs::rename(&aside, &repo)?;
        drop(lock);
        Ok(())
    }

    #[test]
    fn taking_the_sync_lock_finishes_a_recorded_conversion() -> Result<()> {
        let Some((temp, store)) = store_with_checkpoints()? else {
            return Ok(());
        };
        let state_dir = store.state_dir();
        let mut status = run::read_status(state_dir)?;
        status.last_error = Some("before".into());
        run::write_status(state_dir, &status)?;
        let repo = store.repo().unwrap();
        repo.convert("sha256", &temp.path().join("backup.git"), |map| {
            store::write_json(
                &pending_path(state_dir),
                &Pending {
                    format: "sha256".into(),
                    backup: temp.path().join("backup.git"),
                    map: map.clone(),
                    status: Some(plan_status(state_dir, map, "sha256")?),
                    checkpoints: vec![],
                },
            )
        })?;
        // a sync or pull starting now sees the conversion's status first
        let lock = run::lock_in(state_dir)?;
        assert!(!pending_path(state_dir).exists());
        assert!(numbered(&store)?.iter().all(|(_, len)| *len == 64));
        let mut status = run::read_status(state_dir)?;
        assert_eq!(status.last_error.as_deref(), Some("before"));
        // what it then records is not replaced later
        status.last_error = Some("newer".into());
        run::write_status(state_dir, &status)?;
        drop(lock);
        drop(store.lock()?);
        assert_eq!(
            run::read_status(state_dir)?.last_error.as_deref(),
            Some("newer")
        );
        Ok(())
    }

    #[test]
    fn a_sync_waits_for_a_conversion_it_cannot_finish() -> Result<()> {
        let Some((temp, store)) = store_with_checkpoints()? else {
            return Ok(());
        };
        let state_dir = store.state_dir();
        // recorded for a format the repository does not have, as when the
        // repository could not be opened to finish it
        store::write_json(
            &pending_path(state_dir),
            &Pending {
                format: "sha256".into(),
                backup: temp.path().join("backup.git"),
                map: ObjectMap::new(),
                status: None,
                checkpoints: vec![],
            },
        )?;
        let repo = HistoryRepo::path_in(state_dir);
        let aside = temp.path().join("aside.git");
        std::fs::rename(&repo, &aside)?;
        // an unusable repository: a file where the directory belongs
        std::fs::write(&repo, "")?;
        let error = run::lock_in(state_dir).unwrap_err().to_string();
        assert!(error.contains("unfinished"), "{error}");
        assert!(pending_path(state_dir).exists());
        Ok(())
    }

    #[test]
    fn a_running_operation_stops_the_conversion() -> Result<()> {
        let Some((_temp, store)) = store_with_checkpoints()? else {
            return Ok(());
        };
        store::write_marker_in(
            store.state_dir(),
            &store::OperationMarker {
                uuid: "operation".into(),
                kind: store::OperationKind::Capture,
                started_at: store::now_rfc3339(),
                command: "dot capture -- make".into(),
            },
        )?;
        let error = store
            .convert_object_format("sha256", "file:///origin.git")
            .unwrap_err()
            .to_string();
        assert!(error.contains("dot capture -- make"), "{error}");
        assert_eq!(store.repo().unwrap().object_format()?, "sha1");
        Ok(())
    }

    #[test]
    fn only_trailer_references_are_rewritten() {
        let old = "a".repeat(40);
        let new = "b".repeat(64);
        let map = ObjectMap::from([(old.clone(), new.clone())]);
        let text = format!(
            "describes {old}\n\nMise-Annotation: [\"{old}\",{{\"description\":\"{old}\"}}]"
        );
        let rewritten = String::from_utf8(rewrite_message(text.as_bytes(), &map)).unwrap();
        assert_eq!(
            rewritten,
            format!(
                "describes {old}\n\nMise-Annotation: [\"{new}\",{{\"description\":\"{old}\"}}]"
            )
        );
    }
}
