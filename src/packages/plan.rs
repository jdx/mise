use super::{NativeLock, Scope, ensure_enabled};
use crate::config::{Config, SettingsExt};
use crate::lock_file::LockFile;
use crate::lockfile::Lockfile;
use crate::platform::Platform;
use eyre::{Result, ensure};
use rattler_conda_types::RepoDataRecord;
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Reuse a matching group, resolve only new or changed requests.
    Sync,
    /// A partial removal can leave an unsupported provider. In that case
    /// retire the old pin without pretending the remaining group is usable.
    Remove,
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
    // Only a full local lock has a complete view of the project's tasks.
    retired: Option<(std::path::PathBuf, super::NativeLocks)>,
}

fn distinct_targets<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Result<()> {
    let paths = paths.into_iter().collect::<BTreeSet<_>>();
    let targets = crate::lockfile::transaction::PublicationTargets::capture(&paths)?;
    ensure!(
        targets.lock_paths().len() == paths.len(),
        "native package lockfiles must point to distinct files"
    );
    Ok(())
}

impl Plan {
    /// Resolve every affected scope before writing either declarations or locks.
    pub async fn prepare(config: &Config, scopes: Vec<Scope>, mode: Mode) -> Result<Self> {
        Self::prepare_before(config, scopes, mode, None).await
    }

    pub async fn prepare_before(
        config: &Config,
        scopes: Vec<Scope>,
        mode: Mode,
        before_date: Option<jiff::Timestamp>,
    ) -> Result<Self> {
        Self::default()
            .resolve_scopes(config, scopes, mode, before_date, Default::default())
            .await
    }

    /// Only the current project's own inherited local lock is in scope.
    /// Shared monorepos and partial lock commands may omit whole projects.
    pub async fn prepare_lock(
        config: &Config,
        scopes: Vec<Scope>,
        before_date: Option<jiff::Timestamp>,
    ) -> Result<Self> {
        let mut views = super::LockViews::default();
        let mut plan = Self::default();
        if scopes.iter().any(|s| s.local && !s.global)
            && crate::config::Settings::get().lockfile_auto_prune
            && !crate::config::Settings::safe_mode()
            && config.monorepo_lockfile_root().is_none()
            && let Some(project) = Scope::project_for_lock(config, false, true)?
            && scopes
                .iter()
                .any(|s| s.local && !s.global && s.path == project.path && s.id == project.id)
        {
            let active = scopes
                .iter()
                .filter(|s| s.path == project.path)
                .map(|s| s.id.as_str())
                .collect();
            if let Some((view, retired)) =
                Lockfile::inherited_local_relock(config, &project.path, &active)?
            {
                views.0.insert(project.path.clone(), view);
                plan.retired = Some((project.path, retired));
            }
        }
        plan.resolve_scopes(config, scopes, Mode::Sync, before_date, views)
            .await
    }

