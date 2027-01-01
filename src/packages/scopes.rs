//! Select package groups for the command and each task's owning project.
mod edits;
use edits::base_edit_view;
pub use edits::{edit_scopes, task_edit_scopes};

use super::Scope;
use crate::config::config_file::ConfigFile;
use crate::config::{Config, Settings, SettingsExt};
use crate::task::task_list::GlobalTasks;
use crate::task::{Task, TaskLoadContext};
use itertools::Itertools;
use jdx_err::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn enabled() -> bool {
    Settings::get().experimental_enabled(&mise_config::experimental::PACKAGES)
}

/// A global lock uses only global declarations, even inside a project with
/// its own packages and tasks of the same name.
pub async fn lock_scopes(
    config: &Config,
    global: bool,
    local: bool,
    snapshot: impl FnMut(&BTreeMap<String, Task>) -> Result<()>,
) -> Result<Vec<Scope>> {
    let project = Scope::project_for(config, global, local)?;
    let globals = if global {
        GlobalTasks::Only
    } else {
        GlobalTasks::Exclude
    };
    let all = !global && config.monorepo_lockfile_root().is_some();
    let context = TaskLoadContext {
        globals,
        load_all: all,
        shared_only: !local,
        ..Default::default()
    };
    let mut groups = collect_scopes(
        config,
        project,
        context,
        Discovery::Lock { global, local },
        snapshot,
    )
    .await?;
    groups.retain(|scope| scope.global == global && scope.local == local);
    Ok(groups)
}

pub async fn install_scopes(
    config: &Config,
    monorepo: bool,
    snapshot: impl FnMut(&BTreeMap<String, Task>) -> Result<()>,
) -> Result<Vec<Scope>> {
    collect_scopes(
        config,
        Scope::project(config)?,
        TaskLoadContext {
            load_all: monorepo,
            ..Default::default()
        },
        Discovery::Install,
        snapshot,
    )
    .await
}

enum Discovery<'a> {
    Edit {
        path: &'a std::path::Path,
        base: bool,
    },
    Lock {
        global: bool,
        local: bool,
    },
    Install,
}

pub(crate) fn declares_task_packages(config: &Config) -> bool {
    config.config_files.values().any(|file| {
        file.tasks().iter().any(|t| !t.packages.is_empty())
            || file
                .task_templates()
                .values()
                .any(|t| !t.packages.is_empty())
            || file.monorepo().is_some_and(|workspace| {
                workspace
                    .task_defaults
                    .values()
                    .any(|d| !d.template.packages.is_empty())
            })
    })
}

