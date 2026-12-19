use super::selected;
use crate::config::Config;
use crate::lockfile::read_lockfile_as_trusted;
use crate::packages::{NativeLock, Plan, package_name};
use eyre::{Result, ensure};
use std::collections::BTreeMap;

pub(super) async fn list(config: &Config, task: Option<&str>, why: Option<&str>) -> Result<()> {
    let task = super::resolve_task(config, task).await?;
    let owner = match task.as_deref() {
        Some(task) => crate::packages::task_config(config, task).await?,
        None => None,
    };
    let Some(scope) = selected(owner.as_deref().unwrap_or(config), task.as_deref())? else {
        ensure!(why.is_none(), "no native packages configured");
        return Ok(());
    };
    let file = read_lockfile_as_trusted(config, &scope.path)?;
    let pin = scope.locked(&file).filter(|pin| pin.roots == scope.roots);
    let resolved = versions(pin);
    // Unqualified requirements and the current lock both use Conda.
    // Never strip an unrelated provider from a query.
    let mut found = false;
    for (key, version) in &scope.roots {
        if why.is_some_and(|wanted| !super::edit::matches_name(key, wanted)) {
            continue;
        }
        found = true;
        let name = package_name(key).to_ascii_lowercase();
        let selected = resolved.get(&name).map_or("unlocked", String::as_str);
        let source = if let Some(task) = task.as_deref()
            && task.packages.contains_key(key)
        {
            if task.extends.is_some()
                || !task.additional_config_sources.is_empty()
                || task.is_file_task()
                || task.is_toml_include()
            {
                format!("effective requirements of task {}", task.name)
            } else {
                format!("[tasks.{}.packages]", task.name)
            }
        } else {
            "[packages]".to_owned()
        };
        miseprintln!("{key}@{version}  {selected}  {source}");
    }
    if let Some(name) = why {
        if !found
            && let Some(selected) = resolved.get(
                &name
                    .strip_prefix("conda:")
                    .unwrap_or(name)
                    .to_ascii_lowercase(),
            )
        {
            miseprintln!(
                "{selected} is a transitive dependency of {} ({})",
                scope.id,
                scope.roots.keys().cloned().collect::<Vec<_>>().join(", ")
            );
            found = true;
        }
        ensure!(found, "{name} is not in the selected package group");
        if pin.is_some() {
            miseprintln!("Locked in {}", crate::file::display_path(&scope.path));
        }
    }
    Ok(())
}

fn versions(pin: Option<&NativeLock>) -> BTreeMap<String, String> {
    pin.into_iter()
        .flat_map(|p| &p.group.lock.packages)
        .map(|p| {
            (
                p.name.to_ascii_lowercase(),
                format!("conda:{}@{} ({})", p.name, p.version, p.build),
            )
        })
        .collect()
}

pub(in crate::cli) fn preview(plan: &Plan, dry_run: bool) -> Result<()> {
    for change in &plan.changes {
        let before = versions(change.before.as_ref());
        let after = versions(change.after.as_ref());
        let verb = if let Some(provider) = change.scope.unavailable_provider() {
            miseprintln!(
                "Provider {provider} is unavailable. The remaining group cannot be installed."
            );
            if dry_run {
                "Would leave unlocked"
            } else {
                "Leaving unlocked"
            }
        } else if dry_run {
            "Would resolve"
        } else {
            "Resolved"
        };
        miseprintln!(
            "{verb} {} in {}",
            change.scope.id,
            crate::file::display_path(&change.scope.path)
        );
        for (key, version) in &change.scope.roots {
            miseprintln!("  {key}@{version}");
        }
        for (key, old) in &before {
            if !after.contains_key(key) {
                miseprintln!("  - {old}");
            }
        }
        for (key, new) in after {
            match before.get(&key) {
                None => miseprintln!("  + {new}"),
                Some(old) if old != &new => miseprintln!("  {old} -> {new}"),
                _ => {}
            }
        }
    }
    Ok(())
}
