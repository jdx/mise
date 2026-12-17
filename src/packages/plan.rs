use super::{NativeLock, Scope, ensure_enabled};
use crate::config::Config;
use crate::lock_file::LockFile;
use crate::lockfile::{Lockfile, read_lockfile_as_trusted};
use crate::platform::Platform;
use eyre::{Result, ensure};
use rattler_conda_types::RepoDataRecord;
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Reuse a matching group, resolve only new or changed requests.
    Sync,
    /// Refuse to solve, even on a fresh machine.
    Locked,
    /// Re-solve the complete affected group within its declared constraints.
    Upgrade,
}

pub struct Change {
    pub scope: Scope,
    pub before: Option<NativeLock>,
    pub after: Option<NativeLock>,
    #[cfg(unix)]
    records: Vec<RepoDataRecord>,
}

#[derive(Default)]
pub struct Plan {
    pub changes: Vec<Change>,
}

impl Plan {
    /// Resolve every affected scope before writing either declarations or locks.
    pub async fn prepare(config: &Config, scopes: Vec<Scope>, mode: Mode) -> Result<Self> {
        let mut changes = Vec::new();
        for scope in scopes {
            ensure_enabled()?;
            let file = read_lockfile_as_trusted(config, &scope.path)?;
            let before = scope.locked(&file).cloned();
            let (after, records) = if scope.roots.is_empty() {
                ensure!(
                    mode != Mode::Locked || before.is_none(),
                    "locked native package group {} changed",
                    scope.id
                );
                (None, Vec::new())
            } else {
                let locked = match mode {
                    Mode::Locked => Some(scope.matching(&file)?),
                    Mode::Sync => before.as_ref().filter(|pin| pin.roots == scope.roots),
                    Mode::Upgrade => None,
                };
                let (group, records) = resolve(&scope, locked).await?;
                (
                    Some(NativeLock {
                        roots: scope.roots.clone(),
                        group,
                    }),
                    records,
                )
            };
            ensure!(
                mode != Mode::Locked || before == after,
                "locked native package group {} changed",
                scope.id
            );
            #[cfg(not(unix))]
            let _ = records;
            changes.push(Change {
                scope,
                before,
                after,
                #[cfg(unix)]
                records,
            });
        }
        Ok(Self { changes })
    }

    pub async fn install(&self) -> Result<()> {
        #[cfg(unix)]
        for change in &self.changes {
            if let Some(pin) = &change.after {
                super::conda::install(&pin.group, &super::requests(&pin.roots)?, &change.records)
                    .await?;
            }
        }
        Ok(())
    }

    /// Tool writes and installs can run concurrently. Re-read under the same
    /// locks as mise lock and update only the platform and scopes we planned.
    pub fn publish(&self, edit: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut by_path = BTreeMap::new();
        for change in &self.changes {
            by_path
                .entry(&change.scope.path)
                .or_insert_with(Vec::new)
                .push(change);
        }
        let _guards = by_path
            .keys()
            .map(|path| LockFile::new(path).lock())
            .collect::<Result<Vec<_>>>()?;
        let mut writes = Vec::new();
        for (path, changes) in by_path {
            let mut file = Lockfile::read(path)?;
            let mut changed = false;
            for change in changes {
                let current = change.scope.locked(&file);
                if current == change.after.as_ref() {
                    continue;
                }
                ensure!(
                    current == change.before.as_ref(),
                    "native package lock changed concurrently in {}. Retry the command",
                    path.display()
                );
                let platform = Platform::current().to_key();
                let locks = file.native_packages_mut();
                let table = locks.entry(platform.clone()).or_default();
                if let Some(pin) = &change.after {
                    table.insert(change.scope.id.clone(), pin.clone());
                } else {
                    table.remove(&change.scope.id);
                    if table.is_empty() {
                        locks.remove(&platform);
                    }
                }
                changed = true;
            }
            if changed {
                ensure!(
                    !file.needs_upgrade(),
                    "run `mise lock --upgrade` before adding native packages to {}",
                    path.display()
                );
                if let Some(write) = file.prepare_write(path)? {
                    writes.push(write);
                }
            }
        }
        edit()?;
        for write in writes {
            write.publish()?;
        }
        Ok(())
    }
}

#[cfg(unix)]
async fn resolve(
    scope: &Scope,
    locked: Option<&NativeLock>,
) -> Result<(super::Group, Vec<RepoDataRecord>)> {
    super::conda::resolve(
        &super::requests(&scope.roots)?,
        locked.map(|pin| &pin.group),
    )
    .await
}

#[cfg(not(unix))]
async fn resolve(_: &Scope, _: Option<&NativeLock>) -> Result<(super::Group, Vec<RepoDataRecord>)> {
    eyre::bail!("native package installation requires Unix")
}
