//! Collect project groups without merging sibling configuration hierarchies.
use super::Scope;
use crate::config::{Config, Settings, SettingsExt};
use eyre::Result;
use std::collections::{BTreeMap, BTreeSet};

pub async fn lock_scopes(config: &Config, global: bool, local: bool) -> Result<Vec<Scope>> {
    let enabled = Settings::get().experimental_enabled(&mise_config::experimental::PACKAGES);
    let views = if enabled && !global && config.monorepo_lockfile_root().is_some() {
        config.monorepo_config_hierarchies().await?
    } else {
        Vec::new()
    };
    let mut groups = BTreeMap::new();
    let mut candidates = BTreeMap::new();
    let mut declared = BTreeSet::new();
    for view in views.iter().map(AsRef::as_ref).chain([config]) {
        if let Some(scope) = Scope::project_for_lock(view, global, local)? {
            groups.insert((scope.path.clone(), scope.id.clone()), scope);
        }
        if !enabled || !Settings::get().lockfile_auto_prune || Settings::safe_mode() {
            continue;
        }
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
            if scope.global == global && scope.local == local && scope.path.is_file() {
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
            && !groups.contains_key(&key)
            && scope.locked(views.read(config, &scope.path)?).is_some()
        {
            groups.insert(key, scope);
        }
    }
    Ok(groups.into_values().collect())
}

pub async fn install_scopes(config: &Config, monorepo: bool) -> Result<Vec<Scope>> {
    let mut result = Vec::new();
    if monorepo && Settings::get().experimental_enabled(&mise_config::experimental::PACKAGES) {
        for view in config.monorepo_config_hierarchies().await? {
            result.extend(Scope::project(&view)?);
        }
    }
    result.extend(Scope::project(config)?);
    // Several children can inherit the same project group.
    let mut seen = BTreeSet::new();
    result.retain(|scope| seen.insert((scope.path.clone(), scope.id.clone())));
    Ok(result)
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