/// Check local task directories for package declarations even when disabled.
/// Avoid loading unrelated tasks for an ordinary install.
async fn collect_scopes(
    config: &Config,
    project: Option<Scope>,
    context: TaskLoadContext,
    discovery: Discovery<'_>,
    mut snapshot: impl FnMut(&BTreeMap<String, Task>) -> Result<()>,
) -> Result<Vec<Scope>> {
    let mut result = Vec::new();
    let mut projects = BTreeMap::new();
    if context.load_all && enabled() {
        for mut view in config
            .monorepo_hierarchies(matches!(discovery, Discovery::Install))
            .await?
        {
            // The hierarchy loader reads from disk. Resolve each inheriting
            // child against the proposed document before publishing any lock.
            if let Discovery::Edit { path, base } = discovery {
                view = edited_view(config, view, path, base);
            }
            let roots = match discovery {
                Discovery::Lock { global, local } => Scope::project_for(&view, global, local)?,
                Discovery::Install | Discovery::Edit { .. } => Scope::project(&view)?,
            };
            result.extend(roots.clone());
            // Children can inherit the same project root while each has
            // its own task directory.
            if let Some(dir) = view.cwd() {
                projects.insert(dir.to_path_buf(), (view, roots));
            }
        }
    }
    let declared = declares_task_packages(config)
        || projects
            .values()
            .any(|(view, _)| declares_task_packages(view));
    // A script header or included TOML can be the only package declaration.
    // Preflight when disabled, or after failed discovery when enabled.
    // A failed scan cannot rule out requirements, so keep the load error.
    let may_declare_packages = || {
        (context.globals != GlobalTasks::Exclude
            && crate::config::local_global_task_packages(&config.config_files).unwrap_or(true))
            || std::iter::once((None, config))
                .chain(
                    projects
                        .iter()
                        .map(|(dir, (view, _))| (Some(dir), view.as_ref())),
                )
                .any(|(dir, view)| {
                    dir.into_iter()
                        .chain(view.project_root.iter())
                        .cloned()
                        .chain(view.config_files.values().map(|cf| cf.config_root()))
                        .unique()
                        .any(|root| {
                            crate::config::local_task_packages_for_dir(&root, &view.config_files)
                                .unwrap_or(true)
                        })
                })
    };
    if enabled()
        || declared
        || matches!(discovery, Discovery::Lock { .. })
        || may_declare_packages()
    {
        let load = async |ctx: &TaskLoadContext| {
            if matches!(discovery, Discovery::Edit { base: true, .. }) {
                config.package_edit_tasks(ctx).await
            } else {
                config.tasks_with_context(Some(ctx)).await
            }
        };
        let tasks = match load(&context).await {
            Ok(tasks) => Some(tasks),
            // An unreachable task include must not break a plain install.
            // Leave existing task locks alone, as for tool lock updates.
            Err(err)
                if matches!(discovery, Discovery::Install)
                    && enabled()
                    && !declared
                    && !err.is::<crate::config::TaskPackagesDiscovered>()
                    && !may_declare_packages() =>
            {
                warn!("skipping task package discovery: failed to load tasks: {err:#}");
                None
            }
            Err(err) => return Err(err),
        };
        // The ordinary map hides globals shadowed by a project task.
        // They remain runnable with --global and have separate lock IDs.
        let globals = if matches!(discovery, Discovery::Install)
            && enabled()
            && tasks
                .as_ref()
                .is_some_and(|tasks| tasks.values().any(|t| !t.global))
            && config
                .config_files
                .keys()
                .any(|p| crate::config::is_global_config(p))
        {
            Some(
                config
                    .tasks_with_context(Some(&TaskLoadContext {
                        globals: GlobalTasks::Only,
                        ..Default::default()
                    }))
                    .await?,
            )
        } else {
            None
        };
        // A local task or template can hide a shared group of the same name.
        let shared = if let Discovery::Edit { path, .. } = discovery
            && !crate::lockfile::is_local_config(path)
        {
            Some(
                load(&TaskLoadContext {
                    shared_only: true,
                    globals: if crate::config::is_global_config(path) {
                        GlobalTasks::Only
                    } else {
                        GlobalTasks::Exclude
                    },
                    ..context.clone()
                })
                .await?,
            )
        } else {
            None
        };
        let mut inherited = BTreeSet::new();
        for task in tasks
            .iter()
            .chain(globals.iter())
            .chain(shared.iter())
            .flat_map(|tasks| tasks.values())
        {
            // An inherited task without its own requirements still runs
            // against the declaring project's group, not the caller's.
            if task.packages.is_empty() {
                if !enabled()
                    || task.global
                    || task.config_root == config.project_root
                    || (project.is_none() && config.monorepo_root().is_none())
                    || !inherited.insert(task.config_root.as_deref())
                {
                    continue;
                }
            } else {
                super::ensure_enabled()?;
            }
            if let Some(dir) = &task.config_root
                && !projects.contains_key(dir)
                && let Some(view) = task_config(config, task).await?
            {
                let view = match discovery {
                    Discovery::Edit { path, base } => edited_view(config, view, path, base),
                    _ => view,
                };
                let roots = match discovery {
                    Discovery::Lock { global, local } => Scope::project_for(&view, global, local)?,
                    Discovery::Install | Discovery::Edit { .. } => Scope::project(&view)?,
                };
                projects.insert(dir.clone(), (view, roots));
            }
            let (view, owner) = task
                .config_root
                .as_ref()
                .and_then(|dir| projects.get(dir))
                .map_or((config, &project), |(view, roots)| (view.as_ref(), roots));
            if task.packages.is_empty() {
                result.extend(owner.clone());
            } else {
                result.push(Scope::from_task(view, owner.as_ref(), task)?);
            }
        }
        // A task can gain its first package while another group is resolving.
        // Skip the extra reads only for installs with no native groups.
        if !matches!(discovery, Discovery::Install) || !result.is_empty() || project.is_some() {
            for map in tasks.iter().chain(globals.iter()).chain(shared.iter()) {
                snapshot(map)?;
            }
        }
    }
    // A shared edit also changes the reproducible base lock when the
    // effective project has a separate local overlay. Use the in-memory
    // views so child locks see the edit before the file is published.
    if let Discovery::Edit { path, .. } = discovery
        && !crate::lockfile::is_local_config(path)
    {
        let views = projects
            .values()
            .map(|(view, roots)| (view.as_ref(), roots))
            .chain([(config, &project)]);
        for (view, roots) in views {
            if view.config_files.contains_key(path)
                && roots.as_ref().is_some_and(|group| group.local)
            {
                result.extend(Scope::project_for_lock(
                    view,
                    crate::config::is_global_config(path),
                    false,
                )?);
            }
        }
    }
    result.extend(project);
    // Several children can inherit the same project group.
    let mut seen = BTreeSet::new();
    result.retain(|scope| seen.insert((scope.path.clone(), scope.id.clone())));
    if let Discovery::Lock { global, local } = discovery
        && enabled()
        && Settings::get().lockfile_auto_prune
        && !Settings::safe_mode()
    {
        let views = projects
            .values()
            .map(|(view, _)| view.as_ref())
            .chain([config]);
        prune_projects(config, views, global, local, &seen, &mut result)?;
    }
    Ok(result)
}

