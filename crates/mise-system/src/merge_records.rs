//! What each `prune = true` merge entry last wrote to its target.
//!
//! A merge owns the keys in its source, but the target does not say which of
//! its keys those are. This record does, so a key that leaves the source can
//! be taken out of the target again. It holds the path of every key and a
//! digest of its value, never the value, and only its owner can read it.
//!
//! Only entries that ask for pruning have a record. A key is claimed by an
//! apply that ran with `prune = true`, so turning the option on never removes
//! a key that left the source before that.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use eyre::{Result, bail};
use mise_util::hash::hash_to_str;
use mise_util::path::PathExt;
use mise_util::structured_merge::OwnedKey;
use mise_util::{dirs, file};
use serde::{Deserialize, Serialize};

use crate::edits::EditRequest;
use crate::files::lexical_normalize;

const MERGE_RECORD_VERSION: u8 = 1;

/// New fields must default, so a record written by an older mise still loads;
/// bump the version only for an incompatible change.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct MergeRecord {
    version: u8,
    target: PathBuf,
    id: String,
    /// the config file that declared the entry
    config: PathBuf,
    keys: Vec<OwnedKey>,
}

fn records_dir() -> PathBuf {
    dirs::STATE.join("dotfiles").join("merges")
}

fn record_path(req: &EditRequest) -> PathBuf {
    let key = (lexical_normalize(&req.path), &req.id);
    records_dir().join(format!("{}.toml", hash_to_str(&key)))
}

/// The keys `req` last wrote. A missing, unreadable, or foreign record proves
/// nothing, so it reads as no keys at all and nothing is removed. Neither does
/// one of the same target and id in another config file: that is another
/// entry, with another source.
pub(crate) fn load(req: &EditRequest) -> Vec<OwnedKey> {
    let path = record_path(req);
    if !path.exists() {
        return vec![];
    }
    let record = file::read_to_string(&path)
        .and_then(|contents| toml::from_str::<MergeRecord>(&contents).map_err(Into::into));
    match record {
        Ok(record)
            if record.version == MERGE_RECORD_VERSION
                && record.target == lexical_normalize(&req.path)
                && record.id == req.id =>
        {
            if record.config == req.config_path {
                record.keys
            } else {
                vec![]
            }
        }
        Ok(_) => {
            warn!(
                "edits: ignoring invalid merge record {}",
                path.display_user()
            );
            vec![]
        }
        Err(err) => {
            warn!(
                "edits: failed to read merge record {}: {err}",
                path.display_user()
            );
            vec![]
        }
    }
}

/// Record `keys` as what `req` last wrote. Without a new record a key retired
/// later stays, which only warrants a warning. The old one must not outlive
/// it, though: it would let a later apply remove a value the application wrote.
pub(crate) fn save(req: &EditRequest, keys: Vec<OwnedKey>) -> Result<()> {
    let path = record_path(req);
    let record = MergeRecord {
        version: MERGE_RECORD_VERSION,
        target: lexical_normalize(&req.path),
        id: req.id.clone(),
        config: req.config_path.clone(),
        keys,
    };
    let current = file::read_to_string(&path)
        .ok()
        .and_then(|contents| toml::from_str::<MergeRecord>(&contents).ok());
    if current.as_ref() == Some(&record) {
        return Ok(());
    }
    let result = (|| -> Result<()> {
        let dir = path.parent().expect("merge record parent");
        file::create_dir_all(dir)?;
        // created readable by its owner only, and it keeps that mode
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(toml::to_string_pretty(&record)?.as_bytes())?;
        tmp.persist(&path)?;
        Ok(())
    })();
    if let Err(err) = result {
        remove(&path)?;
        warn!(
            "edits: failed to write merge record {}, so keys that leave the source of {} before the next apply stay in {}: {err}",
            path.display_user(),
            req.describe_op(),
            req.path.display_user()
        );
    }
    Ok(())
}

/// Drop the record of `req`: whatever it wrote so far stays in the target.
pub(crate) fn forget(req: &EditRequest) -> Result<()> {
    remove(&record_path(req))
}

/// Drop the records of entries that are gone, so a new entry with the same
/// target and id does not take over their keys. `configs` are the loaded
/// config files and `declared` the edits in them. An entry of a config file
/// that is not loaded, such as another project's, keeps its record.
pub(crate) fn forget_undeclared(
    configs: &HashSet<PathBuf>,
    declared: &[EditRequest],
) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(records_dir()) else {
        return Ok(());
    };
    let declared: HashSet<PathBuf> = declared.iter().map(record_path).collect();
    for path in entries.flatten().map(|entry| entry.path()) {
        if declared.contains(&path) {
            continue;
        }
        let Some(record) = file::read_to_string(&path)
            .ok()
            .and_then(|contents| toml::from_str::<MergeRecord>(&contents).ok())
        else {
            continue;
        };
        if configs.contains(&record.config) || !record.config.exists() {
            remove(&path)?;
        }
    }
    Ok(())
}

fn remove(path: &Path) -> Result<()> {
    // looked up first, as removing nothing from a read-only state directory
    // would fail too
    let result = path
        .symlink_metadata()
        .and_then(|_| std::fs::remove_file(path));
    match result {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => bail!(
            "failed to remove merge record {}: {err}; delete it, or a later apply with prune = true may remove keys mise no longer owns",
            path.display_user()
        ),
        _ => Ok(()),
    }
}
