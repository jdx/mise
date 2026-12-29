use std::path::{Path, PathBuf};

use jdx_err::{Result, bail};

use crate::file::display_path;
use crate::system::history::checkpoint::{Draft, Outcome, Store};
use crate::system::history::store::{DescriptionSource, Entry, Trigger};
use crate::system::history::tracked::{display_to_tree_path, normalize_target};

/// Save a checkpoint of the tracked files now
///
/// Exits non-zero when history cannot save or a named path is not tracked.
/// With no changes since the latest checkpoint, nothing is saved unless you
/// pass `--description`, `--label`, `--task`, or a `--trigger` other than
/// `save`.
///
/// `--best-effort` turns a failure to write the checkpoint, such as missing
/// Git, into a warning for update scripts that run under `set -e`. A disabled
/// history or an untracked path still fails.
///
/// A save re-encrypts the files it captures to the current
/// `[history.encryption] recipients`. `--re-encrypt` also re-encrypts the
/// encrypted files it does not capture: files with `autosave = false` that
/// it does not name, and variants for other platforms. It re-encrypts their
/// saved versions and saves no unsaved edit. Run it after changing recipients
/// so a machine added to the list can read every file. This machine must be
/// able to unlock each one; otherwise nothing is saved and the error lists
/// each file it cannot unlock.
///
/// After `~` moves to another directory, for example when `MISE_TILDE_HOME`
/// is set or changed, history refuses to save the files it saved under the
/// old `~` instead of recording them as deleted in the new home. Copy them
/// there, then save with `--rehome` to capture every one from the new home.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example("mise dot save", help = "Save every tracked file that changed"),
    example(
        "mise dot save ~/.zshrc -d \"before the theme change\"",
        help = "Save one file with a description"
    ),
    example(
        "mise dot save --best-effort",
        help = "Warn instead of failing in a script"
    ),
    example(
        "mise dot save --re-encrypt",
        help = "Re-encrypt every encrypted file after changing recipients"
    ),
    example(
        "mise dot save --rehome",
        help = "Save the files under ~ from where it is now, after it moved"
    )
)]
pub(crate) struct DotfilesSave {
    /// Paths to save; every one must be tracked
    #[usage(value_name = "PATH")]
    paths: Vec<PathBuf>,

    /// A description for the checkpoint
    #[usage(long, short, value_name = "TEXT")]
    description: Option<String>,

    /// Record the checkpoint as a save, agent, or update checkpoint
    #[usage(long, value_name = "TRIGGER", default = "save")]
    trigger: String,

    /// The ID of the task an agent is working on, recorded with the checkpoint
    #[usage(long, value_name = "ID")]
    task: Option<String>,

    /// A label to find the checkpoint by later
    #[usage(long, value_name = "LABEL")]
    label: Vec<String>,

    /// Warn instead of failing when the checkpoint cannot be written
    #[usage(long)]
    best_effort: bool,

    /// Re-encrypt every saved encrypted file to the current recipients
    #[usage(long)]
    re_encrypt: bool,

    /// Save every file under ~ from where it is now, although history saved
    /// them from another home directory; cannot be combined with paths
    #[usage(long)]
    rehome: bool,
}

impl DotfilesSave {
    pub(crate) async fn run(self) -> Result<()> {
        self.save().await
    }

