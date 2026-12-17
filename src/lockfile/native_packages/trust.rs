//! Trust for native package locks selected by inherited declarations.

use super::{inherited_local_paths, legacy_configs};
use crate::config::{Config, SettingsExt, config_file::config_root::project_by_name};
use crate::lockfile;
use crate::packages::NativeLocks;
use std::path::Path;

fn declares_packages(file: &Path) -> bool {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .is_some_and(|doc| {
            doc.get("packages")
                .and_then(toml::Value::as_table)
                .is_some_and(|p| !p.is_empty())
        })
}

/// A shared environment lock may have no config of its own at the root.
/// Build the permitted project IDs from registered children, never from
/// paths supplied by the lockfile. An emptied declaration can still own
/// a stale group that auto-prune needs to remove.
fn trusted_child_groups(config: &Config, base: &Path, path: &Path, locks: &NativeLocks) -> bool {
    use crate::config::config_file::{is_trusted, vouches_for_project};
    use crate::config::{config_path_is_ignored, config_paths_in_dir, is_global_config};

    if base.is_symlink()
        || !is_trusted(base)
        || lockfile::leads_out_of(path, base)
        || lockfile::symlink_below(base, path).is_some()
    {
        return false;
    }
    let trusted_config = |file: &Path| {
        file.starts_with(base)
            && file.extension().is_some_and(|ext| ext == "toml")
            && lockfile::symlink_below(base, file).is_none()
            && !is_global_config(file)
            && !config_path_is_ignored(file, false)
            && !crate::config::is_project_link_to_global_config(file)
            && vouches_for_project(file)
    };
    let mut allowed = std::collections::BTreeSet::new();
    let mut task_owners = std::collections::BTreeSet::new();
    let Ok(children) = config.monorepo_config_root_dirs_for_lockfiles() else {
        return false;
    };
    for child in children.into_iter().chain([base.to_path_buf()]) {
        let Ok(relative) = child.strip_prefix(base) else {
            continue;
        };
        if lockfile::symlink_below(base, &child).is_some() || !is_trusted(&child) {
            continue;
        }
        // A child can inherit both the environment and the local overlay.
        // Only an active, trusted ancestor declaration can supply that
        // environment when neither file names one itself.
        let inherited_env = config.config_files.iter().find_map(|(file, decl)| {
            let parent = project_by_name(file);
            (!decl.packages().is_empty()
                && !lockfile::is_local_config(file)
                && lockfile::extract_env_from_config_path(file).is_some()
                && parent != child
                && child.starts_with(&parent)
                && is_trusted(&parent)
                && trusted_config(file))
            .then_some(file.as_path())
        });
        let Ok(dir) = crate::packages::scope_dir(relative) else {
            continue;
        };
        let files = config_paths_in_dir(&child);
        let local = files.iter().any(|file| {
            lockfile::is_local_config(file)
                && trusted_config(file)
                && project_by_name(file) == child
                && lockfile::lockfile_path_for_config(file, Some(base)).0 == path
        });
        let owns = files.into_iter().any(|file| {
            if lockfile::is_local_config(&file)
                || !trusted_config(&file)
                || project_by_name(&file) != child
            {
                return false;
            }
            child
                .ancestors()
                .skip(usize::from(
                    lockfile::extract_env_from_config_path(&file).is_none(),
                ))
                .take_while(|dir| dir.starts_with(base))
                .filter(|dir| is_trusted(dir))
                .flat_map(config_paths_in_dir)
                .any(|overlay| {
                    lockfile::is_local_config(&overlay)
                        && trusted_config(&overlay)
                        && path.file_name().is_some_and(|name| {
                            let variant =
                                if lockfile::extract_env_from_config_path(&overlay).is_some() {
                                    overlay.as_path()
                                } else {
                                    inherited_env.unwrap_or(&overlay)
                                };
                            name == crate::packages::inherited_local_name(&file, variant).as_str()
                        })
                })
        });
        if owns {
            allowed.insert(if dir.is_empty() {
                "project".into()
            } else {
                format!("{dir}/project")
            });
        }
        // The same trusted ancestor can supply a local task template.
        if owns || local {
            task_owners.insert(dir);
        }
    }
    locks.values().all(|groups| {
        groups.keys().all(|id| {
            // A directory component or a task name can itself contain
            // "/task:". Never guess an owner for an ambiguous group.
            if let Some(name) = id.strip_prefix("task:") {
                return !name.contains("/task:") && task_owners.contains("");
            }
            allowed.contains(id)
                || id.split_once("/task:").is_some_and(|(dir, name)| {
                    !name.contains("/task:") && task_owners.contains(dir)
                })
        })
    })
}

