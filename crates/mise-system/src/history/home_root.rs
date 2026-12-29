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
//! A new history records `~` when it is created: whatever later reaches
//! `home/`, by a capture or by a pull that writes into `~`, is in that home.
//! After that the record is written once a capture made from the home it
//! names has succeeded, so one that fails leaves a move unconfirmed. Before a
//! capture that moves the home is published, the record names the checkpoint
//! that makes the move, so one interrupted between the two still counts as
//! moved. A history with no record was saved before `~` could move, from the
//! home directory itself.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use jdx_err::Result;
use serde::{Deserialize, Serialize};

use super::shadow::HistoryRepo;
use super::tracked::Walk;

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
    /// Saved files (`home@work/.workrc`) still holding what was saved from
    /// another home: a `--rehome` that did not capture them, such as the
    /// files of an inactive profile, confirmed the move for the rest only.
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
    fn moved_from(&self) -> Option<&Path> {
        (!same(&self.home, &current())).then_some(self.home.as_path())
    }

    /// The files the parent saved under `home/` (`parent_files`) from a home
    /// other than `~`. Each came from the recorded home, unless a `--rehome`
    /// left it out and it kept its own.
    pub(crate) fn saved_elsewhere(
        &self,
        parent_files: impl FnOnce() -> Result<BTreeSet<String>>,
    ) -> Result<Elsewhere> {
        let here = current();
        if same(&self.home, &here) && self.unconfirmed.values().all(|home| same(home, &here)) {
            return Ok(Elsewhere::default());
        }
        let mut elsewhere = Elsewhere::default();
        for file in parent_files()? {
            let home = match self.unconfirmed.get(&file) {
                Some(home) => home,
                None => {
                    if !same(&self.home, &here) {
                        elsewhere.moved_from = Some(self.home.clone());
                    }
                    &self.home
                }
            };
            if !same(home, &here) {
                elsewhere.files.insert(file, home.clone());
            }
        }
        Ok(elsewhere)
    }

    /// Why a capture from `~` of the walked entries (`walk`, apart from the
    /// `carried` ones, which it does not read) on top of the checkpoint
    /// `parent` must wait for `--rehome`, if it must.
    pub(crate) fn refusal(
        &self,
        repo: &HistoryRepo,
        parent: &str,
        walk: &Walk,
        carried: &dyn Fn(usize) -> bool,
    ) -> Result<Option<String>> {
        // the saved tree decides whether `~` moved, not this walk: a walk
        // that failed or lists less must not confirm the move
        let elsewhere = self.saved_elsewhere(|| home_files(repo, parent))?;
        // the entries this capture reads that hold them, by the home each
        // was saved from
        let mut by_home: BTreeMap<&Path, Vec<String>> = BTreeMap::new();
        if !elsewhere.files.is_empty() {
            for (index, entry) in walk.entries.iter().enumerate() {
                if carried(index) {
                    continue;
                }
                let stream = entry.tree_path(&entry.path)?;
                for home in homes_of(&elsewhere.files, &stream) {
                    by_home
                        .entry(home)
                        .or_default()
                        .push(tilde_display(&stream));
                }
            }
        }
        if elsewhere.moved_from.is_none() && by_home.is_empty() {
            return Ok(None);
        }
        let count: usize = by_home.values().map(Vec::len).sum();
        let saved = match (&elsewhere.moved_from, by_home.is_empty()) {
            (Some(previous), true) => format!("its files under ~ from {}", previous.display()),
            _ => by_home
                .iter()
                .map(|(home, files)| format!("{} from {}", files.join(", "), home.display()))
                .collect::<Vec<_>>()
                .join(" and "),
        };
        let them = if count == 1 { "it" } else { "them" };
        Ok(Some(format!(
            "~ is now {}, but history saved {saved}; copy {them} into the new home and run `mise dot save --rehome`, or set MISE_TILDE_HOME back",
            current().display(),
        )))
    }

    /// The saved files left unconfirmed once a capture from `~` succeeds.
    /// Only `--rehome` confirms a move: it confirms the files under the
    /// streams it `captured`, and every other file the parent saved under
    /// `home/` keeps the home it came from. A file whose home is `~` again
    /// needs no confirmation.
    pub(crate) fn after_capture(
        &self,
        rehome: bool,
        captured: &BTreeSet<String>,
        parent_files: impl FnOnce() -> Result<BTreeSet<String>>,
    ) -> Result<BTreeMap<String, PathBuf>> {
        let captured_covers = |file: &str| captured.iter().any(|stream| covers(stream, file));
        let mut next = self.unconfirmed.clone();
        if rehome {
            if self.moved_from().is_some() {
                for file in parent_files()? {
                    if !captured_covers(&file) {
                        next.entry(file).or_insert_with(|| self.home.clone());
                    }
                }
            }
            next.retain(|file, _| !captured_covers(file));
        }
        let here = current();
        next.retain(|_, home| !same(home, &here));
        Ok(next)
    }
}

