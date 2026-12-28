//! A count of problems that are logged at debug level instead of warned about one
//! by one, so the caller can summarize them in a single line. mise uses it while it
//! scans every tracked config for something the user did not ask about directly.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Only caller-defined categories belong here. The original diagnostics can
/// include paths, config values and multi-line errors from unrelated projects.
pub type Summary = BTreeMap<&'static str, usize>;

tokio::task_local! {
    static COUNT: Arc<Mutex<Summary>>;
}

/// Collect problems by cause for this scan, including inherited tasks.
pub async fn scope<T>(future: impl Future<Output = T>) -> (T, Summary) {
    let counts = Arc::new(Mutex::new(Summary::new()));
    let out = COUNT.scope(counts.clone(), future).await;
    let summary = std::mem::take(&mut *counts.lock().unwrap());
    (out, summary)
}

/// Count a problem in a quiet scan. Outside a scan the caller reports it.
pub fn count(cause: &'static str) -> bool {
    COUNT
        .try_with(|counts| *counts.lock().unwrap().entry(cause).or_default() += 1)
        .is_ok()
}

/// Wraps `future`, about to be spawned as a task of its own, so that it counts
/// into the scope of the task spawning it: task-locals do not pass to a spawned
/// task, so its problems would otherwise be warned about.
pub fn inherit<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let count = COUNT.try_with(Arc::clone).ok();
    async move {
        match count {
            Some(count) => COUNT.scope(count, future).await,
            None => future.await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn counts_problems_in_spawned_tasks() {
        let ((), count) = scope(async {
            assert!(count("invalid"));
            tokio::spawn(inherit(async { assert!(count("invalid")) }))
                .await
                .unwrap();
            crate::parallel::parallel(vec![1, 2], |_| async { Ok(count("unreadable")) })
                .await
                .unwrap();
        })
        .await;
        assert_eq!(count, Summary::from([("invalid", 2), ("unreadable", 2)]));
        assert!(
            !self::count("invalid"),
            "outside the scope problems are shown"
        );
    }
}