/// A template or a child declaration can select an environment lock with
/// no adjacent config. Only a complete discovery can identify its owners.
fn trusted_environment_groups(
    config: &Config,
    task_view: &Config,
    path: &Path,
    locks: &NativeLocks,
    env: &str,
) -> bool {
    use crate::config::config_file::{is_path_trusted, is_trusted, vouches_for_project};
    use crate::packages::Scope;

    let Ok(project) = Scope::project_for_lock(config, false, false) else {
        return false;
    };
    let base = config.monorepo_lockfile_root();
    let children = if let Some(root) = &base {
        if root.is_symlink() || !is_trusted(root) || lockfile::symlink_below(root, path).is_some() {
            return false;
        }
        let Ok(children) = config.monorepo_config_root_dirs_for_lockfiles() else {
            return false;
        };
        children
    } else {
        Vec::new()
    };
    let trusted = |file: &Path| {
        !file.is_symlink()
            && !lockfile::is_local_config(file)
            && !crate::config::is_global_config(file)
            && !crate::config::is_project_link_to_global_config(file)
            && is_path_trusted(file)
    };
    let mut allowed = std::collections::BTreeSet::new();
    if let Some(scope) = &project
        && scope.path == path
        && config.config_files.iter().all(|(file, decl)| {
            decl.packages().is_empty() || lockfile::is_local_config(file) || trusted(file)
        })
    {
        allowed.insert(scope.id.clone());
        if locks
            .values()
            .all(|groups| groups.keys().all(|id| id == &scope.id))
        {
            return true;
        }
    }
    task_view.loaded_task_maps(true).iter().any(|tasks| {
        let mut allowed = allowed.clone();
        for task in tasks.package_declarations() {
            if task.global
                || task.packages.is_empty()
                || task.remote_file_source.is_some()
                || task.remote_include.is_some()
                || task.remote_package_owner.is_some()
                || task.package_overlay_path.is_some()
                || !task.config_sources().into_iter().all(trusted)
            {
                continue;
            }
            let Some(file) = task.package_lock_owner(config) else {
                continue;
            };
            let owner = project_by_name(&file);
            if !trusted(&file)
                || !vouches_for_project(&file)
                || owner.is_symlink()
                || lockfile::symlink_below(&owner, &file).is_some()
                || !task.config_source.starts_with(&owner)
                || lockfile::symlink_below(&owner, &task.config_source).is_some()
            {
                continue;
            }
            if let Some(root) = &base {
                if !owner.starts_with(root)
                    || !is_trusted(&owner)
                    || lockfile::symlink_below(root, &owner).is_some()
                    || (owner != *root && !children.contains(&owner))
                {
                    continue;
                }
            } else if !config.config_files.contains_key(&file) {
                continue;
            }
            let selected = task.config_sources().into_iter().any(|source| {
                let parent = project_by_name(source);
                lockfile::extract_env_from_config_path(source).as_deref() == Some(env)
                    && owner.starts_with(&parent)
                    && !parent.is_symlink()
                    && lockfile::symlink_below(&parent, &owner).is_none()
                    && lockfile::symlink_below(&parent, source).is_none()
                    && vouches_for_project(source)
                    && (config.config_files.contains_key(source)
                        || (base.is_some()
                            && parent == owner
                            && crate::config::config_paths_in_dir(&owner)
                                .contains(&source.to_path_buf())))
            });
            if (selected || project.as_ref().is_some_and(|p| p.path == path))
                && let Ok(scope) = Scope::from_task(config, project.as_ref(), task)
                && scope.path == path
            {
                allowed.insert(scope.id);
            }
        }
        locks
            .values()
            .all(|groups| groups.keys().all(|id| allowed.contains(id)))
    })
}