    async fn resolve_scopes(
        mut self,
        config: &Config,
        scopes: Vec<Scope>,
        mode: Mode,
        before_date: Option<jiff::Timestamp>,
        mut views: super::LockViews,
    ) -> Result<Self> {
        distinct_targets(scopes.iter().map(|scope| scope.path.as_path()))?;
        let changes = &mut self.changes;
        for scope in scopes {
            ensure_enabled()?;
            let file = views.read(config, &scope.path)?;
            let before = scope.locked(file).cloned();
            let (after, records) = if scope.roots.is_empty()
                || (mode == Mode::Remove && scope.unavailable_provider().is_some())
            {
                ensure!(
                    mode != Mode::Locked || before.is_none(),
                    "locked native package group {} changed",
                    scope.id
                );
                (None, Vec::new())
            } else {
                let locked = match mode {
                    Mode::Locked => Some(scope.matching(file)?),
                    Mode::Sync | Mode::Remove => {
                        before.as_ref().filter(|pin| pin.roots == scope.roots)
                    }
                    Mode::Upgrade => None,
                };
                #[cfg(unix)]
                let locked = match locked {
                    Some(pin)
                        if matches!(mode, Mode::Sync | Mode::Remove)
                            && !super::conda::same_channel(&pin.group)? =>
                    {
                        None
                    }
                    other => other,
                };
                let (group, records) = resolve(&scope, locked, before_date).await?;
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
        Ok(self)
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

    pub fn pending_install(&self) -> Result<bool> {
        for change in &self.changes {
            if change.before != change.after {
                return Ok(true);
            }
            #[cfg(unix)]
            if let Some(pin) = &change.after
                && !super::conda::installed(&pin.group, &change.records)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.changes
            .iter()
            .map(|change| change.scope.path.as_path())
    }

    /// Update the migrated lock in memory, before publishing any tool changes.
    pub fn apply_to(&self, path: &Path, file: &mut Lockfile) -> Result<bool> {
        let mut changed = false;
        if let Some((target, retired)) = &self.retired
            && target == path
        {
            for (platform, stale) in retired {
                let groups = file
                    .native_packages_mut()
                    .get_mut(platform)
                    .ok_or_else(|| eyre::eyre!("native package lock changed concurrently"))?;
                for (id, expected) in stale {
                    ensure!(
                        groups.get(id) == Some(expected),
                        "native package lock changed concurrently in {}",
                        path.display()
                    );
                    groups.remove(id);
                }
                changed = true;
            }
        }
        for change in self
            .changes
            .iter()
            .filter(|change| change.scope.path == path)
        {
            let current = change.scope.locked(file);
            if current == change.after.as_ref() {
                continue;
            }
            ensure!(
                current == change.before.as_ref(),
                "native package lock changed concurrently or contains an untrusted group in {}. Check the lockfile and config trust before retrying",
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
        Ok(changed)
    }

    /// Match the view used by prepare, including trusted legacy groups. Take
    /// source and target guards together so migration cannot race a writer.
    pub fn publish(&self, config: &Config, edit: impl FnOnce() -> Result<()>) -> Result<()> {
        let paths: BTreeSet<_> = self.paths().collect();
        let migrations: Vec<_> = crate::lockfile::monorepo_lockfile_migration_paths(config)
            .into_iter()
            .filter(|(_, target)| paths.contains(target.as_path()))
            .collect();
        let mut guarded = paths.clone();
        guarded.extend(migrations.iter().map(|(source, _)| source.as_path()));
        let targets = crate::lockfile::transaction::PublicationTargets::capture(guarded)?;
        let _guards = targets
            .lock_paths()
            .into_iter()
            .map(|path| LockFile::new(&path).lock())
            .collect::<Result<Vec<_>>>()?;
        use crate::lockfile::transaction::{LockfileSnapshot, publish_or_restore};
        targets.verify()?;
        distinct_targets(paths.iter().copied())?;
        let snapshots = paths
            .iter()
            .map(|path| {
                let content = match std::fs::read(path) {
                    Ok(data) => Some(data),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e.into()),
                };
                Ok(LockfileSnapshot {
                    path: path.to_path_buf(),
                    content,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let rollbacks = targets.prepare_rollback(&snapshots)?;
        let mut migration = crate::lockfile::MigrationCleanup::default();
        let mut graphs = Vec::new();
        publish_or_restore(rollbacks, |rollback| {
            migration = crate::lockfile::migrate_monorepo_lockfiles_already_locked(
                config,
                false,
                &migrations,
                None,
                &targets,
                rollback,
            )?;
            let mut writes = Vec::new();
            for path in paths {
                let mut file = Lockfile::read(path)?;
                if self.apply_to(path, &mut file)? {
                    ensure!(
                        !file.needs_upgrade(),
                        "run `mise lock --upgrade` before adding native packages to {}",
                        path.display()
                    );
                    if let Some(write) = targets.prepare_write(&file, path)? {
                        writes.push(write);
                    }
                }
            }
            for write in writes {
                graphs.push(write.publish_in_transaction(rollback)?);
            }
            // The document verifies its original bytes before committing.
            // Keep it last so a failed lock write cannot leave an edited config.
            migration.retire_sources(edit)
        })?;
        migration.finish()?;
        for graph in graphs {
            graph.prune_after_commit();
        }
        Ok(())
    }
}

#[cfg(unix)]
async fn resolve(
    scope: &Scope,
    locked: Option<&NativeLock>,
    before_date: Option<jiff::Timestamp>,
) -> Result<(super::Group, Vec<RepoDataRecord>)> {
    super::conda::resolve(
        &super::requests(&scope.roots)?,
        locked.map(|pin| &pin.group),
        before_date,
    )
    .await
}

#[cfg(not(unix))]
async fn resolve(
    _: &Scope,
    _: Option<&NativeLock>,
    _: Option<jiff::Timestamp>,
) -> Result<(super::Group, Vec<RepoDataRecord>)> {
    eyre::bail!("native package installation requires Unix")
}
