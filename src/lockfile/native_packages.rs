//! Native package groups are independent of tools and their shared Conda artifacts.

use super::Lockfile;
use crate::config::{Config, SettingsExt, config_file::config_root::project_by_name};
use crate::packages::NativeLocks;
use eyre::{Result, bail, eyre};
use std::path::{Path, PathBuf};

impl Lockfile {
    /// Solved groups keyed by platform and then by project or task scope.
    pub fn native_packages(&self) -> &NativeLocks {
        &self.native_packages
    }

    /// Update only the platforms and scopes being resolved.
    pub fn native_packages_mut(&mut self) -> &mut NativeLocks {
        &mut self.native_packages
    }
}

pub(super) fn validate(locks: &NativeLocks) -> Result<()> {
    for (platform, scopes) in locks {
        if platform.trim().is_empty() {
            bail!("missing platform in [native-packages]");
        }
        for scope in scopes.keys() {
            // A shared lockfile prefixes the scope with a project directory.
            // A task name may itself contain slashes.
            let task = scope
                .strip_prefix("task:")
                .or_else(|| scope.split_once("/task:").map(|(_, name)| name));
            if scope != "project"
                && !scope.ends_with("/project")
                && task.is_none_or(|name| name.trim().is_empty())
            {
                bail!("expected project or task:<name> scope in [native-packages]");
            }
        }
    }
    Ok(())
}

/// A config may keep its lock below the project (e.g. app/.config/mise.toml).
/// Match the actual config, not a directory name that might itself be a project.
fn legacy_configs<'a>(source: &'a Path, base: &'a Path) -> impl Iterator<Item = PathBuf> + 'a {
    source
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .take_while(move |dir| dir.starts_with(base))
        .flat_map(crate::config::config_paths_in_dir)
        .filter(move |file| {
            file.extension().is_some_and(|ext| ext == "toml")
                && super::lockfile_path_for_config(file, None).0.parent() == source.parent()
        })
}

