use crate::packages::{NativeLock, Plan};
use eyre::Result;
use std::collections::BTreeMap;

fn versions(pin: Option<&NativeLock>) -> BTreeMap<&str, String> {
    pin.into_iter()
        .flat_map(|p| &p.group.lock.packages)
        .map(|p| {
            (
                p.name.as_str(),
                format!("conda:{}@{} ({})", p.name, p.version, p.build),
            )
        })
        .collect()
}

pub(in crate::cli) fn preview(plan: &Plan, dry_run: bool) -> Result<()> {
    for change in &plan.changes {
        let before = versions(change.before.as_ref());
        let after = versions(change.after.as_ref());
        let verb = if dry_run { "Would resolve" } else { "Resolved" };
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
            match before.get(key) {
                None => miseprintln!("  + {new}"),
                Some(old) if old != &new => miseprintln!("  {old} -> {new}"),
                _ => {}
            }
        }
    }
    Ok(())
}
