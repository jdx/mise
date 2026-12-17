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
            let scope = Scope::new(view, file, "project".into(), Default::default());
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
    for (key, scope) in candidates {
        if !declared.contains(&key)
            && !groups.contains_key(&key)
            && scope
                .locked(&crate::lockfile::read_lockfile_as_trusted(
                    config,
                    &scope.path,
                )?)
                .is_some()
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