impl Config {
    /// Replace an existing file in place. ConfigMap is highest precedence
    /// first, so a new file follows overrides and any descendant configs.
    pub fn with_package_edit(
        &self,
        path: &std::path::Path,
        next: Arc<dyn ConfigFile>,
    ) -> Arc<Config> {
        let mut files = self.config_files.clone();
        if let Some(file) = files.get_mut(path) {
            *file = next;
        } else {
            let root = next.config_root();
            let index = files
                .iter()
                .take_while(|(p, file)| {
                    crate::config::is_override_config(p) || file.config_root().starts_with(&root)
                })
                .count();
            files.shift_insert(index, path.to_owned(), next);
        }
        self.with_config_files(files)
    }
}

fn edited_view(
    config: &Config,
    view: Arc<Config>,
    path: &std::path::Path,
    base: bool,
) -> Arc<Config> {
    let view = if base {
        base_edit_view(&view, path).unwrap_or(view)
    } else {
        view
    };
    let next = &config.config_files[path];
    // A new file is visible to descendants. Never inject an existing
    // config omitted by discovery or a proposal from an unrelated project.
    if view.config_files.contains_key(path)
        || (matches!(path.try_exists(), Ok(false))
            && view
                .project_root
                .as_ref()
                .is_some_and(|dir| dir.starts_with(next.config_root())))
    {
        view.with_package_edit(path, next.clone())
    } else {
        view
    }
}

fn prune_projects<'a>(
    config: &Config,
    views: impl Iterator<Item = &'a Config>,
    global: bool,
    local: bool,
    active: &BTreeSet<(std::path::PathBuf, String)>,
    groups: &mut Vec<Scope>,
) -> Result<()> {
    // A first monorepo lock can inherit pins before its destination exists.
    let migration_targets = crate::lockfile::monorepo_lockfile_migration_paths(config)
        .into_iter()
        .filter_map(|(source, target)| source.is_file().then_some(target))
        .collect::<BTreeSet<_>>();
    let mut candidates = BTreeMap::new();
    let mut declared = BTreeSet::new();
    for view in views {
        // Only consider project scopes owned by loaded configs. Do not
        // remove task groups, other platforms or absent monorepo siblings.
        for (file, decl) in &view.config_files {
            let scope = Scope::new(view, file, "project".into(), Default::default())?;
            if !global && !scope.global && !scope.local {
                for (inherited, overlay_active) in inherited_candidates(view, file) {
                    if inherited.local != local {
                        continue;
                    }
                    let key = (inherited.path.clone(), inherited.id.clone());
                    if overlay_active && !decl.packages().is_empty() {
                        declared.insert(key);
                    } else {
                        candidates.insert(key, inherited);
                    }
                }
            }
            if scope.global == global
                && scope.local == local
                && (scope.path.is_file() || migration_targets.contains(&scope.path))
            {
                let key = (scope.path.clone(), scope.id.clone());
                if decl.packages().is_empty() {
                    candidates.insert(key, scope);
                } else {
                    declared.insert(key);
                }
            }
        }
    }
    let mut views = super::LockViews::default();
    for (key, scope) in candidates {
        if !declared.contains(&key)
            && !active.contains(&key)
            && scope.locked(views.read(config, &scope.path)?).is_some()
        {
            groups.push(scope);
        }
    }
    Ok(())
}

/// A task invoked from another directory inherits packages from its
/// own config hierarchy, regardless of where the caller happens to be.
pub async fn task_config(config: &Config, task: &Task) -> Result<Option<Arc<Config>>> {
    let Some(dir) = task.config_root.as_deref() else {
        return Ok(None);
    };
    if !enabled() || Some(dir) == config.project_root.as_deref() || task.global {
        return Ok(None);
    }
    let (paths, idiomatic) = crate::config::load_config_hierarchy_from_dir(dir).await?;
    let files = crate::config::load_config_files_from_paths(&paths, &idiomatic).await?;
    Ok(Some(config.with_config_files(files)))
}

