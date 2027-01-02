//! What `mise run` says about a run after `Finished in`: where its time went.
//! Nothing here is stored. Comparisons with earlier runs come from a CLX
//! recording if the user keeps them, and from mise's own task history.
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use clx::execution::{explain, snapshot};
use serde_json::Value;

use mise_util::time::{format_duration, is_much_slower};

use crate::style;

/// Explaining a shorter run is noise.
const SHORTEST_RUN: u64 = 5_000;
/// A step or a wait below this is not worth a line.
const WORTH_SAYING: u64 = 2_000;

static EXTRA: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// Ask the live display to explain this run when it ends, followed by `extra`.
pub fn request(extra: Vec<String>) {
    *EXTRA.lock().unwrap() = Some(extra);
}

/// The lines asked for with [`request`], for a run that ended with this snapshot.
pub(crate) fn take(run: &Value, baseline: Option<&Value>) -> Vec<String> {
    let Some(extra) = EXTRA.lock().unwrap().take() else {
        return vec![];
    };
    if run["elapsed_ms"].as_u64().unwrap_or(0) < SHORTEST_RUN {
        return vec![];
    }
    let mut out = lines(run, baseline);
    out.extend(extra);
    out.into_iter()
        .map(|l| style::edim(l).to_string())
        .collect()
}

/// One line of the summary, with its name in a column of its own.
pub fn line(name: &str, text: &str) -> String {
    // CLX strips these from labels; a task name can still hold them.
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    format!("  {name:<8} {text}")
}

fn ms(ms: u64) -> String {
    format_duration(Duration::from_millis(ms))
}

fn activities(run: &Value) -> impl Iterator<Item = &Value> {
    run["activities"].as_array().into_iter().flatten()
}

fn lines(run: &Value, baseline: Option<&Value>) -> Vec<String> {
    let baseline = baseline.map(|old| executed_in_both(run, old.clone()));
    let result = explain::explain(run, baseline.as_ref());
    let mut out = vec![];

    // With one activity there is nothing to single out: `Finished in` said it.
    let slowest = &result["slowest_leaf"];
    if activities(run).nth(1).is_some()
        && let Some(path) = slowest["path"].as_str()
        && let Some(elapsed) = slowest["elapsed_ms"].as_u64()
        && elapsed >= WORTH_SAYING
    {
        out.push(line("slowest", &format!("{path}  {}", ms(elapsed))));
    }

    let waited = activities(run)
        .filter_map(|a| Some((a["wait_ms"].as_u64()?, a)))
        .max_by_key(|(waited, _)| *waited)
        .filter(|(waited, _)| *waited >= WORTH_SAYING);
    if let Some((waited, a)) = waited {
        let label = |id: &Value| {
            activities(run)
                .find(|a| a["id"] == *id)
                .and_then(|a| a["label"].as_str())
        };
        let on = a["waited_on"].as_array().and_then(|ids| {
            let names: Vec<_> = ids.iter().filter_map(label).take(3).collect();
            (!names.is_empty()).then(|| names.join(", "))
        });
        out.push(line(
            "waited",
            &format!(
                "{}  {} for {}",
                a["label"].as_str().unwrap_or_default(),
                ms(waited),
                // Without a dependency it waited for a slot, a lock or memory.
                on.as_deref().unwrap_or("capacity"),
            ),
        ));
    }

    if let Some(cache) = cache(run) {
        out.push(line("cache", &cache));
    }

    for change in result["changes"].as_array().into_iter().flatten() {
        let (Some(path), Some(before), Some(after)) = (
            change["path"].as_str(),
            change["previous_ms"].as_u64(),
            change["elapsed_ms"].as_u64(),
        ) else {
            continue;
        };
        if is_much_slower(after, before) {
            out.push(line(
                "slower",
                &format!("{path}  {}, last time {}", ms(after), ms(before)),
            ));
            break;
        }
    }
    out
}

/// Whether an activity did its work, instead of being restored from a cache or skipped.
pub fn executed(activity: &Value) -> bool {
    activity["result"] != "cached" && activity["result"] != "skipped"
}

