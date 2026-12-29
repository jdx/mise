//! Rollback for multi-file lock publication. Prepare replacements before
//! any write so restoring a failed batch needs no additional file data.
use crate::{file::display_path, lockfile};
use jdx_err::{Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

// Resolve parents even for a new file. A dangling final link, unlike a
// live link, is replaced in place by Lockfile::prepare_write.
fn location(path: &Path) -> PathBuf {
    // Use the on-disk spelling on case-insensitive volumes. A final
    // symlink still names the directory entry that could be replaced.
    if !path.is_symlink()
        && let Ok(target) = fs::canonicalize(path)
    {
        return target;
    }
    let path = super::graph::absolute(path);
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => crate::file::desymlink_path(parent).join(name),
        _ => path,
    }
}

pub fn write_target(path: &Path) -> Result<PathBuf> {
    super::ensure_off_network_share(path)?;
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

/// One direct writer. Keep the guard through the read and publication,
/// checking the original spelling again after any wait for the guard.
pub struct GuardedLockfile<'a> {
    path: &'a Path,
    targets: PublicationTargets,
    _guard: Option<fslock::LockFile>,
}

impl<'a> GuardedLockfile<'a> {
    pub fn lock(path: &'a Path, held: Option<&PublicationTargets>) -> Result<Self> {
        let targets = PublicationTargets::capture([path])?;
        let target = &targets.0[path];
        if let Some(held) = held
            && held.0.contains_key(path)
        {
            held.check(path, target)?;
        }
        let guard = if held.is_some_and(|paths| paths.0.values().any(|p| p == target)) {
            None
        } else {
            Some(
                crate::lock_file::LockFile::new(target)
                    .with_callback(|l| debug!("waiting for lock on {}", display_path(l)))
                    .lock()?,
            )
        };
        targets.verify()?;
        Ok(Self {
            path,
            targets,
            _guard: guard,
        })
    }

    pub fn read(&self) -> Result<super::Lockfile> {
        self.targets.verify()?;
        self.read_target()
    }

    fn read_target(&self) -> Result<super::Lockfile> {
        let target = &self.targets.0[self.path];
        if !target.is_file() {
            return Ok(super::Lockfile::default());
        }
        super::Lockfile::read_from(self.path, target)
    }

    pub(super) fn prepare_write(
        &self,
        file: &super::Lockfile,
    ) -> Result<Option<super::PreparedWrite>> {
        self.targets.prepare_write(file, self.path)
    }

    pub fn write(&self, file: &super::Lockfile) -> Result<()> {
        if let Some(write) = self.prepare_write(file)? {
            write.publish()?;
        }
        Ok(())
    }
}

pub struct LockfileSnapshot {
    pub path: PathBuf,
    pub content: Option<Vec<u8>>,
}

pub struct PreparedLockfileRollback {
    path: PathBuf,
    replacement: Replacement,
}

enum Replacement {
    File(crate::file::PreparedAtomicWrite),
    Link(tempfile::TempDir),
    Remove,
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
            let replacement = if let Some(content) = &snapshot.content {
                Replacement::File(crate::file::prepare_atomic_write(&path, content)?)
            } else if path.is_symlink() {
                // A dangling link reads as absent. Stage its exact link text
                // before publishing so rollback only needs a rename.
                let dir = tempfile::tempdir_in(
                    path.parent()
                        .ok_or_else(|| jdx_err::err!("missing lockfile parent"))?,
                )?;
                let target = fs::read_link(&path)?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(target, dir.path().join("link"))?;
                #[cfg(windows)]
                std::os::windows::fs::symlink_file(target, dir.path().join("link"))?;
                Replacement::Link(dir)
            } else {
                Replacement::Remove
            };
            Ok(PreparedLockfileRollback { path, replacement })
        })
        .collect()
}

/// Run `publish`, and put the files of `rollbacks` back as they were if it fails.
pub fn publish_or_restore(
    mut rollbacks: Vec<PreparedLockfileRollback>,
    publish: impl FnOnce(&mut Vec<PreparedLockfileRollback>) -> Result<()>,
) -> Result<()> {
    let Err(err) = publish(&mut rollbacks) else {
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
            Replacement::File(replacement) => replacement.commit(),
            Replacement::Link(_) | Replacement::Remove if rollback.path.is_symlink() => Ok(()),
            Replacement::Link(dir) => {
                fs::rename(dir.path().join("link"), &rollback.path).map_err(Into::into)
            }
            Replacement::Remove => match fs::remove_file(&rollback.path) {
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
    fn a_malformed_native_section_cannot_be_replaced_by_auto_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mise.lock");
        let guard = GuardedLockfile::lock(&path, None)?;
        for text in [
            "lockfile_version = 5\n[native-packages]",
            "lockfile_version = 7\nnative-packages = 1",
        ] {
            fs::write(&path, text)?;
            assert!(guard.read().is_err());
            assert_eq!(fs::read_to_string(&path)?, text);
        }
        Ok(())
    }

    #[test]
    fn direct_writer_rejects_retargeted_links_before_read_and_before_write() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let alias = dir.path().join("mise.lock");
        let old = dir.path().join("old.lock");
        let new = dir.path().join("new.lock");
        fs::write(&old, "# old")?;
        fs::write(&new, "# new")?;
        symlink(&old, &alias)?;
        let guard = GuardedLockfile::lock(&alias, None)?;
        let file = guard.read()?;
        fs::remove_file(&alias)?;
        symlink(&new, &alias)?;
        assert!(guard.read().is_err());
        assert!(guard.write(&file).is_err());
        assert_eq!(fs::read_to_string(&old)?, "# old");
        assert_eq!(fs::read_to_string(&new)?, "# new");
        Ok(())
    }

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
