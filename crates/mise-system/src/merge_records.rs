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

use jdx_err::{Result, bail, err};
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
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct MergeRecord {
    version: u8,
    pub target: PathBuf,
    pub id: String,
    /// the config file that declared the entry, see [`config_identity`]
    pub config: PathBuf,
    /// the `[dotfile_groups]` table that declared it
    pub group: Option<String>,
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
/// is left out, and that a dry run for an account reads a temporary copy of the
/// configuration, `.config-*/config`, instead of the `config` a real run keeps
/// in the account's state.
pub(crate) fn config_identity(config: &Path) -> PathBuf {
    let account = dirs::STATE.join("bootstrap-user");
    let is_account =
        |dir: &Path| dir == account || account.canonicalize().is_ok_and(|account| dir == account);
    for dir in config.ancestors() {
        if let (Some(name), Some(parent)) = (dir.file_name(), dir.parent())
            && name.to_string_lossy().starts_with(".config-")
            && is_account(parent)
            && let Ok(rest) = config.strip_prefix(dir)
        {
            return parent.join(rest);
        }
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

/// The record of an entry that is about to write its target.
#[must_use]
pub(crate) struct Staged {
    path: PathBuf,
    /// the entry, for messages
    entry: String,
    /// the record before this apply, when it is no longer the one in place
    old: Option<MergeRecord>,
    /// `None` when the record in place says the same
    new: Option<MergeRecord>,
}

/// Prepare the record of `keys` as what `req` is about to write. Until that is
/// committed, the record in place holds only the keys that the write leaves as
/// they are: those are mise's before and after it, so an apply that stops in
/// between never leaves a record that lets a later one remove a value the
/// application wrote. A record that can be neither replaced nor removed is an
/// error, while the target is still unchanged.
pub(crate) fn stage(req: &EditRequest, keys: Vec<OwnedKey>) -> Result<Staged> {
    let path = record_path_of(req);
    let new = MergeRecord {
        version: MERGE_RECORD_VERSION,
        target: lexical_normalize(&req.path),
        id: req.id.clone(),
        config: config_identity(&req.config_path),
        group: req.group.clone(),
        keys,
    };
    let mut staged = Staged {
        path,
        entry: format!("{} in {}", req.describe_op(), req.path.display_user()),
        old: None,
        new: None,
    };
    let Some(old) = read(&staged.path).filter(|old| old.version == MERGE_RECORD_VERSION) else {
        // it proves nothing now, but might be readable again later
        remove(&staged.path)?;
        staged.new = Some(new);
        return Ok(staged);
    };
    if old == new {
        return Ok(staged);
    }
    let mut kept = old.clone();
    kept.keys.retain(|key| new.keys.contains(key));
    if kept.keys.len() < old.keys.len() {
        if let Err(err) = write(&staged.path, &kept) {
            debug!(
                "edits: failed to write merge record {}: {err}",
                staged.path.display_user()
            );
            remove(&staged.path)?;
        }
        staged.old = Some(old);
    }
    staged.new = Some(new);
    Ok(staged)
}

impl Staged {
    /// Write the new record, once the target holds what it says. Without it a
    /// key retired later stays, which only warrants a warning.
    pub(crate) fn commit(self) {
        if let Some(new) = &self.new {
            self.write(new);
        }
    }

    /// Put the old record back, after the target turned out to stay as it was.
    pub(crate) fn restore(self) {
        if let Some(old) = &self.old {
            self.write(old);
        }
    }

    fn write(&self, record: &MergeRecord) {
        if let Err(err) = write(&self.path, record) {
            warn!(
                "edits: failed to write merge record {}, so keys of {} that leave its source before the next apply may stay: {err}",
                self.path.display_user(),
                self.entry,
            );
        }
    }
}

fn write(path: &Path, record: &MergeRecord) -> Result<()> {
    let dir = path.parent().expect("merge record parent");
    file::create_dir_all(dir)?;
    // created readable by its owner only, and it keeps that mode
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(toml::to_string_pretty(record)?.as_bytes())?;
    file.persist(path)?;
    Ok(())
}

fn read(path: &Path) -> Option<MergeRecord> {
    let contents = file::read_to_string(path).ok()?;
    toml::from_str(&contents).ok()
}

/// Every record with its path, or `None` in place of one that cannot be read.
pub(crate) fn list() -> Result<Vec<(PathBuf, Option<MergeRecord>)>> {
    let dir = records_dir();
    let unlisted = |err: std::io::Error| {
        err!(
            "failed to list the merge records in {}: {err}",
            dir.display_user()
        )
    };
    let entries = match std::fs::read_dir(&dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        entries => entries.map_err(unlisted)?,
    };
    let mut records = vec![];
    for entry in entries {
        let path = entry.map_err(unlisted)?.path();
        // leaves out what an interrupted write left behind
        if path.extension().is_some_and(|ext| ext == "toml") {
            let record = read(&path);
            records.push((path, record));
        }
    }
    records.sort_by(|(a, _), (b, _)| a.cmp(b));
    Ok(records)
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
    for (path, record) in list()? {
        // one that cannot be read may be another project's
        let Some(record) = record else { continue };
        let gone = record.config.is_absolute() && !record.config.exists();
        if !declared.contains(&path) && (gone || configs.contains(&record.config)) {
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
    match read(path) {
        Some(record) => miseprintln!(
            "stop owning the merged keys of {} (merge:{})",
            record.target.display_user(),
            record.id
        ),
        None if path.symlink_metadata().is_ok() => miseprintln!(
            "remove merge record {}, which cannot be read",
            path.display_user()
        ),
        None => {}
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
    fn a_dry_run_for_an_account_reads_the_records_of_a_real_one() {
        let account = dirs::STATE.join("bootstrap-user");
        let kept = account.join("config/sub/mise.toml");
        let staged = account.join(".config-a1/config/sub/mise.toml");
        assert_eq!(config_identity(&staged), kept);
        assert_eq!(config_identity(&kept), kept);
        let elsewhere = Path::new("/home/me/bootstrap-user/.config-a1/config/mise.toml");
        assert_eq!(config_identity(elsewhere), elsewhere);
    }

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
