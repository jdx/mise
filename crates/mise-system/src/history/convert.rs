//! Converting the local history to another Git object format.
//!
//! Git cannot fetch or push between a `sha1` and a `sha256` repository, so a
//! history follows the format of the setup repository it synchronizes with.
//! A new history takes the format Git gives any new repository; connecting a
//! repository of the other format rewrites every object of the history in
//! that format, keeping every checkpoint and its number. The original
//! repository is kept beside the converted one.

use eyre::{Result, WrapErr};
use mise_util::file::display_path;
use mise_util::git::ObjectMap;

use super::checkpoint::Store;
use super::store::{self, Checkpoint};
use super::sync::network::{FormatDiffers, Remote};
use super::sync::reconcile::Object;
use super::sync::run;

impl Store {
    /// Converts this history to `format`, the object format of the
    /// repository at `url`. The caller holds the synchronization lock.
    pub(crate) fn convert_object_format(&self, format: &str, url: &str) -> Result<()> {
        let repo = self
            .repo()
            .ok_or_else(|| eyre::eyre!("converting the history requires git"))?;
        let _lock = self.lock()?;
        // another process may have converted it while this one waited
        let current = repo.object_format()?;
        if current == format {
            return Ok(());
        }
        let state_dir = self.state_dir();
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
        let map = repo.convert(format, &backup).wrap_err_with(|| {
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
        remap_state(self, &map)?;
        if !empty {
            self.rebuild_index_locked()?;
        }
        Ok(())
    }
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
fn remap_state(store: &Store, map: &ObjectMap) -> Result<()> {
    let state_dir = store.state_dir();
    let id = |old: &str| map.get(old).cloned().unwrap_or_else(|| old.to_string());

    // Checkpoint numbers are kept by uuid, which is the commit id; a record
    // made without git keeps its own uuid and exists only as its cache.
    let mut index = store::load_index_in(state_dir)?;
    let mut checkpoints = vec![];
    for entry in &mut index.entries {
        if let Some(mut checkpoint) = store::read_meta_cache_in(state_dir, &entry.uuid)? {
            remap_checkpoint(&mut checkpoint, map);
            checkpoints.push(checkpoint);
        }
        entry.uuid = id(&entry.uuid);
        entry.commit = id(&entry.commit);
    }
    store::write_index_in(state_dir, &index)?;
    store::clear_meta_caches_in(state_dir)?;
    for checkpoint in &checkpoints {
        store::write_meta_cache_in(state_dir, checkpoint)?;
    }

    // an operation in progress commits these later
    for (_, mut pending) in store::list_pending_in(state_dir)? {
        remap_checkpoint(&mut pending.checkpoint, map);
        store::write_pending_in(state_dir, &pending)?;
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

    // Conflicts and pending applications are found again by the next sync.
    // A decision names the versions it chose by id, some of them only ever
    // computed (an encrypted file's plaintext), so it is asked again.
    let mut status = run::read_status(state_dir)?;
    if !status.resolutions.is_empty() {
        warn!(
            "history: {} conflict decision(s) were made before the conversion; `mise dot status` lists the conflicts to decide again",
            status.resolutions.len()
        );
    }
    status.resolutions.clear();
    status.conflicts.clear();
    status.pending_applications.clear();
    status.upstream_commit = status.upstream_commit.as_deref().map(id);
    run::write_status(state_dir, &status)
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

/// Replaces every id in `text` that `map` converts: the trailers of a
/// commit message name the commits an operation or annotation refers to.
pub(crate) fn rewrite_ids(text: &[u8], map: &ObjectMap) -> Vec<u8> {
    let Some(len) = map.keys().next().map(String::len) else {
        return text.to_vec();
    };
    let mut out = Vec::with_capacity(text.len());
    let mut start = 0;
    while start < text.len() {
        let run = text[start..]
            .iter()
            .take_while(|byte| byte.is_ascii_hexdigit())
            .count();
        if run == 0 {
            out.push(text[start]);
            start += 1;
            continue;
        }
        let token = &text[start..start + run];
        match std::str::from_utf8(token)
            .ok()
            .and_then(|token| map.get(token))
        {
            Some(new) if run == len => out.extend_from_slice(new.as_bytes()),
            _ => out.extend_from_slice(token),
        }
        start += run;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_known_ids_are_rewritten() {
        let old = "a".repeat(40);
        let map = ObjectMap::from([(old.clone(), "b".repeat(64))]);
        let text = format!(
            "Mise-Annotation: [\"{old}\",{{}}]\n{old}f {}",
            "a".repeat(39)
        );
        let rewritten = String::from_utf8(rewrite_ids(text.as_bytes(), &map)).unwrap();
        assert_eq!(
            rewritten,
            format!(
                "Mise-Annotation: [\"{}\",{{}}]\n{old}f {}",
                "b".repeat(64),
                "a".repeat(39)
            )
        );
    }
}
