//! Install-wide progress: one model, two renderers.
//!
//! [`crate::text_install_progress`] appends snapshots for captured stderr and
//! CI; [`crate::tty_install_progress`] redraws a live region for an
//! interactive terminal. Both read the same [`State`], so they cannot disagree
//! about what is done, what is running, or how far along it is.
use std::sync::Arc;
use std::time::Duration;

use super::multi_progress_report::MultiProgressReport;
use super::progress_report::SingleReport;
use super::text_install_progress::{Action, State, TextInstallProgress};
use super::tty_install_progress::TtyInstallProgress;

/// One tool's reporter inside an install session.
pub trait ToolProgress: SingleReport {
    /// The resolved `tool@version`, known only after resolution.
    fn set_prefix(&self, prefix: String);

    /// The worker's result. Authoritative over anything the backend reported:
    /// a backend may finish its report before its postinstall work returns.
    fn complete(&self, error: Option<&str>);

    /// A handle backends can drive through [`SingleReport`].
    fn reporter(&self) -> Box<dyn SingleReport>;
}

/// The whole install: which tools exist, what each is waiting on, and how it ended.
pub trait InstallProgress: Send + Sync {
    /// Begin one tool's work. `None` for a request that was not part of this
    /// session, so the caller falls back to the standard reporter rather than
    /// panicking in the scheduler.
    fn start_tool(&self, key: &str) -> Option<Box<dyn ToolProgress>>;

    /// Resolution found work to do; release the lookup row back to the scheduler.
    fn queue_tool(&self, key: &str);

    /// A tool the scheduler is holding until these dependencies finish.
    fn set_waiting(&self, key: &str, dependencies: Vec<String>);

    /// Tools that never reached a worker (blocked by a failed dependency, or
    /// refused before scheduling) and the final summary.
    fn finish(&mut self, failures: Vec<(String, String)>);

    /// Count the time that looking up these tools took before this session.
    fn count_lookup(&self, took: Duration);

    /// The caller prints its own successful results (for example, upgrade).
    /// Captured output still keeps its complete progress record.
    fn hide_success_summary(&mut self) {}
}

/// Pick the renderer for this terminal, or `None` when the existing per-tool
/// reporters should be used unchanged (`--verbose`, `--raw`, `--quiet`).
pub fn install_progress(
    mpr: &Arc<MultiProgressReport>,
    tools: impl Iterator<Item = (String, String)>,
) -> Option<Box<dyn InstallProgress>> {
    // A tool provisioned inside a package build shares the outer display.
    // Starting and clearing a separate region would erase that batch.
    if mpr.has_active_footer() {
        return None;
    }
    progress_for(mpr, Action::Install, tools)
}

/// A separate lookup phase, used before upgrade knows which tools need work.
pub fn resolution_progress(
    tools: impl Iterator<Item = (String, String)>,
) -> Option<Box<dyn InstallProgress>> {
    progress_for(&MultiProgressReport::get(), Action::Resolve, tools)
}

/// The same session for `prune`, `uninstall` and `upgrade`'s old versions.
/// Interactive removals leave a summary naming the versions removed.
pub fn removal_progress(
    mpr: &Arc<MultiProgressReport>,
    tools: impl Iterator<Item = (String, String)>,
) -> Option<Box<dyn InstallProgress>> {
    progress_for(mpr, Action::Remove, tools)
}

fn progress_for(
    mpr: &Arc<MultiProgressReport>,
    action: Action,
    tools: impl Iterator<Item = (String, String)>,
) -> Option<Box<dyn InstallProgress>> {
    let state = State::for_action(action, tools);
    if state.is_empty() {
        return None;
    }
    if mpr.use_tty_install_output() {
        Some(Box::new(TtyInstallProgress::new(state)))
    } else if mpr.use_text_install_output() {
        Some(Box::new(TextInstallProgress::new(state)))
    } else {
        None
    }
}
