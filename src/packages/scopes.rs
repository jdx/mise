//! Collect project groups without merging sibling configuration hierarchies.
use super::Scope;
use crate::config::{Config, Settings};
use eyre::Result;
use std::collections::BTreeSet;

pub async fn lock_scopes(config: &Config, global: bool, local: bool) -> Result<Vec<Scope>> {
    let mut groups = if global {
        Scope::project_for(config, true)?.into_iter().collect()
    } else {
        install_scopes(config, config.monorepo_lockfile_root().is_some()).await?
    };
    groups.retain(|scope| scope.global == global && scope.local == local);
    Ok(groups)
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
