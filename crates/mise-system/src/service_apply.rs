//! Applying planned service changes in the order that every service manager
//! needs: write down the notified reloads, ask, then make the changes, with
//! those that wait for a `restart_when` check last. `services` (Linux),
//! `services_windows` and `plugin_services` plan the changes and make them.

use indexmap::IndexMap;
use jdx_err::{Result, bail};

use crate::pending_reloads::Recorded;
use crate::restart_gate::RestartWhen;
use crate::services_common::{GatedServices, ServiceNotifications};

/// A planned change to one service.
pub(crate) trait Action: Send + 'static {
    /// The `[bootstrap.services]` entry it applies.
    fn name(&self) -> &str;
    /// The service it changes, spelled the same way for every entry that names it.
    fn unit(&self) -> &str;
    /// Whether the service is one of the user's own service manager.
    fn user(&self) -> bool;
    /// Whether a managed file's `notify` asked for it.
    fn notified(&self) -> bool;
    /// Whether it is made without asking, because of a managed file.
    fn dependency_changed(&self) -> bool;
    /// Recheck prerequisites after a potentially long restart gate.
    fn ready(&mut self) -> Result<bool> {
        Ok(true)
    }
}

/// The manager and the service that an action changes.
pub(crate) type Key = (bool, String);

pub(crate) fn key(action: &impl Action) -> Key {
    (action.user(), action.unit().to_string())
}

/// The check each action waits for, with the entry that set it.
pub(crate) type Gates = IndexMap<Key, (String, RestartWhen)>;

/// Let `action` wait for `check`, which the entry `name` sets.
pub(crate) fn add_gate(
    gates: &mut Gates,
    action: &impl Action,
    name: &str,
    check: &RestartWhen,
) -> Result<()> {
    let key = key(action);
    if let Some((other, existing)) = gates.get(&key)
        && existing != check
    {
        bail!(
            "services: '{other}' and '{name}' both manage {} with a different \
             restart_when; give them the same check or remove one",
            action.unit()
        );
    }
    gates.insert(key, (name.to_string(), check.clone()));
    Ok(())
}

/// What one apply is to change.
pub(crate) struct Changes<A> {
    pub(crate) actions: Vec<A>,
    pub(crate) gates: Gates,
    /// The reloads that earlier applies left.
    pub(crate) recorded: Recorded,
    /// Every entry this apply manages, changed or not.
    pub(crate) configured: Vec<String>,
}

/// A prerequisite can disappear while the operator reads the prompt.
/// Filter before dispatch so a held notification is never marked applied.
pub(crate) fn ready_actions<A: Action>(actions: Vec<A>) -> Result<Vec<A>> {
    let mut ready = Vec::with_capacity(actions.len());
    for mut action in actions {
        if action.ready()? {
            ready.push(action);
        }
    }
    Ok(ready)
}

/// Make `changes` with `apply_now`. A false result means the manager
/// deferred activation. Notified actions always run individually, so a
/// deferred change never acknowledges its pending notification.
pub(crate) fn run<A: Action>(
    changes: Changes<A>,
    notifications: &ServiceNotifications,
    yes: bool,
    apply_now: fn(Vec<A>) -> Result<bool>,
) -> Result<GatedServices> {
    let Changes {
        mut actions,
        gates,
        recorded,
        configured,
    } = changes;
    // Written down before anything changes, so that a reload this run does
    // not make, for whatever reason, is made by a later one.
    let pending = std::sync::Arc::new(crate::pending_reloads::Pending::begin(
        crate::pending_reloads::default_path(),
        &recorded,
        notifications,
        configured.iter().map(String::as_str),
        actions
            .iter()
            .filter(|action| action.notified())
            .map(|action| action.name().to_string()),
    ));
    let is_notified = {
        let keys = actions
            .iter()
            .filter(|action| action.notified())
            .map(key)
            .collect::<std::collections::HashSet<_>>();
        move |key: &Key| keys.contains(key)
    };
    // Only the entry whose action succeeded is done: another entry for the
    // same unit may reload or restart it differently, or fail.
    let mark_applied = move |name: &str| pending.applied(name);
    if actions.is_empty() {
        info!("services: already converged");
        return Ok(GatedServices::default());
    }
    let independent_actions = actions
        .iter()
        .filter(|action| !action.dependency_changed())
        .count();
    if mise_ui::prompt::should_ask(yes)
        && independent_actions > 0
        && !mise_ui::prompt::confirm(format!(
            "services: apply {independent_actions} change(s) not triggered by managed files?"
        ))?
        .is_yes()
    {
        actions.retain(|action| action.dependency_changed());
        if actions.is_empty() {
            info!("services: skipped");
            return Ok(GatedServices::default());
        }
        info!("services: skipped {independent_actions} independent change(s)");
    }
    // An action that would interrupt a unit with `restart_when` runs once
    // its check passes, after the others.
    let (gated, actions): (Vec<_>, Vec<_>) = actions
        .into_iter()
        .partition(|action| gates.contains_key(&key(action)));
    let actions = ready_actions(actions)?;
    let gated = gated
        .into_iter()
        .map(|action| crate::restart_gate::Gated {
            name: action.unit().to_string(),
            check: gates[&key(&action)].1.clone(),
            item: action,
        })
        .collect::<Vec<_>>();
    let gated = if gated.is_empty() {
        GatedServices::default()
    } else {
        let mark_applied = mark_applied.clone();
        GatedServices {
            wait: Some(Box::new(move || {
                crate::restart_gate::apply_when_ready_blocking(
                    "services",
                    gated,
                    false,
                    |mut action| {
                        if !action.ready()? {
                            return Ok(());
                        }
                        let done = action.notified().then(|| action.name().to_string());
                        if apply_now(vec![action])?
                            && let Some(name) = done
                        {
                            mark_applied(&name);
                        }
                        Ok(())
                    },
                )?;
                Ok(())
            })),
        }
    };
    if !actions.is_empty() {
        // A notified change is applied on its own, so that it is marked done
        // as soon as it is made: one left recorded after it was made would
        // restart its service again in the next run. The others go in
        // batches between them, and every change keeps its place in order.
        let mut result: Result<()> = Ok(());
        let mut applied = false;
        let mut record = |outcome: Result<bool>| match outcome {
            Ok(complete) => {
                applied |= complete;
                complete
            }
            Err(err) => {
                if result.is_ok() {
                    result = Err(err);
                } else {
                    warn!("services: {err:#}");
                }
                false
            }
        };
        let mut batch = vec![];
        for action in actions {
            let unit = key(&action);
            if !is_notified(&unit) {
                batch.push(action);
                continue;
            }
            if !batch.is_empty() {
                record(apply_now(std::mem::take(&mut batch)));
            }
            // Another entry for the same unit is applied on its own too, but
            // only the notified action's success makes its reload done.
            let done = action.notified().then(|| action.name().to_string());
            if record(apply_now(vec![action]))
                && let Some(name) = done
            {
                mark_applied(&name);
            }
        }
        if !batch.is_empty() {
            record(apply_now(batch));
        }
        if let Err(err) = result {
            // the gated services are still applied now, rather than left for
            // a later run to replay
            return gated.wait_after(Err(err));
        }
        if applied {
            info!("services: applied changes");
        }
    }
    Ok(gated)
}