/// A local overlay can vouch only for its own filename beside a trusted
/// child config, and only for groups whose owning configs are trusted.
pub(in crate::lockfile) fn trusted_inherited_local(
    config: &Config,
    task_view: &Config,
    path: &Path,
    locks: &NativeLocks,
) -> bool {
    let trusted = |file: &Path| {
        !crate::config::is_project_link_to_global_config(file)
            && crate::config::config_file::is_path_trusted(file)
    };
    if locks.is_empty()
        || crate::config::Settings::safe_mode()
        || path.is_symlink()
        || config
            .config_files
            .iter()
            .any(|(file, decl)| !decl.packages().is_empty() && !trusted(file))
    {
        return false;
    }
    let local = lockfile::is_local_config(path);
    if !local {
        let Some(env) = lockfile::extract_env_from_config_path(&path.with_extension("toml")) else {
            return false;
        };
        if locks
            .values()
            .any(|groups| groups.keys().any(|id| id != "project"))
        {
            return trusted_environment_groups(config, task_view, path, locks, &env);
        }
    }
    if let Some(base) = config.monorepo_lockfile_root()
        && path.parent() == Some(crate::config::monorepo_lockfile_dir(&base).as_path())
        && locks
            .values()
            .any(|groups| groups.keys().any(|id| id != "project"))
    {
        return trusted_child_groups(config, &base, path, locks);
    }
    if crate::packages::Scope::project_for_lock(config, false, local)
        .is_ok_and(|scope| scope.is_some_and(|s| s.path == path))
    {
        return true;
    }
    if locks
        .values()
        .any(|groups| groups.keys().any(|key| key != "project"))
    {
        if !local || config.monorepo_lockfile_root().is_some() {
            return false;
        }
        let Ok(project) = crate::packages::Scope::project(config) else {
            return false;
        };
        // Require one completed discovery to vouch for every group. This
        // includes scripts and TOML includes after template resolution.
        return task_view.loaded_task_maps(false).iter().any(|tasks| {
            let mut allowed = std::collections::BTreeSet::new();
            for task in tasks.package_declarations() {
                if !task.global
                    && !task.packages.is_empty()
                    && task.remote_file_source.is_none()
                    && let Some(file) = task.package_lock_owner(config)
                    && file.parent() == path.parent()
                    // A local task can inherit a named project group even
                    // without an additional local template.
                    && let Some(overlay) = task.package_overlay_path.as_deref().or_else(|| {
                        (lockfile::is_local_config(&file) && task.config_source == file)
                            .then_some(file.as_path())
                    })
                    && !crate::config::is_global_config(&file)
                    && !crate::config::is_global_config(overlay)
                    && config.config_files.contains_key(&file)
                    && config.config_files.contains_key(overlay)
                    && project_by_name(&file).starts_with(project_by_name(overlay))
                    && crate::packages::Scope::from_task(config, project.as_ref(), task)
                        .is_ok_and(|scope| scope.path == path)
                    && trusted(&file)
                    && trusted(overlay)
                    && task
                        .additional_config_sources
                        .iter()
                        .all(|path| trusted(path))
                    && if task.remote_include.is_some() {
                        task.remote_include_config.as_deref().is_some_and(|source| {
                            !crate::config::is_global_config(source)
                                && project_by_name(&file).starts_with(project_by_name(source))
                                && trusted(source)
                                && config.pins_included_task_packages(task, source, overlay)
                        })
                    } else {
                        trusted(&task.config_source)
                    }
                {
                    allowed.insert(format!("task:{}", task.name));
                }
            }
            locks
                .values()
                .all(|groups| groups.keys().all(|id| allowed.contains(id)))
        });
    }
    // Outside a shared monorepo only the loaded config pair can vouch for
    // a stale project group. Never extend this to tools or task groups.
    let Some(base) = config.monorepo_lockfile_root() else {
        return config.config_files.keys().any(|file| {
            crate::packages::scopes::inherited_candidates(config, file)
                .iter()
                .any(|(scope, _)| scope.path == path)
        });
    };
    legacy_configs(path, &base).any(|file| {
        inherited_local_paths(config, &file, &base)
            .iter()
            .any(|p| p == path)
            && trusted(&file)
            && declares_packages(&file)
    })
}