/// The local overlay can still be loaded after either declaration is
/// emptied. Reconstruct the child's original lock even in that case.
pub(crate) fn inherited_candidates(config: &Config, file: &std::path::Path) -> Vec<(Scope, bool)> {
    use crate::config::config_file::{config_root::project_by_name, is_path_trusted};
    let trusted = |path: &std::path::Path| {
        !crate::config::is_project_link_to_global_config(path) && is_path_trusted(path)
    };
    if !file.extension().is_some_and(|ext| ext == "toml")
        || crate::lockfile::is_local_config(file)
        || crate::config::is_global_config(file)
    {
        return Vec::new();
    }
    let child = project_by_name(file);
    config
        .config_files
        .iter()
        .filter_map(|(overlay, decl)| {
            if crate::config::is_global_config(overlay) {
                return None;
            }
            let parent = project_by_name(overlay);
            if !child.starts_with(&parent)
                || (parent == child
                    && crate::lockfile::extract_env_from_config_path(file).is_none())
            {
                return None;
            }
            let mut scope = Scope::new(config, file, "project".into(), Default::default()).ok()?;
            scope.local = crate::lockfile::is_local_config(overlay);
            if scope.local {
                scope
                    .path
                    .set_file_name(super::inherited_local_name(file, overlay));
            } else {
                if crate::lockfile::extract_env_from_config_path(file).is_some() {
                    return None;
                }
                let env = crate::lockfile::extract_env_from_config_path(overlay)?;
                scope.path.set_file_name(format!("mise.{env}.lock"));
            }
            (scope.path.is_file() && !scope.path.is_symlink() && trusted(file) && trusted(overlay))
                .then(|| (scope, !decl.packages().is_empty()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::config_file::mise_toml::MiseToml;

    #[tokio::test]
    async fn proposed_parent_stays_between_child_and_inherited_configs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = Config::get().await?;
        let file = |name: &str, packages: &str| {
            let path = tmp.path().join(name);
            let file: Arc<dyn ConfigFile> =
                Arc::new(MiseToml::from_str(&format!("[packages]\n{packages}"), &path).unwrap());
            (path, file)
        };
        let ancestor = file("mise.toml", "example = '1'");
        let parent = file("app/mise.toml", "example = '2'\ntest-lib = '2'");
        let child = file("app/web/mise.toml", "test-lib = '3'");
        let path = parent.0.clone();
        let base = config.with_config_files([ancestor.clone()].into());
        let proposed = base.with_package_edit(&path, parent.1);
        assert_eq!(Scope::project(&proposed)?.unwrap().roots["example"], "2");
        let child = config.with_config_files([child, ancestor].into());
        let view = edited_view(&proposed, child, &path, false);
        let group = Scope::project(&view)?.unwrap();
        assert_eq!(group.roots["example"], "2");
        assert_eq!(group.roots["test-lib"], "3");
        assert!(
            !edited_view(&proposed, base, &path, false)
                .config_files
                .contains_key(&path)
        );
        Ok(())
    }

    #[tokio::test]
    async fn global_task_without_packages_uses_global_project_scope() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = Config::get().await?;
        let project_path = tmp.path().join("mise.toml");
        let project_cf: Arc<dyn ConfigFile> =
            Arc::new(MiseToml::from_str("[packages]\nproj-lib = '1'", &project_path).unwrap());
        let global_path = crate::dirs::CONFIG.join("config.toml");
        let global_cf: Arc<dyn ConfigFile> =
            Arc::new(MiseToml::from_str("[packages]\nglobal-lib = '2'", &global_path).unwrap());

        let with_both = config.with_config_files(
            [
                (project_path.clone(), project_cf.clone()),
                (global_path, global_cf),
            ]
            .into(),
        );
        let project_only = config.with_config_files([(project_path, project_cf)].into());

        let global_task = Task {
            global: true,
            ..Default::default()
        };
        let local_task = Task::default();

        let global_scope = Scope::project_for_task(&with_both, Some(&global_task))?.unwrap();
        assert_eq!(global_scope.roots.len(), 1);
        assert_eq!(global_scope.roots["global-lib"], "2");

        let local_scope = Scope::project_for_task(&with_both, Some(&local_task))?.unwrap();
        assert_eq!(local_scope.roots.len(), 1);
        assert_eq!(local_scope.roots["proj-lib"], "1");

        // When global config has no [packages], a global task must not inherit project packages.
        assert!(Scope::project_for_task(&project_only, Some(&global_task))?.is_none());
        Ok(())
    }
}