/// What [`State::saved_elsewhere`] found.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Elsewhere {
    /// Each saved file from another home, with that home.
    pub(crate) files: BTreeMap<String, PathBuf>,
    /// The recorded home, when `~` moved away from it and files saved from
    /// it remain. Any capture records `~` as their home, so every capture
    /// is refused, not only one that reads them. Files a `--rehome` left out
    /// keep their own home in the record, so they hold back only a capture
    /// that reads them.
    pub(crate) moved_from: Option<PathBuf>,
}

/// Why a save from `~` of the walked entries must wait for
/// `mise dot save --rehome`, if it must. `published` says whether a
/// checkpoint uuid is in history.
pub fn pending_move(
    repo: &HistoryRepo,
    published: &dyn Fn(&str) -> bool,
    walk: &Walk,
) -> Result<Option<String>> {
    let Some(parent) = repo.ref_oid(HistoryRepo::HISTORY_REF)? else {
        return Ok(None);
    };
    // a save does not read a carried stream, so neither does this
    let held = super::held::Held::load(repo)?;
    let streams = super::held::streams(repo, &held, Some(&parent), walk)?;
    state(repo, published)?.refusal(repo, &parent, walk, &|index| streams.carry.contains(&index))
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
/// apart from the `unconfirmed` files.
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

/// The files the checkpoint `commit` saved under `home/` and its variants.
pub(crate) fn home_files(repo: &HistoryRepo, commit: &str) -> Result<BTreeSet<String>> {
    Ok(repo
        .ls_tree(commit)?
        .into_iter()
        .filter(|entry| is_home_stream(&entry.path))
        .map(|entry| entry.path)
        .collect())
}

/// A stream as the `~` path it is saved from: `~/.workrc` for
/// `home@work/.workrc`.
pub(crate) fn tilde_display(stream: &str) -> String {
    match stream.split_once('/') {
        Some((_, rest)) => format!("~/{rest}"),
        None => "~".to_string(),
    }
}

/// The homes the files in `elsewhere` that a stream (a tracked entry's
/// `home@work/.config/app`) holds, or is held in, were saved from.
pub(crate) fn homes_of<'a>(
    elsewhere: &'a BTreeMap<String, PathBuf>,
    stream: &str,
) -> BTreeSet<&'a Path> {
    elsewhere
        .iter()
        .filter(|(file, _)| covers(stream, file) || covers(file, stream))
        .map(|(_, home)| home.as_path())
        .collect()
}

