use jdx_err::{Result, bail};

use super::display_arg;
use crate::system::history::shadow::DiffOpts;
use crate::system::history::tracked::display_to_tree_path;

/// Compare checkpoints, or your files against one
///
/// Without arguments, shows unsaved changes: the files on disk against the
/// latest checkpoint. With one reference, shows what that checkpoint changed
/// since the one before it. With two, compares them.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example("mise dot history diff", help = "Show unsaved changes"),
    example("mise dot history diff 12", help = "Show what checkpoint 12 changed"),
    example(
        "mise dot history diff 11 12 --patch",
        help = "Print the full patch between two checkpoints"
    ),
    example(
        "mise dot history diff --operation",
        help = "Show what the newest operation changed"
    )
)]
pub(crate) struct HistoryDiff {
    /// Numeric checkpoint ID, `latest`, `latest~N`, or `commit:<sha>`
    #[usage(value_name = "A")]
    a: Option<String>,

    /// Compare `A` with this checkpoint instead of its predecessor
    #[usage(value_name = "B")]
    b: Option<String>,

    /// Compare an operation with the checkpoint it saved before it ran
    ///
    /// With no reference, uses the newest operation, ignoring later saves. With
    /// one reference, uses that operation. Fails if the operation's earlier
    /// checkpoint is unavailable instead of comparing an unrelated save.
    #[usage(long)]
    operation: bool,

    /// Print the full patch instead of a per-file summary
    #[usage(long, short)]
    patch: bool,

    /// Restrict to one path (a file or a directory)
    #[usage(long, value_name = "PATH")]
    path: Option<String>,

    /// Exit 1 when the two sides differ
    #[usage(long)]
    exit_code: bool,
}

impl HistoryDiff {
    pub(crate) async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.exit_code);
        // a local-only path's checkpoints are in this machine's own history
        if let Some(path) = &self.path
            && crate::cli::dotfiles::route_local(&[std::path::PathBuf::from(path)]).await?
        {
            return Ok(());
        }
        let (store, tracked, entries) = super::open().await?;
        let Some(repo) = store.repo() else {
            bail!("comparing checkpoints requires git");
        };
        let path = self.path.as_deref().map(display_arg);
        let mut capture = false;
        let (from, to, label, sides) =
            if self.operation {
                if self.b.is_some() {
                    bail!("--operation takes at most one checkpoint reference");
                }
                let outcome = match &self.a {
                    Some(reference) => super::resolve(reference, &entries, None)?,
                    None => entries
                        .iter()
                        .rev()
                        .find(|entry| entry.checkpoint.operation.is_some())
                        .cloned()
                        .ok_or_else(|| jdx_err::err!("no recorded operation"))?,
                };
                let operation = outcome.checkpoint.operation.as_ref().ok_or_else(|| {
                    jdx_err::err!("checkpoint {} is not an operation", outcome.id)
                })?;
                capture = operation.kind == crate::system::history::store::OperationKind::Capture;
                let before = operation
                    .before
                    .as_ref()
                    .and_then(|uuid| entries.iter().find(|entry| &entry.checkpoint.uuid == uuid))
                    .ok_or_else(|| {
                        jdx_err::err!("operation's protective checkpoint is unavailable or pruned")
                    })?;
                (
                    tree_of(before)?,
                    tree_of(&outcome)?,
                    format!(
                        "operation {}: checkpoint {} -> {}",
                        outcome.id, before.id, outcome.id
                    ),
                    (checkpoint_name(before.id), checkpoint_name(outcome.id)),
                )
            } else {
                match (&self.a, &self.b) {
                    (None, _) => {
                        let latest = super::resolve("latest", &entries, path.as_deref())?;
                        let tree = tree_of(&latest)?;
                        let current = crate::system::history::replay::live_tree(repo, &tracked)?;
                        (
                            tree,
                            current,
                            format!("checkpoint {} -> working tree", latest.id),
                            (checkpoint_name(latest.id), "the working tree".into()),
                        )
                    }
                    (Some(a), None) => {
                        let a = super::resolve(a, &entries, path.as_deref())?;
                        let previous = entries.iter().rev().find(|entry| {
                            entry.id < a.id && entry.checkpoint.tree.snapshot.is_some()
                        });
                        let (previous, name) = match previous {
                            Some(previous) => (tree_of(previous)?, checkpoint_name(previous.id)),
                            None => (repo.empty_object("tree")?, "an empty tree".into()),
                        };
                        (
                            previous,
                            tree_of(&a)?,
                            format!("checkpoint {}", a.id),
                            (name, checkpoint_name(a.id)),
                        )
                    }
                    (Some(a), Some(b)) => {
                        let a = super::resolve(a, &entries, path.as_deref())?;
                        let b = super::resolve(b, &entries, path.as_deref())?;
                        (
                            tree_of(&a)?,
                            tree_of(&b)?,
                            format!("checkpoint {} -> {}", a.id, b.id),
                            (checkpoint_name(a.id), checkpoint_name(b.id)),
                        )
                    }
                }
            };
        let paths = path
            .as_deref()
            .map(|path| -> Result<_> {
                let local =
                    crate::system::history::tracked::normalize_target(std::path::Path::new(path));
                let mapped = |tree: &str| -> Result<String> {
                    if let Some(manifest) =
                        crate::system::history::manifest::Manifest::read(repo, tree)?
                    {
                        let inventory = manifest.tracking()?;
                        if let Some(entry) = inventory.entry_for(&local) {
                            return entry.tree_path(&local);
                        }
                    }
                    Ok(display_to_tree_path(path))
                };
                Ok((mapped(&from)?, mapped(&to)?))
            })
            .transpose()?;
        let result = repo.diff(
            &from,
            &to,
            &DiffOpts {
                patch: self.patch,
                // a patch is written as git produces it; a summary is small
                stream: self.patch,
                color: console::colors_enabled(),
                paths,
                sides: Some(sides),
            },
        )?;
        if result.changed {
            if !result.output.is_empty() {
                miseprint!("{}", String::from_utf8_lossy(&result.output))?;
            }
        } else {
            info!("{label}: no differences");
            // A capture is an operation in each history, and each diff
            // shows its own side. Nothing links the two records, so this
            // names no operation of the other history.
            if capture && !crate::system::history::local::active() && !tracked.local.is_empty() {
                info!(
                    "a capture's local-only files are recorded separately: find it in `mise dot --local history`, then pass its checkpoint to `mise dot --local history diff --operation`"
                );
            }
        }
        if self.exit_code && result.changed {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

fn checkpoint_name(id: impl std::fmt::Display) -> String {
    format!("checkpoint {id}")
}

fn tree_of(entry: &crate::system::history::store::Entry) -> Result<String> {
    entry
        .checkpoint
        .tree
        .snapshot
        .clone()
        .ok_or_else(|| jdx_err::err!("checkpoint {} has no content snapshot", entry.id))
}