/// A child declaring packages under a shared config can also have a local
/// lock beside it, named by a local overlay higher in the project tree.
pub(super) fn inherited_local_paths(config: &Config, file: &Path, base: &Path) -> Vec<PathBuf> {
    if super::is_local_config(file) || !file.extension().is_some_and(|ext| ext == "toml") {
        return Vec::new();
    }
    let project = project_by_name(file);
    let lock = super::lockfile_path_for_config(file, None).0;
    config
        .config_files
        .iter()
        .filter_map(|(overlay, decl)| {
            if decl.packages().is_empty() {
                return None;
            }
            let parent = project_by_name(overlay);
            if !parent.starts_with(base)
                || !project.starts_with(&parent)
                || (project == parent && super::extract_env_from_config_path(file).is_none())
            {
                return None;
            }
            if super::is_local_config(overlay) {
                Some(lock.with_file_name(crate::packages::inherited_local_name(file, overlay)))
            } else {
                let env = super::extract_env_from_config_path(overlay)?;
                super::extract_env_from_config_path(file)
                    .is_none()
                    .then(|| lock.with_file_name(format!("mise.{env}.lock")))
            }
        })
        .collect()
}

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
        || super::leads_out_of(path, base)
        || super::symlink_below(base, path).is_some()
    {
        return false;
    }
    let trusted_config = |file: &Path| {
        file.starts_with(base)
            && file.extension().is_some_and(|ext| ext == "toml")
            && super::symlink_below(base, file).is_none()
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
        if super::symlink_below(base, &child).is_some() || !is_trusted(&child) {
            continue;
        }
        // A child can inherit both the environment and the local overlay.
        // Only an active, trusted ancestor declaration can supply that
        // environment when neither file names one itself.
        let inherited_env = config.config_files.iter().find_map(|(file, decl)| {
            let parent = project_by_name(file);
            (!decl.packages().is_empty()
                && !super::is_local_config(file)
                && super::extract_env_from_config_path(file).is_some()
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
            super::is_local_config(file)
                && trusted_config(file)
                && project_by_name(file) == child
                && super::lockfile_path_for_config(file, Some(base)).0 == path
        });
        let owns = files.into_iter().any(|file| {
            if super::is_local_config(&file)
                || !trusted_config(&file)
                || project_by_name(&file) != child
            {
                return false;
            }
            child
                .ancestors()
                .skip(usize::from(
                    super::extract_env_from_config_path(&file).is_none(),
                ))
                .take_while(|dir| dir.starts_with(base))
                .filter(|dir| is_trusted(dir))
                .flat_map(config_paths_in_dir)
                .any(|overlay| {
                    super::is_local_config(&overlay)
                        && trusted_config(&overlay)
                        && path.file_name().is_some_and(|name| {
                            let variant = if super::extract_env_from_config_path(&overlay).is_some()
                            {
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

/// A local overlay can vouch only for its own filename beside a trusted
/// child config, and only for groups whose owning configs are trusted.
pub(super) fn trusted_inherited_local(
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
    let local = super::is_local_config(path);
    if !local
        && (super::extract_env_from_config_path(&path.with_extension("toml")).is_none()
            || locks
                .values()
                .any(|groups| groups.keys().any(|key| key != "project")))
    {
        return false;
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
        return task_view.loaded_task_maps().iter().any(|tasks| {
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
                        (super::is_local_config(&file) && task.config_source == file)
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

/// The shared lockfile uses the config directory relative to the monorepo
/// root. Keep a subproject's `project` distinct from the root's `project`.
pub(super) fn merge_legacy(
    root: &mut NativeLocks,
    other: NativeLocks,
    source: &Path,
    monorepo: Option<&Path>,
) -> Result<()> {
    if other.is_empty() {
        return Ok(());
    }
    let owner = monorepo.and_then(|base| {
        legacy_configs(source, base)
            .find(|file| super::lockfile_path_for_config(file, None).0 == source)
            .or_else(|| {
                // The lock's local or environment name came from an ancestor.
                if !super::is_local_config(source)
                    && super::extract_env_from_config_path(&source.with_extension("toml")).is_none()
                {
                    return None;
                }
                legacy_configs(source, base).find(|file| {
                    !super::is_local_config(file)
                        && super::extract_env_from_config_path(file).is_none_or(|env| {
                            source.file_name().is_some_and(|name| {
                                name == format!("mise.{env}.local.lock").as_str()
                            })
                        })
                })
            })
            .map(|file| project_by_name(&file))
    });
    let dir = monorepo
        .and_then(|base| {
            owner
                .as_deref()
                .or_else(|| source.parent())?
                .strip_prefix(base)
                .ok()
        })
        .filter(|dir| dir.to_str().is_some())
        .ok_or_else(|| eyre!("cannot determine native package scope for legacy lockfile"))?;
    let dir = crate::packages::scope_dir(dir)?;
    for (platform, scopes) in other {
        let kept = root.entry(platform).or_default();
        for (scope, group) in scopes {
            let key = if dir.is_empty() {
                scope
            } else {
                format!("{dir}/{scope}")
            };
            if kept.get(&key).is_some_and(|existing| existing != &group) {
                bail!("conflicting native package groups during monorepo lockfile migration");
            }
            kept.insert(key, group);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packages::NativeLock;
    use std::{collections::BTreeSet, fs};

    fn group() -> NativeLock {
        serde_json::from_value(serde_json::json!({
            "roots": {"zlib": "*"},
            "group": {
                "channel": "test",
                "lock": {"platform":"linux-64", "virtual_packages":[], "packages":[]}
            }
        }))
        .unwrap()
    }

    #[test]
    fn native_groups_survive_tool_writes_and_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mise.lock");
        fs::write(
            &path,
            "lockfile_version = 5\n[[tools.node]]\nversion = '22'\n",
        )
        .unwrap();
        let mut lockfile = Lockfile::read(&path).unwrap();
        let groups = lockfile
            .native_packages_mut()
            .entry("linux-x64".into())
            .or_default();
        let mut task = group();
        task.roots.insert("conda:openssl".into(), ">=3".into());
        groups.insert("task:test.db".into(), task);
        groups.insert("project".into(), group());
        groups.insert("libs/db/project".into(), group());
        lockfile.write(&path).unwrap();

        let mut loaded = Lockfile::read(&path).unwrap();
        assert_eq!(loaded.native_packages(), lockfile.native_packages());
        assert!(loaded.tools_for("node").is_some());
        assert!(!loaded.needs_upgrade());
        loaded.retain_tools_by_short_or_backend(&BTreeSet::new(), &BTreeSet::new());
        loaded.write(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("lockfile_version = 7"));
        assert!(text.contains("native-packages.linux-x64.\"task:test.db\""));
        let mut only_native = Lockfile::read(&path).unwrap();
        assert!(only_native.tools().is_empty());
        assert_eq!(only_native.native_packages(), lockfile.native_packages());
        assert!(only_native.prepare_write(&path).unwrap().is_none());
        only_native.drop_what_needs_trust(&path);
        assert!(only_native.native_packages().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn adding_native_groups_to_an_old_revision_requires_an_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mise.lock");
        fs::write(&path, "lockfile_version = 4\n").unwrap();
        let mut lockfile = Lockfile::read(&path).unwrap();
        lockfile
            .native_packages_mut()
            .entry("linux-x64".into())
            .or_default()
            .insert("project".into(), group());
        assert!(
            lockfile
                .write(&path)
                .unwrap_err()
                .to_string()
                .contains("mise lock --upgrade")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "lockfile_version = 4\n");
        lockfile.upgrade();
        lockfile.write(&path).unwrap();
        lockfile.native_packages_mut().clear();
        lockfile.write(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("lockfile_version = 5"));
        assert!(!text.contains("native-packages"));
    }

    #[test]
    fn legacy_groups_keep_their_project_scope() {
        let mut root =
            NativeLocks::from([("linux-x64".into(), [("project".into(), group())].into())]);
        let other = root.clone();
        let source = Path::new("repo/lib/mise.lock");
        let base = Some(Path::new("repo"));
        merge_legacy(&mut root, other.clone(), source, base).unwrap();
        assert_eq!(root["linux-x64"].len(), 2);
        root.get_mut("linux-x64")
            .unwrap()
            .get_mut("lib/project")
            .unwrap()
            .group
            .channel = "different".into();
        assert!(merge_legacy(&mut root, other, source, base).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn literal_backslash_is_not_a_scope_separator() {
        let mut root = NativeLocks::new();
        for dir in [r"a\b", "a/b"] {
            let mut other = NativeLocks::new();
            other
                .entry("linux-x64".into())
                .or_default()
                .insert("project".into(), group());
            let base = Path::new("/workspace");
            merge_legacy(
                &mut root,
                other,
                &base.join(dir).join("mise.lock"),
                Some(base),
            )
            .unwrap();
        }
        assert!(root["linux-x64"].contains_key(r"a\b/project"));
        assert!(root["linux-x64"].contains_key("a/b/project"));
    }

    #[test]
    fn native_group_credentials_are_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mise.lock");
        let mut lockfile = Lockfile::default();
        let mut pin = group();
        pin.group.channel = "https://example.invalid/?token=synthetic".into();
        lockfile
            .native_packages_mut()
            .entry("linux-x64".into())
            .or_default()
            .insert("project".into(), pin);
        let err = lockfile.write(&path).unwrap_err().to_string();
        assert!(err.contains("credential"));
        assert!(!err.contains("synthetic"));
        assert!(!path.exists());
    }

    #[test]
    fn invalid_native_groups_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mise.lock");
        let mut lockfile = Lockfile::default();
        let scopes = lockfile
            .native_packages_mut()
            .entry("linux-x64".into())
            .or_default();
        scopes.insert("task:".into(), group());
        assert!(lockfile.write(&path).is_err());
        assert!(!path.exists());

        fs::write(
            &path,
            "lockfile_version = 7\n[native-packages.linux-x64.project]\nroots = {}\ngroup = 1\n",
        )
        .unwrap();
        assert!(Lockfile::read(&path).is_err());
    }
}