/// Whether the stream `outer` is `inner` or a directory holding it.
fn covers(outer: &str, inner: &str) -> bool {
    inner == outer
        || inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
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

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    const OLD: &str = "/old-home-for-the-test";

    fn moved_state() -> State {
        State {
            home: PathBuf::from(OLD),
            unconfirmed: BTreeMap::new(),
        }
    }

    #[test]
    fn a_rehome_confirms_only_the_files_it_captured() -> Result<()> {
        // `.a` has work and default variants, `.b` only a default one; the
        // rehome ran with `work` selected
        let parent = set(&["home@work/.a", "home@default/.a", "home@default/.b"]);
        let next = moved_state().after_capture(
            true,
            &set(&["home@work/.a", "home@default/.b"]),
            || Ok(parent.clone()),
        )?;
        assert_eq!(
            next,
            BTreeMap::from([("home@default/.a".to_string(), OLD.into())])
        );
        let state = State {
            home: current(),
            unconfirmed: next,
        };
        let elsewhere = state.saved_elsewhere(|| Ok(parent.clone()))?;
        assert_eq!(
            elsewhere,
            Elsewhere {
                files: BTreeMap::from([("home@default/.a".to_string(), OLD.into())]),
                // a capture that does not read `.a` may go ahead
                moved_from: None,
            }
        );
        let elsewhere = elsewhere.files;
        assert_eq!(homes_of(&elsewhere, "home@default/.a").len(), 1);
        assert!(homes_of(&elsewhere, "home@default/.b").is_empty());
        assert!(homes_of(&elsewhere, "home@work/.a").is_empty());
        // a later rehome that captures it confirms it
        let next = state.after_capture(true, &set(&["home@default/.a"]), || Ok(parent))?;
        assert!(next.is_empty());
        Ok(())
    }

    #[test]
    fn a_directory_stream_covers_the_files_saved_in_it() -> Result<()> {
        let next = moved_state().after_capture(true, &set(&["home/.config/app"]), || {
            Ok(set(&["home/.config/app/a", "home/.config/app2/b"]))
        })?;
        assert_eq!(
            next,
            BTreeMap::from([("home/.config/app2/b".to_string(), OLD.into())])
        );
        assert_eq!(homes_of(&next, "home/.config").len(), 1);
        assert!(homes_of(&next, "home/.config/app").is_empty());
        Ok(())
    }

    #[test]
    fn only_a_rehome_confirms_a_file() -> Result<()> {
        let state = State {
            home: current(),
            unconfirmed: BTreeMap::from([("home@work/.a".to_string(), OLD.into())]),
        };
        let next = state.after_capture(false, &set(&["home@work/.a"]), || unreachable!())?;
        assert_eq!(next, state.unconfirmed);
        Ok(())
    }

    #[test]
    fn each_file_is_held_by_the_home_it_was_saved_from() -> Result<()> {
        // `~` moved from OLD to NEWER, and a rehome there left `.w` out;
        // now `~` is back at OLD, where `.w` was saved
        let state = State {
            home: PathBuf::from("/newer-home-for-the-test"),
            unconfirmed: BTreeMap::from([("home@work/.w".to_string(), current())]),
        };
        let elsewhere = state.saved_elsewhere(|| Ok(set(&["home/.a", "home@work/.w"])))?;
        assert_eq!(
            elsewhere,
            Elsewhere {
                files: BTreeMap::from([("home/.a".to_string(), "/newer-home-for-the-test".into())]),
                moved_from: Some("/newer-home-for-the-test".into()),
            }
        );
        // with nothing saved elsewhere, the tree is not read
        let here = State {
            home: current(),
            unconfirmed: BTreeMap::new(),
        };
        assert_eq!(
            here.saved_elsewhere(|| unreachable!())?,
            Elsewhere::default()
        );
        Ok(())
    }

    #[test]
    fn a_file_saved_from_this_home_needs_no_confirmation() -> Result<()> {
        let state = State {
            home: current(),
            unconfirmed: BTreeMap::from([("home@work/.a".to_string(), current())]),
        };
        assert_eq!(
            state.saved_elsewhere(|| Ok(set(&["home@work/.a"])))?,
            Elsewhere::default()
        );
        assert!(
            state
                .after_capture(false, &set(&[]), || unreachable!())?
                .is_empty()
        );
        Ok(())
    }
}
