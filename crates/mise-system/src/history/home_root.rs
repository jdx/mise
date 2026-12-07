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
//! written first, as it has nothing saved to protect. Before a capture that
//! moves the home is published, the record names the checkpoint that makes
//! the move, so one interrupted between the two still counts as moved. A history with no record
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
    /// A move a capture was about to publish when this was written. It took
    /// effect if that checkpoint is in history: a capture interrupted after
    /// publishing, before writing the new home, must not leave the old one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    moving_to: Option<Move>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Move {
    home: PathBuf,
    /// The uuid of the checkpoint that makes the move.
    checkpoint: String,
}

fn read(repo: &HistoryRepo) -> Result<Option<Record>> {
    match std::fs::read(path(repo)) {
        Ok(bytes) => Ok(serde_json::from_slice::<Record>(&bytes).ok()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The home the history's `home/` streams were last captured from.
/// `published` says whether a checkpoint uuid is in history.
fn recorded(repo: &HistoryRepo, published: &dyn Fn(&str) -> bool) -> Result<PathBuf> {
    Ok(match read(repo)? {
        Some(Record {
            moving_to: Some(moving),
            ..
        }) if published(&moving.checkpoint) => moving.home,
        Some(record) => record.home,
        None => super::tracked::normalize(&mise_util::dirs::HOME),
    })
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
pub(crate) fn moved_from(
    repo: &HistoryRepo,
    parent: Option<&str>,
    published: &dyn Fn(&str) -> bool,
) -> Result<Option<PathBuf>> {
    if parent.is_none() {
        return Ok(None);
    }
    let previous = recorded(repo, published)?;
    Ok((!same(&previous, &current())).then_some(previous))
}

/// Before publishing the checkpoint `checkpoint` from `~`, note that it moves
/// the history's home there if `~` is not where the history was captured.
pub(crate) fn begin_move(
    repo: &HistoryRepo,
    checkpoint: &str,
    published: &dyn Fn(&str) -> bool,
) -> Result<()> {
    let from = recorded(repo, published)?;
    let to = current();
    if same(&from, &to) {
        return Ok(());
    }
    super::store::write_json(
        &path(repo),
        &Record {
            home: from,
            moving_to: Some(Move {
                home: to,
                checkpoint: checkpoint.to_string(),
            }),
        },
    )
}

/// Record that the history's `home/` streams are now captured from `~`.
pub(crate) fn record(repo: &HistoryRepo) -> Result<()> {
    let home = current();
    let path = path(repo);
    if let Ok(bytes) = std::fs::read(&path)
        && serde_json::from_slice::<Record>(&bytes)
            .is_ok_and(|record| record.home == home && record.moving_to.is_none())
    {
        return Ok(());
    }
    super::store::write_json(
        &path,
        &Record {
            home,
            moving_to: None,
        },
    )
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
