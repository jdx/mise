//! Rollback for multi-file lock publication. Prepare replacements before
//! any write so restoring a failed batch needs no additional file data.
use crate::{file::display_path, lockfile};
use eyre::{Result, bail};
use std::{fs, io::ErrorKind, path::PathBuf};

pub struct LockfileSnapshot {
    pub path: PathBuf,
    pub content: Option<Vec<u8>>,
}

pub struct PreparedLockfileRollback {
    path: PathBuf,
    replacement: Option<crate::file::PreparedAtomicWrite>,
}

pub fn prepare_lockfile_rollback(
    snapshots: &[LockfileSnapshot],
) -> Result<Vec<PreparedLockfileRollback>> {
    snapshots
        .iter()
        .map(|snapshot| {
            // A lockfile writer updates the target of a live link. Preserve
            // the link itself, including if another process later retargets it.
            let path = if snapshot.content.is_some() && snapshot.path.is_symlink() {
                let target = fs::canonicalize(&snapshot.path)?;
                if !super::may_write_through_symlink(
                    &super::graph::absolute(&snapshot.path),
                    &target,
                ) {
                    bail!(
                        "cannot prepare rollback through {}",
                        display_path(&snapshot.path)
                    );
                }
                target
            } else {
                snapshot.path.clone()
            };
            let replacement = snapshot
                .content
                .as_ref()
                .map(|content| crate::file::prepare_atomic_write(&path, content))
                .transpose()?;
            Ok(PreparedLockfileRollback { path, replacement })
        })
        .collect()
}

/// Run `publish`, and put the files of `rollbacks` back as they were if it fails.
pub fn publish_or_restore(
    rollbacks: Vec<PreparedLockfileRollback>,
    publish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let Err(err) = publish() else {
        return Ok(());
    };
    if let Err(rollback_err) = restore_lockfile_snapshots(rollbacks) {
        return Err(err.wrap_err(format!(
            "failed to roll back lockfile publication: {rollback_err:?}"
        )));
    }
    Err(err)
}

pub fn restore_lockfile_snapshots(rollbacks: Vec<PreparedLockfileRollback>) -> Result<()> {
    let mut errors = Vec::new();
    for rollback in rollbacks.into_iter().rev() {
        let result = match rollback.replacement {
            Some(replacement) => replacement.commit(),
            None => match fs::remove_file(&rollback.path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err.into()),
            },
        };
        if let Err(err) = result {
            errors.push(format!("{}: {err:?}", display_path(&rollback.path)));
        }
    }
    lockfile::invalidate_caches();
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("\n"))
    }
}
