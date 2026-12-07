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

use std::collections::{BTreeMap, BTreeSet};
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

#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    home: PathBuf,
    /// Stream roots (`home@work`) still holding what was saved from another
    /// home: a `--rehome` that could not walk them, such as an inactive
    /// variant, confirmed the move for the rest only.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    unconfirmed: BTreeMap<String, PathBuf>,
    /// A move a capture was about to publish when this was written. It took
    /// effect if that checkpoint is in history: a capture interrupted after
    /// publishing, before writing the new home, must not leave the old one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    moving_to: Option<Move>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Move {
    home: PathBuf,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    unconfirmed: BTreeMap<String, PathBuf>,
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

/// Where the history's `home/` streams were last captured from.
#[derive(Debug)]
pub(crate) struct State {
    home: PathBuf,
    unconfirmed: BTreeMap<String, PathBuf>,
}

/// The recorded [`State`]. `published` says whether a checkpoint uuid is in
/// history.
pub(crate) fn state(repo: &HistoryRepo, published: &dyn Fn(&str) -> bool) -> Result<State> {
    Ok(match read(repo)? {
        Some(Record {
            moving_to: Some(moving),
            ..
        }) if published(&moving.checkpoint) => State {
            home: moving.home,
            unconfirmed: moving.unconfirmed,
        },
        Some(record) => State {
            home: record.home,
            unconfirmed: record.unconfirmed,
        },
        None => State {
            home: super::tracked::normalize(&mise_util::dirs::HOME),
            unconfirmed: BTreeMap::new(),
        },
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

impl State {
    /// The home the history was captured from, when `~` is now elsewhere.
    pub(crate) fn moved_from(&self) -> Option<&Path> {
        (!same(&self.home, &current())).then_some(self.home.as_path())
    }

    /// The home the stream root `root` still holds versions from, when a
    /// `--rehome` left it out and `~` is not that home.
    pub(crate) fn unconfirmed_from(&self, root: &str) -> Option<&Path> {
        self.unconfirmed
            .get(root)
            .filter(|home| !same(home, &current()))
            .map(PathBuf::as_path)
    }

    /// The stream roots left unconfirmed once a capture from `~` succeeds.
    /// Only `--rehome` confirms a move: it confirms the roots it `captured`,
    /// and every other root the parent saved under `home/` keeps the home it
    /// came from. A root whose home is `~` again needs no confirmation.
    pub(crate) fn after_capture(
        &self,
        rehome: bool,
        captured: &BTreeSet<String>,
        parent_roots: impl FnOnce() -> Result<BTreeSet<String>>,
    ) -> Result<BTreeMap<String, PathBuf>> {
        let mut next = self.unconfirmed.clone();
        if rehome {
            if self.moved_from().is_some() {
                for root in parent_roots()? {
                    if !captured.contains(&root) {
                        next.entry(root).or_insert_with(|| self.home.clone());
                    }
                }
            }
            next.retain(|root, _| !captured.contains(root));
        }
        let here = current();
        next.retain(|_, home| !same(home, &here));
        Ok(next)
    }
}

/// Before publishing the checkpoint `checkpoint` from `~`, note what it
/// changes about where the history was captured, with `unconfirmed` from
/// [`State::after_capture`].
pub(crate) fn begin_move(
    repo: &HistoryRepo,
    checkpoint: &str,
    state: &State,
    unconfirmed: &BTreeMap<String, PathBuf>,
) -> Result<()> {
    if state.moved_from().is_none() && &state.unconfirmed == unconfirmed {
        return Ok(());
    }
    super::store::write_json(
        &path(repo),
        &Record {
            home: state.home.clone(),
            unconfirmed: state.unconfirmed.clone(),
            moving_to: Some(Move {
                home: current(),
                unconfirmed: unconfirmed.clone(),
                checkpoint: checkpoint.to_string(),
            }),
        },
    )
}

/// Record that the history's `home/` streams are now captured from `~`,
/// apart from the `unconfirmed` roots.
pub(crate) fn record(repo: &HistoryRepo, unconfirmed: &BTreeMap<String, PathBuf>) -> Result<()> {
    let home = current();
    let path = path(repo);
    if let Ok(bytes) = std::fs::read(&path)
        && serde_json::from_slice::<Record>(&bytes).is_ok_and(|record| {
            record.home == home && &record.unconfirmed == unconfirmed && record.moving_to.is_none()
        })
    {
        return Ok(());
    }
    super::store::write_json(
        &path,
        &Record {
            home,
            unconfirmed: unconfirmed.clone(),
            moving_to: None,
        },
    )
}

/// The stream roots (`home`, `home@work`) the checkpoint `commit` saved files
/// under.
pub(crate) fn home_roots(repo: &HistoryRepo, commit: &str) -> Result<BTreeSet<String>> {
    Ok(repo
        .ls_tree(commit)?
        .iter()
        .filter(|entry| is_home_stream(&entry.path))
        .map(|entry| root_of(&entry.path).to_string())
        .collect())
}

/// The root of a stream: `home@work` for `home@work/.workrc`.
pub(crate) fn root_of(stream: &str) -> &str {
    stream.split('/').next().unwrap_or(stream)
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

    fn roots(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn moved_state() -> State {
        State {
            home: PathBuf::from("/old-home-for-the-test"),
            unconfirmed: BTreeMap::new(),
        }
    }

    #[test]
    fn a_rehome_confirms_only_the_roots_it_captured() -> Result<()> {
        let next = moved_state().after_capture(true, &roots(&["home"]), || {
            Ok(roots(&["home", "home@work"]))
        })?;
        assert_eq!(
            next,
            BTreeMap::from([("home@work".to_string(), "/old-home-for-the-test".into())])
        );
        // a later rehome that captures it confirms it
        let state = State {
            home: current(),
            unconfirmed: next,
        };
        assert!(state.unconfirmed_from("home@work").is_some());
        assert!(state.unconfirmed_from("home").is_none());
        let next = state.after_capture(true, &roots(&["home", "home@work"]), || {
            Ok(roots(&["home", "home@work"]))
        })?;
        assert!(next.is_empty());
        Ok(())
    }

    #[test]
    fn only_a_rehome_confirms_a_root() -> Result<()> {
        let state = State {
            home: current(),
            unconfirmed: BTreeMap::from([(
                "home@work".to_string(),
                "/old-home-for-the-test".into(),
            )]),
        };
        let next = state.after_capture(false, &roots(&["home@work"]), || unreachable!())?;
        assert_eq!(next, state.unconfirmed);
        Ok(())
    }

    #[test]
    fn a_root_saved_from_this_home_needs_no_confirmation() -> Result<()> {
        let state = State {
            home: current(),
            unconfirmed: BTreeMap::from([("home@work".to_string(), current())]),
        };
        assert!(state.unconfirmed_from("home@work").is_none());
        assert!(
            state
                .after_capture(false, &roots(&[]), || unreachable!())?
                .is_empty()
        );
        Ok(())
    }
}
