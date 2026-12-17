//! Rollback for multi-file lock publication. Prepare replacements before
//! any write so restoring a failed batch needs no additional file data.
use crate::{file::display_path, lockfile};
use eyre::{Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

// Resolve parents even for a new file. A dangling final link, unlike a
// live link, is replaced in place by Lockfile::prepare_write.
fn location(path: &Path) -> PathBuf {
    let path = super::graph::absolute(path);
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => crate::file::desymlink_path(parent).join(name),
        _ => path,
    }
}

pub fn write_target(path: &Path) -> Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(target) => Ok(target),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(location(path)),
        Err(err) => Err(err.into()),
    }
}

/// Keep the path used for authorization and the target used for exclusion
/// together. Aliases of the same lockfile must contend on the same guard.
#[derive(Default)]
pub struct PublicationTargets(BTreeMap<PathBuf, PathBuf>);

impl PublicationTargets {
    pub fn capture(paths: impl IntoIterator<Item = impl AsRef<Path>>) -> Result<Self> {
        paths
            .into_iter()
            .map(|path| {
                let path = path.as_ref();
                Ok((path.to_path_buf(), write_target(path)?))
            })
            .collect::<Result<_>>()
            .map(Self)
    }

    pub fn lock_paths(&self) -> BTreeSet<PathBuf> {
        self.0.values().cloned().collect()
    }

    fn check(&self, path: &Path, target: &Path) -> Result<()> {
        if self.0.get(path).is_none_or(|expected| expected != target) {
            bail!(
                "lockfile target {} changed during publication; retry the command",
                display_path(path)
            );
        }
        Ok(())
    }

    pub fn verify(&self) -> Result<()> {
        for path in self.0.keys() {
            self.check(path, &write_target(path)?)?;
        }
        Ok(())
    }

    pub fn prepare_write(
        &self,
        file: &super::Lockfile,
        path: &Path,
    ) -> Result<Option<super::PreparedWrite>> {
        self.check(path, &write_target(path)?)?;
        let mut write = file.prepare_write(path)?;
        if let Some(prepared) = &mut write {
            let target = location(&prepared.target);
            self.check(path, &target)?;
            prepared.target = target;
        }
        Ok(write)
    }

    pub fn prepare_rollback(
        &self,
        snapshots: &[LockfileSnapshot],
    ) -> Result<Vec<PreparedLockfileRollback>> {
        let rollbacks = prepare_lockfile_rollback(snapshots)?;
        for (snapshot, rollback) in snapshots.iter().zip(&rollbacks) {
            self.check(&snapshot.path, &rollback.path)?;
        }
        Ok(rollbacks)
    }
}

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
                location(&snapshot.path)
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn aliases_share_a_guard_and_retargeting_cannot_redirect_a_batch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("real.lock");
        let alias = dir.path().join("mise.lock");
        let other = dir.path().join("new.lock");
        fs::write(&target, "old")?;
        fs::write(&other, "other")?;
        symlink(&target, &alias)?;
        let paths = PublicationTargets::capture([&alias, &target])?;
        assert_eq!(paths.lock_paths(), BTreeSet::from([target.canonicalize()?]));
        let rollbacks = paths.prepare_rollback(&[LockfileSnapshot {
            path: alias.clone(),
            content: Some(fs::read(&alias)?),
        }])?;
        fs::remove_file(&alias)?;
        symlink(&other, &alias)?;
        assert!(paths.verify().is_err());
        assert!(
            paths
                .prepare_write(&lockfile::Lockfile::default(), &alias)
                .is_err()
        );
        restore_lockfile_snapshots(rollbacks)?;
        assert_eq!(fs::read_to_string(&target)?, "old");
        assert_eq!(fs::read_to_string(&alias)?, "other");
        Ok(())
    }
}