    fn save_checkpoint(
        &self,
        store: &Store,
        tracked: &crate::system::history::tracked::TrackedSet,
        draft: Draft,
    ) -> Result<()> {
        match self.capture(store, tracked, draft) {
            Ok(()) => Ok(()),
            Err(err) if self.best_effort => {
                warn!("history save: {err:#}");
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    async fn save(self) -> Result<()> {
        let trigger = match self.trigger.as_str() {
            "save" => Trigger::Save,
            "agent" => Trigger::Agent,
            "update" => Trigger::Update,
            other => bail!("unknown trigger {other:?}; use save, agent, or update"),
        };
        if !crate::config::Settings::get().history.enabled {
            bail!("history is disabled (history.enabled = false)");
        }
        // a move covers every file under `~`: confirming it for some would
        // leave the rest to be saved as deleted
        if self.rehome && !self.paths.is_empty() {
            bail!("--rehome saves every file under ~; run it without paths");
        }
        let (store, tracked, entries) = super::history::open().await?;
        // A paused pull can already treat an incoming path as tracked while
        // this machine's config still lacks the declaration. Save that set,
        // or `--keep-local` asks for a checkpoint save cannot write.
        let tracked = crate::system::history::sync::run::tracking_for_save(&store, &tracked);
        if !crate::system::history::local::active()
            && tracked.invalid_local.iter().any(|invalid| {
                self.paths.is_empty()
                    || self.paths.iter().any(|path| {
                        let path = normalize_target(path);
                        path.starts_with(invalid) || invalid.starts_with(path)
                    })
            })
        {
            bail!(
                "invalid local-only declaration: correct it before saving the affected shared paths"
            );
        }
        // local-only paths are saved in this machine's own history, by the
        // same command in the local scope
        let mut shared = self.paths.clone();
        let mut local_args = None;
        if !tracked.local.is_empty() {
            let (local, rest): (Vec<_>, Vec<_>) = self.paths.iter().cloned().partition(|path| {
                let path = normalize_target(path);
                tracked.local.iter().any(|local| path.starts_with(local))
            });
            shared = rest;
            if self.paths.is_empty() || !local.is_empty() {
                local_args = Some(self.local_args(&local));
            }
        }
        let best_effort = self.best_effort;
        let save_local = |args: Option<Vec<std::ffi::OsString>>| -> Result<()> {
            let Some(args) = args else { return Ok(()) };
            match crate::system::history::local::run(args) {
                Err(err) if best_effort => {
                    warn!("history save: {err:#}");
                    Ok(())
                }
                result => result,
            }
        };
        // local-only history holds no encrypted file, so a re-encryption can
        // only fail in the shared one; saving that first keeps "nothing was
        // saved" true of both
        let re_encrypt = self.re_encrypt;
        if !re_encrypt {
            save_local(local_args.take())?;
        }
        if self.paths.is_empty() || !shared.is_empty() {
            let mut this = self;
            this.paths = shared;
            this.save_shared(store, tracked, entries, trigger).await?;
        }
        save_local(local_args)
    }

    /// `mise dot save` arguments that save `paths` (all, when empty) in
    /// the local-only history.
    fn local_args(&self, paths: &[PathBuf]) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = vec![
            "dot".into(),
            "save".into(),
            "--trigger".into(),
            self.trigger.clone().into(),
        ];
        if let Some(description) = &self.description {
            args.extend(["--description".into(), description.into()]);
        }
        if let Some(task) = &self.task {
            args.extend(["--task".into(), task.into()]);
        }
        for label in &self.label {
            args.extend(["--label".into(), label.into()]);
        }
        if self.best_effort {
            args.push("--best-effort".into());
        }
        if self.re_encrypt {
            args.push("--re-encrypt".into());
        }
        if self.rehome {
            args.push("--rehome".into());
        }
        args.push("--".into());
        args.extend(paths.iter().map(|path| path.clone().into_os_string()));
        args
    }

    async fn save_shared(
        self,
        store: Store,
        tracked: crate::system::history::tracked::TrackedSet,
        entries: Vec<Entry>,
        trigger: Trigger,
    ) -> Result<()> {
        if !self.paths.is_empty() {
            let walk = tracked.walk()?;
            for path in &self.paths {
                let path = normalize_target(path);
                let captured = walk.files.keys().any(|file| file.starts_with(&path));
                if !captured {
                    // saving a deleted manual-save path saves the deletion,
                    // provided the path was captured before (a path that
                    // never existed is not a deletion)
                    let deletion = tracked
                        .entry_for(&path)
                        .is_some_and(|entry| !entry.policy.autosave)
                        && std::fs::symlink_metadata(&path)
                            .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
                        && previously_captured(&store, &entries, &path)?;
                    if deletion {
                        continue;
                    }
                    let reason = if tracked.entry_for(&path).is_some() {
                        "it is excluded, missing, or omitted from capture"
                    } else {
                        "track it with `mise dot track`"
                    };
                    bail!("{} is not captured; {reason}", display_path(&path));
                }
            }
        }
        let mut draft = Draft::new(trigger);
        draft.explicit_paths = self
            .paths
            .iter()
            .map(|path| normalize_target(path))
            .collect();
        draft.description = self.description.clone();
        draft.description_source = Some(if trigger == Trigger::Agent {
            DescriptionSource::Agent
        } else {
            DescriptionSource::User
        });
        draft.task = self.task.clone();
        draft.labels = self.label.clone();
        draft.re_encrypt = self.re_encrypt;
        draft.rehome = self.rehome;
        tokio::task::spawn_blocking(move || self.save_checkpoint(&store, &tracked, draft)).await?
    }

    fn capture(
        &self,
        store: &Store,
        tracked: &crate::system::history::tracked::TrackedSet,
        draft: Draft,
    ) -> Result<()> {
        if let Some(reason) = store.unavailable() {
            bail!("cannot save: {reason}");
        }
        // A capture holds the operation lock until the command it runs, which
        // this is part of, has exited, and saves every file it tracks in its
        // outcome: waiting for the lock could only time out. A save that
        // rewrites history is not one the outcome stands in for, and a
        // capture that was killed saves nothing: both take the lock. So does
        // a save that records an entry the capture's configuration does not
        // declare, which this process may under another, such as a profile.
        let capture = if self.re_encrypt || self.rehome {
            None
        } else {
            super::track::running_capture()?
        };
        if let Some(capture) = capture {
            let saved = saved_entries(tracked, &draft.explicit_paths);
            if saved.is_some_and(|saved| {
                crate::system::history::scope::capture_tracks(&capture, &saved)
            }) {
                info!("history: the enclosing capture saves this when the command finishes");
                if self.description.is_some() || !self.label.is_empty() {
                    warn!("history: the description and labels of this save are not recorded");
                }
                return Ok(());
            }
            info!(
                "history: the enclosing capture does not save every file of this save; waiting for it to finish"
            );
        }
        // a save is a write: it waits for no running operation, refuses to
        // interleave with one, and closes one that died
        let _operation = crate::system::history::scope::take_operation_lock(store, tracked)?;
        match store.attempt(tracked, draft)? {
            Outcome::Created(entry) => {
                let scope = if crate::system::history::local::active() {
                    " (local-only)"
                } else {
                    ""
                };
                info!(
                    "history{scope}: saved checkpoint {}: {}",
                    entry.id, entry.checkpoint.description
                );
                Ok(())
            }
            Outcome::Unchanged => {
                info!("history: nothing changed since the latest checkpoint");
                Ok(())
            }
            Outcome::Unavailable(reason) => bail!("cannot save: {reason}"),
        }
    }
}

/// Whether the newest checkpoint holds `path`.
fn previously_captured(store: &Store, entries: &[Entry], path: &Path) -> Result<bool> {
    let Some(repo) = store.repo() else {
        return Ok(false);
    };
    let Some(snapshot) = entries
        .iter()
        .rev()
        .find_map(|entry| entry.checkpoint.tree.snapshot.as_ref())
    else {
        return Ok(false);
    };
    let tree_path = display_to_tree_path(&display_path(path));
    Ok(repo.object_at(snapshot, &tree_path)?.is_some())
}

/// The entries a save of `explicit` records that another process's save
/// might not. Every save records the entries its own configuration declares,
/// whichever paths it names: those are the ones it enrolls, and it reads each
/// that is saved automatically. Naming a path adds the entry that holds it
/// and the entries beneath it. Entries that are only enrolled, under a
/// profile not in use, are the same for every process. `None` when a named
/// path has no entry.
fn saved_entries(
    tracked: &crate::system::history::tracked::TrackedSet,
    explicit: &[PathBuf],
) -> Option<Vec<PathBuf>> {
    let mut saved: Vec<PathBuf> = tracked
        .entries
        .iter()
        .filter(|entry| entry.declared_in.is_some())
        .map(|entry| entry.path.clone())
        .collect();
    saved.extend(tracked.save_incoming.iter().cloned());
    for path in explicit {
        let known = saved.len();
        saved.extend(tracked.entry_for(path).map(|entry| entry.path.clone()));
        saved.extend(
            tracked
                .entries
                .iter()
                .filter(|entry| entry.path.starts_with(path))
                .map(|entry| entry.path.clone()),
        );
        if saved.len() == known {
            return None;
        }
    }
    Some(saved)
}
