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

use eyre::{Result, bail, eyre};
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
    /// the config file that declared the entry, see [`config_identity`]
    config: PathBuf,
    keys: Vec<OwnedKey>,
}

fn records_dir() -> PathBuf {
    dirs::STATE.join("dotfiles").join("merges")
}

/// The record of the entry `id` for `target` in `config`. The same target and
/// id in another config file is another entry, with its own source and record.
pub(crate) fn record_path(target: &Path, id: &str, config: &Path) -> PathBuf {
    let key = (lexical_normalize(target), id, config_identity(config));
    records_dir().join(format!("{}.toml", hash_to_str(&key)))
}

/// What names a config file from one run to the next: its path, except that
/// `mise bootstrap remote` runs from a new staging directory each time, which
/// is left out.
fn config_identity(config: &Path) -> PathBuf {
    for dir in config.ancestors() {
        let staging = dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("mise-bootstrap."));
        if staging
            && let Some(parent) = dir.parent()
            && [Path::new("/tmp"), Path::new("/private/tmp")].contains(&parent)
            && let Ok(rest) = config.strip_prefix(dir)
        {
            return Path::new("mise-bootstrap-remote").join(rest);
        }
    }
    config.to_path_buf()
}

fn record_path_of(req: &EditRequest) -> PathBuf {
    record_path(&req.path, &req.id, &req.config_path)
}

/// The keys `req` last wrote. A missing, unreadable, or foreign record proves
/// nothing, so it reads as no keys at all and nothing is removed.
pub(crate) fn load(req: &EditRequest) -> Vec<OwnedKey> {
    let path = record_path_of(req);
    if !path.exists() {
        return vec![];
    }
    let record = file::read_to_string(&path)
        .and_then(|contents| toml::from_str::<MergeRecord>(&contents).map_err(Into::into));
    match record {
        Ok(record)
            if record.version == MERGE_RECORD_VERSION
                && record.target == lexical_normalize(&req.path)
                && record.id == req.id
                && record.config == config_identity(&req.config_path) =>
        {
            record.keys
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

/// A record written next to the one it replaces.
#[must_use]
pub(crate) struct Staged {
    path: PathBuf,
    /// the entry, for messages
    entry: String,
    /// `None` when the record in place needs no change
    file: Option<tempfile::NamedTempFile>,
}

/// Write `keys` as what `req` is about to write, without replacing the old
/// record yet. Doing this before the target changes means that a record that
/// can be neither replaced nor removed stops the apply while the two agree.
pub(crate) fn stage(req: &EditRequest, keys: Vec<OwnedKey>) -> Result<Staged> {
    let mut staged = Staged {
        path: record_path_of(req),
        entry: format!("{} in {}", req.describe_op(), req.path.display_user()),
        file: None,
    };
    let record = MergeRecord {
        version: MERGE_RECORD_VERSION,
        target: lexical_normalize(&req.path),
        id: req.id.clone(),
        config: config_identity(&req.config_path),
        keys,
    };
    if read(&staged.path).as_ref() == Some(&record) {
        return Ok(staged);
    }
    let file = (|| -> Result<tempfile::NamedTempFile> {
        let dir = staged.path.parent().expect("merge record parent");
        file::create_dir_all(dir)?;
        // created readable by its owner only, and it keeps that mode
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(toml::to_string_pretty(&record)?.as_bytes())?;
        Ok(file)
    })();
    match file {
        Ok(file) => staged.file = Some(file),
        Err(err) => staged.give_up(&err)?,
    }
    Ok(staged)
}

impl Staged {
    /// Replace the old record, once the target holds what this one says.
    pub(crate) fn commit(mut self) -> Result<()> {
        match self.file.take().map(|file| file.persist(&self.path)) {
            Some(Err(err)) => self.give_up(&err.into()),
            _ => Ok(()),
        }
    }

    /// Without a new record a key retired later stays, which only warrants a
    /// warning. The old one must not outlive it, though: it would let a later
    /// apply remove a value the application wrote.
    fn give_up(&self, err: &eyre::Report) -> Result<()> {
        remove(&self.path)?;
        warn!(
            "edits: failed to write merge record {}, so keys of {} that leave its source before the next apply stay: {err}",
            self.path.display_user(),
            self.entry,
        );
        Ok(())
    }
}

fn read(path: &Path) -> Option<MergeRecord> {
    let contents = file::read_to_string(path).ok()?;
    toml::from_str(&contents).ok()
}

/// Drop the record of `req`: whatever it wrote so far stays in the target.
pub(crate) fn forget(req: &EditRequest) -> Result<()> {
    remove(&record_path_of(req))
}

/// Drop the records of entries that are gone, so a new entry with the same
/// target and id does not take over their keys. `configs` are the loaded
/// config files and `declared` the records of the entries in them. An entry of
/// a config file that is not loaded, such as another project's, keeps its
/// record.
pub(crate) fn forget_undeclared(
    configs: &HashSet<PathBuf>,
    declared: &HashSet<PathBuf>,
) -> Result<()> {
    let configs: HashSet<PathBuf> = configs.iter().map(|path| config_identity(path)).collect();
    let dir = records_dir();
    let unlisted = |err: std::io::Error| {
        eyre!(
            "failed to list the merge records in {}: {err}",
            dir.display_user()
        )
    };
    let entries = match std::fs::read_dir(&dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries.map_err(unlisted)?,
    };
    for entry in entries {
        let path = entry.map_err(unlisted)?.path();
        if declared.contains(&path) {
            continue;
        }
        let Some(record) = read(&path) else {
            continue;
        };
        let gone = record.config.is_absolute() && !record.config.exists();
        if gone || configs.contains(&record.config) {
            remove(&path)?;
        }
    }
    Ok(())
}

/// Drop the record at `path` because its entry is unapplied. A `dry_run` says
/// so instead, when there is one.
pub(crate) fn release(path: &Path, dry_run: bool) -> Result<()> {
    if !dry_run {
        return remove(path);
    }
    if let Some(record) = read(path) {
        miseprintln!(
            "stop owning the merged keys of {} (merge:{})",
            record.target.display_user(),
            record.id
        );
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_staging_directory_of_a_remote_run_is_left_out() {
        let remote = Path::new("mise-bootstrap-remote/project/sub/mise.toml");
        for staged in [
            "/tmp/mise-bootstrap.a1/project/sub/mise.toml",
            "/private/tmp/mise-bootstrap.B2/project/sub/mise.toml",
        ] {
            assert_eq!(config_identity(Path::new(staged)), remote);
        }
        for path in [
            "/tmp/project/mise.toml",
            "/home/me/mise-bootstrap.a1/project/mise.toml",
            "/home/me/.config/mise/config.toml",
        ] {
            assert_eq!(config_identity(Path::new(path)), Path::new(path));
        }
    }
}
