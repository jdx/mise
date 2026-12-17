//! Plan edits for both the active environment and the underlying declarations.
use super::{Discovery, collect_scopes};
use crate::config::Config;
use crate::packages::Scope;
use crate::task::{Task, TaskLoadContext};
use eyre::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

// A base edit also needs the roots seen outside MISE_ENV, with any
// non-environment local config still applied in its usual precedence.
pub(super) fn base_edit_view(config: &Config, path: &std::path::Path) -> Option<Arc<Config>> {
    if crate::lockfile::extract_env_from_config_path(path).is_some() {
        return None;
    }
    // A shared lock covers children whose environment files are loaded
    // during task discovery, even when the root has no such file.
    let child_overlays =
        !crate::env::MISE_ENV_WITH_AUTO.is_empty() && config.monorepo_lockfile_root().is_some();
    if !child_overlays
        && !config
            .config_files
            .keys()
            .any(|file| crate::lockfile::extract_env_from_config_path(file).is_some())
    {
        return None;
    }
    let mut files = config.config_files.clone();
    files.retain(|file, _| crate::lockfile::extract_env_from_config_path(file).is_none());
    Some(config.with_config_files(files))
}

pub async fn edit_scopes(
    config: &Config,
    project: Option<Scope>,
    path: &std::path::Path,
    mut snapshot: impl FnMut(&BTreeMap<String, Task>) -> Result<()>,
) -> Result<Vec<Scope>> {
    let context = TaskLoadContext {
        load_all: config.monorepo_lockfile_root().is_some(),
        ..Default::default()
    };
    let mut groups = collect_scopes(
        config,
        project,
        context.clone(),
        Discovery::Edit { path, base: false },
        &mut snapshot,
    )
    .await?;
    if let Some(base) = base_edit_view(config, path) {
        let base_groups = collect_scopes(
            &base,
            Scope::project(&base)?,
            context,
            Discovery::Edit { path, base: true },
            snapshot,
        )
        .await?;
        let target = crate::lockfile::lockfile_path_for_config(
            path,
            config.monorepo_lockfile_root().as_deref(),
        )
        .0;
        let mut seen = groups
            .iter()
            .map(|g| (g.path.clone(), g.id.clone()))
            .collect::<BTreeSet<_>>();
        for group in base_groups {
            if group.path.parent() == target.parent()
                && group.global == crate::config::is_global_config(path)
                && seen.insert((group.path.clone(), group.id.clone()))
            {
                groups.push(group);
            }
        }
    }
    Ok(groups)
}

async fn task_variants(
    config: &Config,
    project: Option<Scope>,
    task: Task,
    canonical: &str,
    groups: &mut Vec<Scope>,
) -> Result<()> {
    let shared = config.shared_package_task(&task).await?;
    let use_project = task.packages.is_empty();
    for mut variant in std::iter::once(task).chain(shared) {
        canonical.clone_into(&mut variant.name);
        // The project can select a named environment lock. Locate the
        // old group in that lock before clearing its last requirement.
        let mut scope = Scope::from_task(config, project.as_ref(), &variant)?;
        if variant.packages.is_empty() {
            scope.roots.clear();
        }
        groups.push(scope);
    }
    // Retire the empty task group and install the project group it will
    // use next. Never retire an unrelated unsupported project lock.
    if use_project {
        groups.extend(project.filter(|s| s.unavailable_provider().is_none()));
    }
    Ok(())
}

// Inline tasks come from the proposed config map. An included file is
// separate, so discover which file the base project selects before applying
// the in-memory edit. An environment-only include must not invent a base task.
async fn base_task_variant(view: &Arc<Config>, edited: &Task) -> Result<Option<Task>> {
    let root = match edited.package_include_root(view) {
        Some(root) => root.to_owned(),
        None => {
            let Some(owner) = view.config_files.get(&edited.config_source) else {
                return Ok(None);
            };
            owner.config_root()
        }
    };
    let tasks = crate::config::load_tasks_in_dir(view, &root, &view.config_files).await?;
    let mut task = tasks
        .into_iter()
        .find(|t| t.name == edited.name && t.config_source == edited.config_source);
    if edited.is_toml_include()
        && let Some(included) = &mut task
    {
        eyre::ensure!(
            included.package_include_root(view).is_some(),
            "cannot edit packages of an included task with inherited base requirements"
        );
        included.packages.clone_from(&edited.packages);
    }
    Ok(task)
}

pub async fn task_edit_scopes(
    before: &Config,
    proposed: &Config,
    project: Option<Scope>,
    previous: &Task,
    edited: Task,
) -> Result<Vec<Scope>> {
    let mut groups = Vec::new();
    // Resolve shared variants before restoring the canonical monorepo
    // name. Lookups inside a single config use the unqualified task name.
    let path = edited
        .package_include_root(proposed)
        .unwrap_or(&edited.config_source);
    let base = base_edit_view(proposed, path);
    let base_task = match &base {
        Some(view) => base_task_variant(view, &edited).await?,
        None => None,
    };
    task_variants(proposed, project, edited, &previous.name, &mut groups).await?;
    if let (Some(view), Some(task)) = (base, base_task) {
        task_variants(
            &view,
            Scope::project(&view)?,
            task,
            &previous.name,
            &mut groups,
        )
        .await?;
    }
    let mut seen = BTreeSet::new();
    groups.retain(|s| seen.insert((s.path.clone(), s.id.clone())));
    // Shadowing the last inherited difference moves a task out of its
    // local lock. The obsolete entry would invalidate sibling tasks.
    if previous.package_overlay_path.is_some() && !previous.packages.is_empty() {
        let mut old = Scope::from_task(before, Scope::project(before)?.as_ref(), previous)?;
        if old.local && !seen.contains(&(old.path.clone(), old.id.clone())) {
            old.roots.clear();
            groups.push(old);
        }
    }
    Ok(groups)
}
