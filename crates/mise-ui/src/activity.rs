//! Command scopes shared with a clx host. With no host there is no
//! allocation, process-wide renderer or output from these scopes.
#[cfg(unix)]
use clx::execution::protocol::{self, Completion, Record};

tokio::task_local! { static CURRENT: String; }

pub fn current_id() -> Option<String> {
    CURRENT.try_with(Clone::clone).ok()
}

/// Restore only a validated CLX write pipe after an account switch clears
/// the environment. Never forward the controller's recording path.
#[cfg(unix)]
pub fn inherit_progress(command: &mut std::process::Command) {
    if protocol::attached()
        && let Some(fd) = protocol::descriptor()
    {
        command
            .env("CLX_PROTOCOL_VERSION", protocol::VERSION)
            .env("CLX_PROGRESS_FD", fd.to_string())
            .env(
                "CLX_PARENT_ID",
                current_id().unwrap_or_else(protocol::parent),
            );
    }
}

#[derive(Debug)]
pub struct Activity {
    id: String,
    label: String,
    #[cfg(unix)]
    result: Completion,
}

impl Activity {
    pub fn start(label: &str, total: Option<usize>) -> Option<Self> {
        Self::begin(label, total, current_id().as_deref())
    }

    /// Include health checks in a host's lifetime. The caller decides
    /// whether a completed operation was successful.
    pub async fn track<T>(
        parent: Option<&Self>,
        label: &str,
        work: impl Future<Output = T>,
        succeeded: impl FnOnce(&T) -> bool,
    ) -> T {
        let child = parent.and_then(|p| Self::begin(label, None, Some(&p.id)));
        let result = match &child {
            Some(activity) => CURRENT.scope(activity.id.clone(), work).await,
            None => work.await,
        };
        // The caller also uses this callback to account for finished
        // work. A missing or rejected child must still release its slot.
        let success = succeeded(&result);
        if let Some(child) = child {
            child.finish(success);
        }
        if let Some(parent) = parent {
            parent.advance();
        }
        result
    }

    #[cfg(not(unix))]
    pub fn begin(_: &str, _: Option<usize>, _: Option<&str>) -> Option<Self> {
        None
    }

    #[cfg(unix)]
    pub fn begin(label: &str, total: Option<usize>, parent: Option<&str>) -> Option<Self> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        if !protocol::attached() {
            return None;
        }
        let id = format!(
            "mise.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let label = mise_util::redactions::redact_output(label).to_string();
        // A rejected (e.g. oversized) label must not orphan child records.
        protocol::send(&Record::Start {
            id: id.clone(),
            parent: Some(parent.map_or_else(protocol::parent, String::from)),
            label: label.clone(),
            total: total.map(|n| n as u64),
            unit: None,
        })
        .ok()?;
        Some(Self {
            id,
            label,
            result: Completion::Cancelled,
        })
    }

    /// The redacted label this was started with, as a recording has it.
    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn message(&self, _message: String) {
        #[cfg(unix)]
        let _ = protocol::send(&Record::Message {
            id: self.id.clone(),
            message: _message,
        });
    }

    fn advance(&self) {
        #[cfg(unix)]
        let _ = protocol::send(&Record::Advance {
            id: self.id.clone(),
            by: 1,
        });
    }

    #[cfg(unix)]
    pub fn complete(mut self, result: Completion) {
        self.result = result;
    }

    pub async fn scope<T>(activity: Option<&Self>, work: impl Future<Output = T>) -> T {
        match activity {
            Some(activity) => CURRENT.scope(activity.id.clone(), work).await,
            None => work.await,
        }
    }

    pub fn finish(self, _success: bool) {
        #[cfg(unix)]
        self.complete(if _success {
            Completion::Success
        } else {
            Completion::Failure
        });
    }
}

// A cancelled future or an early return still closes its scope.
#[cfg(unix)]
impl Drop for Activity {
    fn drop(&mut self) {
        let _ = protocol::Frame::finish(&self.id, self.result).send();
    }
}

#[tokio::test]
async fn track_accounts_for_completion_without_a_child_activity() {
    let mut completed = 0;
    let result = Activity::track(None, "", async { false }, |ok| {
        completed += 1;
        *ok
    })
    .await;
    assert!(!result);
    assert_eq!(completed, 1);
}
