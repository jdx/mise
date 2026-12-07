//! The directory a history's `home/` streams were captured from.
//!
//! **A history saved from one home is not the live state of another.** The
//! `home/` root follows `~`, which `MISE_TILDE_HOME` can move. Once it moves,
//! the files saved under `home/` are not where the new home has them, and a
//! capture that read the new home would record every one of them as deleted
//! or reverted, which synchronization then publishes. So after a move a
//! capture that would read any of them is refused, protective ones included,
//! until `mise dot save --rehome` says the new home now holds them. Refusing
//! the whole capture, rather than carrying those streams, keeps every other
//! part of history (rollback's preimages, files first tracked in the new
//! home, the notices about held streams) working as it does without a move.
//!
//! The record is written once a capture made from the home it names has
//! succeeded, so one that fails leaves a move unconfirmed; a new history's is
//! written first, as it has nothing saved to protect. A history with no record
//! was saved before `~` could move, from the home directory itself.

use std::path::{Path, PathBuf};

use eyre::Result;
use serde::{Deserialize, Serialize};

use super::shadow::HistoryRepo;

/// Beside the checkpoint index, outside the repository it describes.
fn path(repo: &HistoryRepo) -> PathBuf {
    repo.dir()
        .parent()
        .map_or_else(|| repo.dir().join("index"), |store| store.join("index"))
        .join("home-root.json")
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    home: PathBuf,
}

fn current() -> PathBuf {
    super::sync::layout::Roots::current().home
}

fn same(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

/// The home a history with saved versions was captured from, when `~` is
/// now somewhere else. `None` for a history with nothing saved yet.
pub(crate) fn moved_from(repo: &HistoryRepo, parent: Option<&str>) -> Result<Option<PathBuf>> {
    if parent.is_none() {
        return Ok(None);
    }
    let recorded = match std::fs::read(path(repo)) {
        Ok(bytes) => serde_json::from_slice::<Record>(&bytes)
            .ok()
            .map(|record| record.home),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let previous = recorded.unwrap_or_else(|| super::tracked::normalize(&mise_util::dirs::HOME));
    Ok((!same(&previous, &current())).then_some(previous))
}

/// Record that the history's `home/` streams are now captured from `~`.
pub(crate) fn record(repo: &HistoryRepo) -> Result<()> {
    let home = current();
    let path = path(repo);
    if let Ok(bytes) = std::fs::read(&path)
        && serde_json::from_slice::<Record>(&bytes).is_ok_and(|record| record.home == home)
    {
        return Ok(());
    }
    super::store::write_json(&path, &Record { home })
}

/// Whether the checkpoint `commit` saved any file under `home/`.
pub(crate) fn has_home_streams(repo: &HistoryRepo, commit: &str) -> Result<bool> {
    Ok(repo
        .ls_tree(commit)?
        .iter()
        .any(|entry| is_home_stream(&entry.path)))
}

/// Whether a stream (`home/.zshrc`, `home@linux/.zshrc`) is under `home/`.
pub(crate) fn is_home_stream(stream: &str) -> bool {
    let stem = stream.split('/').next().unwrap_or(stream);
    stem.split('@').next() == Some("home")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_streams_include_their_variants() {
        assert!(is_home_stream("home"));
        assert!(is_home_stream("home/.zshrc"));
        assert!(is_home_stream("home@linux/.zshrc"));
        assert!(!is_home_stream("config/config.toml"));
        assert!(!is_home_stream("fs/etc/hosts"));
        assert!(!is_home_stream("homebrew/x"));
    }
}