/// Take the times out of `baseline` that say nothing about `run`, because the work was
/// cached or skipped in either of them. CLX then doesn't compare it.
pub fn executed_in_both(run: &Value, mut baseline: Value) -> Value {
    let paths = snapshot::path_components(run);
    let unexecuted: HashSet<_> = activities(run)
        .filter(|a| !executed(a))
        .filter_map(|a| paths.get(&a["id"].as_u64()?))
        .collect();
    let old_paths = snapshot::path_components(&baseline);
    for a in baseline["activities"].as_array_mut().into_iter().flatten() {
        let path = a["id"].as_u64().and_then(|id| old_paths.get(&id));
        if (!executed(a) || path.is_some_and(|path| unexecuted.contains(path)))
            && let Some(a) = a.as_object_mut()
        {
            a.remove("elapsed_ms");
            a.remove("elapsed_s");
        }
    }
    baseline
}

/// Totals of what workers such as mbx and aube report, and of tasks that mise
/// restored from its own cache.
fn cache(run: &Value) -> Option<String> {
    let total = |name: &str| {
        activities(run)
            .filter_map(|a| a["metrics"][name].as_u64())
            .fold(0u64, u64::saturating_add)
    };
    let mut parts = vec![];
    let (hits, misses) = (total("hits"), total("misses"));
    if hits > 0 || misses > 0 {
        parts.push(format!("{hits} hits, {misses} misses"));
    }
    let reused = total("reused");
    if reused > 0 {
        parts.push(format!("{reused} packages reused"));
    }
    let restored = activities(run).filter(|a| a["result"] == "cached").count();
    if restored > 0 {
        parts.push(format!("{restored} restored"));
    }
    let saved = total("saved_ms");
    if saved >= 1000 {
        // Compiler time, which parallel jobs share: not the time the run got shorter by.
        parts.push(format!("{} of compiling saved", ms(saved)));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run() -> Value {
        json!({"exit_code": 0, "elapsed_ms": 30_000, "activities": [
            {"id": 2, "parent": 1, "label": "lint", "start_ms": 0, "elapsed_ms": 30_000},
            {"id": 3, "parent": 2, "label": "compile", "start_ms": 0, "elapsed_ms": 20_000,
             "metrics": {"hits": 318, "misses": 4, "saved_ms": 80_000}},
            {"id": 4, "parent": 2, "label": "verify", "start_ms": 0, "elapsed_ms": 30_000,
             "wait_ms": 20_000, "waited_on": [3]},
            {"id": 5, "parent": 1, "label": "docs", "elapsed_ms": 10, "result": "cached"},
        ]})
    }

    #[test]
    fn names_the_slow_step_the_wait_and_the_cache() {
        assert_eq!(
            lines(&run(), None),
            [
                "  slowest  lint → compile  20.00s",
                "  waited   verify  20.00s for compile",
                "  cache    318 hits, 4 misses · 1 restored · 80.00s of compiling saved",
            ]
        );
    }

    #[test]
    fn a_wait_without_a_dependency_is_for_capacity() {
        let run = json!({"elapsed_ms": 9000, "activities": [
            {"id": 2, "label": "Remote build", "elapsed_ms": 9000, "wait_ms": 7000}]});
        assert_eq!(
            lines(&run, None),
            ["  waited   Remote build  7.00s for capacity"]
        );
    }

    #[test]
    fn reports_a_step_that_got_slower_but_not_one_that_got_faster() {
        let mut old = run();
        old["activities"][1]["elapsed_ms"] = json!(5_000);
        let slower = lines(&run(), Some(&old));
        assert_eq!(
            slower.last().unwrap(),
            "  slower   lint → compile  20.00s, last time 5.00s"
        );
        assert!(
            !lines(&old, Some(&run()))
                .iter()
                .any(|l| l.contains("slower"))
        );
    }

    #[test]
    fn work_that_was_cached_in_either_run_is_not_compared() {
        for result in ["cached", "skipped"] {
            let mut old = run();
            old["activities"][1]["elapsed_ms"] = json!(10);
            old["activities"][1]["result"] = json!(result);
            assert!(
                !lines(&run(), Some(&old))
                    .iter()
                    .any(|l| l.contains("slower"))
            );
            let changes = explain::explain(&old, Some(&executed_in_both(&old, run())));
            assert_eq!(changes["changes"], json!([]));
        }
    }

    #[test]
    fn a_plain_task_has_nothing_to_explain() {
        let run = json!({"elapsed_ms": 60_000, "activities": [
            {"id": 2, "label": "build", "start_ms": 0, "elapsed_ms": 60_000}]});
        assert!(lines(&run, None).is_empty());
    }
}
