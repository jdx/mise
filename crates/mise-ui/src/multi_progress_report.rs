use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError};

use clx::progress::{self, ProgressJobBuilder, ProgressOutput};

use crate::progress_report::{
    ProgressReport, QuietReport, SingleReport, StatusLine, VerboseReport,
};
use mise_settings::Settings;
use mise_util::deprecation::VERSION_PLAIN;
use mise_util::env;

#[derive(Debug)]
pub struct MultiProgressReport {
    quiet: bool,
    use_progress_ui: bool,
    pause_state: Mutex<ProgressPauseState>,
    total_count: Mutex<usize>,
    completed_count: Mutex<usize>,
    /// Header job for updating progress display
    header_job: Mutex<Option<Arc<progress::ProgressJob>>>,
}

/// Only the outer batch owns the shared counter. A cask may install its
/// formula dependencies through a nested Brew batch.
#[must_use]
#[derive(Default)]
pub struct InstallBatch<'a> {
    owner: Option<&'a MultiProgressReport>,
}

impl InstallBatch<'_> {
    pub fn advance(&self, n: usize) {
        if let Some(report) = self.owner {
            report.footer_inc(n);
        }
    }

    pub fn finish(mut self, success: bool) {
        if let Some(report) = self.owner.take() {
            report.footer_finish(success);
        }
    }
}

impl Drop for InstallBatch<'_> {
    fn drop(&mut self) {
        if let Some(report) = self.owner {
            report.footer_finish(false);
        }
    }
}

#[derive(Debug, Default)]
struct ProgressPauseState {
    count: usize,
    resume_on_zero: bool,
    /// Output that arrived while something else owned the terminal, printed in
    /// order once the last suspension is released.
    deferred: DeferredOutput,
}

/// Lines a parallel install printed while a prompt was open.
///
/// clx's `ProgressJob::println` does not honor a pause: it clears what it
/// believes is the progress frame (the prompt, at that moment), writes the
/// line, resumes rendering and redraws the frame. One `Compiling ...` line from
/// a cargo build was enough to erase an open confirmation and let progress
/// redraw over it for the rest of the prompt.
#[derive(Default)]
struct DeferredOutput(Vec<Box<dyn FnOnce() + Send>>);

impl std::fmt::Debug for DeferredOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DeferredOutput")
            .field(&self.0.len())
            .finish()
    }
}

impl ProgressPauseState {
    fn acquire(&mut self, renderer_is_paused: bool) -> bool {
        let should_pause = self.count == 0 && !renderer_is_paused;
        if self.count == 0 {
            self.resume_on_zero = should_pause;
        }
        self.count += 1;
        should_pause
    }

    fn release(&mut self) -> bool {
        debug_assert!(self.count > 0, "unbalanced progress suspension");
        self.count = self.count.saturating_sub(1);
        if self.count == 0 {
            std::mem::take(&mut self.resume_on_zero)
        } else {
            false
        }
    }
}

/// Keeps the global progress renderer suspended until every overlapping
/// suspension has been released.
#[derive(Debug)]
pub struct ProgressPauseGuard {
    report: Arc<MultiProgressReport>,
}

impl Drop for ProgressPauseGuard {
    fn drop(&mut self) {
        self.report.resume_progress();
    }
}

static INSTANCE: Mutex<Option<Arc<MultiProgressReport>>> = Mutex::new(None);

/// Serializes every change to clx's pause flag, which is a single boolean: a
/// writer that pauses and resumes around its own line must not interleave with
/// a suspension being taken.
///
/// Nothing may log or take another lock of ours while holding it, because the
/// logger takes it for every line.
static PAUSE_FLAG: Mutex<()> = Mutex::new(());

pub(crate) fn lock_pause_flag() -> MutexGuard<'static, ()> {
    PAUSE_FLAG.lock().unwrap_or_else(PoisonError::into_inner)
}

// Never block the progress reader while a writer is holding this lock.
#[cfg(unix)]
pub(crate) fn try_render() -> Option<MutexGuard<'static, ()>> {
    let guard = PAUSE_FLAG.try_lock().ok()?;
    (!progress::is_paused()).then_some(guard)
}

/// clx's pause flag is process-wide, so tests that change it take turns.
#[cfg(test)]
pub(crate) static PAUSE_TESTS: Mutex<()> = Mutex::new(());

/// Write to the terminal with the progress frame cleared, then put it back.
///
/// If progress is already paused, a prompt or an elevated child owns the
/// terminal, so `print` runs and progress stays paused for its owner to resume.
pub fn print_above_progress(print: impl FnOnce()) {
    let _flag = lock_pause_flag();
    if progress::is_paused() {
        print();
        return;
    }
    #[cfg(unix)]
    crate::terminal_host::clear();
    progress::pause();
    print();
    progress::resume();
}

/// The terminal, lent to a prompt or to a child with inherited streams.
/// Nothing draws progress on it until this is dropped.
#[derive(Debug)]
#[must_use]
pub struct TerminalLoan {
    _report: Option<ProgressPauseGuard>,
    #[cfg(unix)]
    _host: crate::terminal_host::Suspended,
}

/// Stop drawing progress until the returned loan is dropped.
///
/// The shared display also draws before the first report exists, when a pause
/// through [`MultiProgressReport::try_get`] alone would leave it running over a
/// prompt. This needs no settings, so it also works while they load.
pub fn lend_terminal() -> TerminalLoan {
    TerminalLoan {
        _report: MultiProgressReport::try_get().map(|report| report.pause_progress()),
        #[cfg(unix)]
        _host: crate::terminal_host::suspend(),
    }
}

/// Print through [`MultiProgressReport::print_unless_paused`] when a report
/// exists, and immediately otherwise.
pub(crate) fn print_unless_paused(print: impl FnOnce() + Send + 'static) {
    match MultiProgressReport::try_get() {
        Some(report) => report.print_unless_paused(print),
        None => print(),
    }
}

/// Reporter writes bypass the logger. Clear the host frame at write time,
/// including when a prompt deferred this line. Redact before taking the
/// renderer lock so formatting never needs to reacquire it.
pub(crate) fn print_report_line(job: Option<&progress::ProgressJob>, message: &str) {
    let line = mise_util::redactions::redact_output(message);
    let print = || match job {
        Some(job) => job.println(&line),
        None => safe_eprintln!("{line}"),
    };
    #[cfg(unix)]
    crate::terminal_host::print(print);
    #[cfg(not(unix))]
    print();
}

pub(crate) fn println_unless_paused(message: String) {
    print_unless_paused(move || print_report_line(None, &message));
}

impl MultiProgressReport {
    pub fn try_get() -> Option<Arc<Self>> {
        INSTANCE.lock().unwrap().as_ref().cloned()
    }

    pub fn get() -> Arc<Self> {
        let mut guard = INSTANCE.lock().unwrap();
        if let Some(existing) = guard.as_ref() {
            return existing.clone();
        }
        let mpr = Arc::new(Self::new());
        *guard = Some(mpr.clone());
        mpr
    }

    fn new() -> Self {
        let settings = Settings::get();
        let has_stderr = console::user_attended_stderr();
        let force_progress = *env::MISE_FORCE_PROGRESS;
        // A terminal that records frames instead of redrawing them gets the
        // same append-only output as CI, for the same reason.
        let ci = settings.ci || *env::AI_AGENT;

        progress_trace!(
            "MultiProgressReport::new: raw={}, quiet={}, verbose={}, has_stderr={}, force_progress={}, ci={}",
            settings.raw,
            settings.quiet,
            settings.verbose,
            has_stderr,
            force_progress,
            ci,
        );

        // Configure clx output mode based on settings
        // MISE_FORCE_PROGRESS=1 forces progress UI even in non-TTY (for debugging)
        // Prefer text output in known CI environments even when stderr looks interactive:
        // CI systems often allocate a PTY for colors, then strip cursor controls into
        // thousands of spinner-frame log rows.
        #[cfg(unix)]
        let attached = progress::pipe::attached();
        #[cfg(not(unix))]
        let attached = false;
        let use_progress_ui = !settings.raw
            && !settings.quiet
            && !settings.verbose
            && (attached || force_progress || (has_stderr && !ci));
        if !use_progress_ui {
            progress::set_output(ProgressOutput::Text);
        }

        // Configure OSC progress based on settings
        if !settings.terminal_progress {
            // Disable OSC progress if terminal_progress is disabled
            // clx configuration is write-once. MultiProgressReport may be
            // reconstructed, so ensure the initializer is called only once
            // without using a caught panic as control flow.
            static DISABLE_OSC_PROGRESS: Once = Once::new();
            DISABLE_OSC_PROGRESS.call_once(|| {
                clx::osc::configure(false);
            });
        }

        MultiProgressReport {
            quiet: settings.quiet,
            use_progress_ui,
            pause_state: Mutex::new(ProgressPauseState::default()),
            total_count: Mutex::new(0),
            completed_count: Mutex::new(0),
            header_job: Mutex::new(None),
        }
    }

    /// Suspend the animated progress display while another component owns the
    /// terminal, such as an interactive confirmation prompt.
    ///
    /// Suspensions are reference-counted because tool installs run in
    /// parallel. The renderer resumes only after the final guard is dropped.
    pub fn pause_progress(self: &Arc<Self>) -> ProgressPauseGuard {
        let mut state = self.pause_state.lock().unwrap();
        {
            // Without an animated display there is no flag to change, so don't
            // wait on a log line that is still being written.
            let _flag = self.use_progress_ui.then(lock_pause_flag);
            let renderer_is_paused = !self.use_progress_ui || progress::is_paused();
            if state.acquire(renderer_is_paused) {
                #[cfg(unix)]
                crate::terminal_host::clear();
                progress::pause();
            }
        }
        ProgressPauseGuard {
            report: self.clone(),
        }
    }

    /// Depth of overlapping progress suspensions.
    ///
    /// For tests that need to observe that a caller holds its guard for a whole
    /// scope — such as an elevated child's lifetime in `system::sudo` —
    /// rather than only that it constructed one.
    #[doc(hidden)]
    pub fn progress_suspension_depth(&self) -> usize {
        self.pause_state.lock().unwrap().count
    }

    /// Serialize append-only snapshots with prompt ownership. Holding this lock
    /// through the write prevents a prompt from starting between the check and
    /// the heartbeat's output.
    pub fn with_progress_unpaused(&self, render: impl FnOnce()) {
        let state = self.pause_state.lock().unwrap();
        if state.count == 0 {
            render();
        }
    }

    /// Print a line of output now, or after the terminal is handed back.
    ///
    /// While a prompt (or an elevated child) holds a suspension, `print` is
    /// queued and runs once the last suspension is released, so build output
    /// from parallel installs never lands inside an open prompt. The lock is
    /// held while printing so a prompt cannot start between the check and the
    /// write, and queued lines stay ahead of anything printed after them.
    pub(crate) fn print_unless_paused(&self, print: impl FnOnce() + Send + 'static) {
        let mut state = self.pause_state.lock().unwrap();
        if state.count == 0 {
            print();
        } else {
            state.deferred.0.push(Box::new(print));
        }
    }

    fn resume_progress(&self) {
        let mut state = self.pause_state.lock().unwrap();
        if state.release() {
            let _flag = lock_pause_flag();
            progress::resume();
        }
        if state.count == 0 {
            for print in std::mem::take(&mut state.deferred.0) {
                print();
            }
        }
    }

    pub(crate) fn use_text_install_output(&self) -> bool {
        let settings = Settings::get();
        !self.quiet && !self.use_progress_ui && !settings.verbose && !settings.raw
    }

    /// The live install region replaces the per-tool clx rows and the old
    /// header whenever the animated display is on at all.
    pub fn use_tty_install_output(&self) -> bool {
        self.use_progress_ui
    }

    /// Keep fast cache hits silent. A slow lookup gets a transient spinner
    /// or a single log line. Hide only this job, even on cancellation.
    pub async fn during_lookup<T>(
        prefix: &str,
        message: String,
        dry_run: bool,
        lookup: impl Future<Output = T>,
    ) -> T {
        if dry_run {
            return lookup.await;
        }
        tokio::pin!(lookup);
        tokio::select! {
            biased;
            result = &mut lookup => return result,
            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
        }
        struct Row(Box<dyn SingleReport>);
        impl Drop for Row {
            fn drop(&mut self) {
                // Clear the frame synchronously so the next line of
                // subprocess output cannot be erased by a late redraw.
                print_above_progress(|| self.0.abandon());
            }
        }
        let row = Row(Self::get().add(prefix));
        row.0.set_message(message);
        lookup.await
    }

    pub fn add_ordered_transfer(&self, prefix: &str) -> Box<dyn SingleReport> {
        #[cfg(unix)]
        if self.use_progress_ui
            && !self.quiet
            && let Some(report) = crate::ordered_transfer::OrderedTransfer::new(prefix)
        {
            return Box::new(report);
        }
        self.add(prefix)
    }

    pub fn add(&self, prefix: &str) -> Box<dyn SingleReport> {
        self.add_with_options(prefix, false)
    }

    /// A line for work that shows nothing else. Only for the animated display, see
    /// [`Self::use_tty_install_output`].
    pub fn status_line(&self, prefix: &str) -> StatusLine {
        StatusLine::new(prefix)
    }

    /// Create a progress report before backends are loaded, when normal prefix sizing is unavailable.
    pub fn add_pre_backend(&self, prefix: &str) -> Box<dyn SingleReport> {
        if self.quiet {
            Box::new(QuietReport::new())
        } else if self.use_progress_ui {
            Box::new(ProgressReport::new_with_pad(prefix.to_string(), 15))
        } else {
            Box::new(VerboseReport::new_with_pad(prefix.to_string(), 15))
        }
    }

    pub fn add_with_options(&self, prefix: &str, dry_run: bool) -> Box<dyn SingleReport> {
        if self.quiet {
            progress_trace!(
                "add_with_options[{}]: creating QuietReport (quiet=true)",
                prefix
            );
            Box::new(QuietReport::new())
        } else if self.use_progress_ui && !dry_run {
            progress_trace!(
                "add_with_options[{}]: creating ProgressReport with clx",
                prefix
            );
            Box::new(ProgressReport::new(prefix.into()))
        } else {
            progress_trace!(
                "add_with_options[{}]: creating VerboseReport (use_progress_ui={}, dry_run={})",
                prefix,
                self.use_progress_ui,
                dry_run
            );
            Box::new(VerboseReport::new(prefix.to_string()))
        }
    }

    pub(crate) fn has_active_footer(&self) -> bool {
        *self.total_count.lock().unwrap() != 0
    }

    pub fn init_footer(&self, manager: Option<&str>, total_count: usize) -> InstallBatch<'_> {
        // Even a single cask without a visible header owns the display
        // until its dependencies and its own install have finished.
        let mut total = self.total_count.lock().unwrap();
        if *total != 0 || total_count == 0 {
            return InstallBatch::default();
        }
        *total = total_count;
        drop(total);
        progress_trace!("init_footer: total_count={}", total_count);

        // Create header job showing overall progress (only in progress UI mode)
        // Left-aligned, colored header with "mise VERSION by @jdx" and cur/total count
        if total_count > 1 && self.use_progress_ui {
            use crate::style;

            // Build colored header text parts
            let mise_text = format!("{}", style::emagenta("mise").bold());
            let version_text = format!("{}", style::edim(&*VERSION_PLAIN));
            let by_text = format!("{}", style::edim("by @jdx"));

            // Template showing: "mise VERSION by @jdx                  [cur/total]"
            let header_body = if manager.is_some() {
                "{{ mise }} {{ manager | flex_fill }} {{ progress_bar(width=20) }} {{ progress }}"
            } else {
                "{{ mise }} {{ version }} {{ by | flex_fill }} {{ progress }}"
            };

            let builder = ProgressJobBuilder::new();
            #[cfg(unix)]
            let builder = builder.activity(manager.unwrap_or("Tools"));
            let job = builder
                .body(header_body)
                .prop("mise", &mise_text)
                .prop("manager", manager.unwrap_or_default())
                .prop("version", &version_text)
                .prop("by", &by_text)
                .prop("progress", &format!("[0/{}]", total_count))
                .progress_total(total_count)
                .progress_current(0)
                .start();
            *self.header_job.lock().unwrap() = Some(job);
        }
        InstallBatch { owner: Some(self) }
    }

    fn footer_inc(&self, n: usize) {
        if n == 0 {
            return;
        }
        let completed = {
            let mut c = self.completed_count.lock().unwrap();
            *c += n;
            *c
        };
        let total = *self.total_count.lock().unwrap();
        progress_trace!("footer_inc: completed={}, total={}", completed, total);

        // Update header job progress display
        if let Some(job) = self.header_job.lock().unwrap().as_ref() {
            job.prop("progress", &format!("[{}/{}]", completed, total));
            job.progress_current(completed);
        }
    }

    fn footer_finish(&self, success: bool) {
        let total = *self.total_count.lock().unwrap();
        let completed = *self.completed_count.lock().unwrap();

        progress_trace!("footer_finish: completed={}, total={}", completed, total);

        if let Some(job) = self.header_job.lock().unwrap().take() {
            job.set_status(if success {
                progress::ProgressStatus::Done
            } else {
                progress::ProgressStatus::Failed
            });
        }
        self.finish_progress();
    }

    /// Render the final progress state, then clear clx's registered jobs so
    /// later regular terminal output cannot be erased by process shutdown.
    pub fn finish_progress(&self) {
        progress::stop();
        self.reset_jobs();
    }

    pub fn stop(&self) -> jdx_err::Result<()> {
        progress::stop_clear();
        self.reset_jobs();
        Ok(())
    }

    /// Reset clx's global job list and our session counters. Neither
    /// `progress::stop()` nor `progress::stop_clear()` drops the completed
    /// jobs on its own, so without this a later `mpr.add(...)` would
    /// re-render the previously-completed jobs and `init_footer` would
    /// silently no-op because `header_job` is still `Some`.
    fn reset_jobs(&self) {
        *self.header_job.lock().unwrap() = None;
        progress::clear_jobs();
        *self.completed_count.lock().unwrap() = 0;
        *self.total_count.lock().unwrap() = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_tool_error_releases_the_footer_for_the_next_install() {
        let report = MultiProgressReport::new();
        {
            let tools = report.init_footer(None, 1);
            tools.advance(1);
            // Return without finish(), as on a failed pre-install hook.
        }
        let packages = report.init_footer(Some("brew"), 3);
        packages.advance(1);
        assert_eq!(*report.total_count.lock().unwrap(), 3);
        assert_eq!(*report.completed_count.lock().unwrap(), 1);
    }

    #[test]
    fn nested_formula_batches_leave_cask_counts_alone() {
        let report = Arc::new(MultiProgressReport::new());
        for count in [1, 2] {
            let casks = report.init_footer(Some("cask"), count);
            // A Brew source build can install Ruby through the toolset.
            let tools = std::iter::once(("ruby".to_string(), "ruby".to_string()));
            assert!(crate::install_progress::install_progress(&report, tools).is_none());
            let ruby = report.init_footer(None, 1);
            ruby.advance(1);
            ruby.finish(true);
            let deps = report.init_footer(Some("brew"), 2);
            deps.advance(1);
            deps.advance(1);
            deps.finish(true);
            assert_eq!(*report.total_count.lock().unwrap(), count);
            assert_eq!(*report.completed_count.lock().unwrap(), 0);
            for _ in 0..count {
                casks.advance(1);
            }
            assert_eq!(*report.completed_count.lock().unwrap(), count);
            casks.finish(true);
            assert_eq!(*report.total_count.lock().unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn lookup_keeps_the_original_result_after_the_spinner_starts() {
        let result =
            MultiProgressReport::during_lookup("brew", "checking packages".into(), false, async {
                tokio::time::sleep(std::time::Duration::from_millis(550)).await;
                Err::<(), _>("lookup failed")
            })
            .await;
        assert_eq!(result, Err("lookup failed"));
    }

    #[tokio::test]
    async fn test_multi_progress_report() {
        let mpr = MultiProgressReport::get();
        let pr = mpr.add("PREFIX");
        pr.finish_with_message("test".into());
        pr.println("".into());
        pr.set_message("test".into());
    }

    #[test]
    fn print_above_progress_leaves_an_existing_pause_in_place() {
        let _serial = PAUSE_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        print_above_progress(|| assert!(progress::is_paused()));
        assert!(!progress::is_paused());

        progress::pause();
        print_above_progress(|| assert!(progress::is_paused()));
        let still_paused = progress::is_paused();
        progress::resume();
        assert!(still_paused, "a log line resumed someone else's pause");
    }

    #[test]
    fn progress_pause_state_is_reference_counted() {
        let mut state = ProgressPauseState::default();
        assert!(state.acquire(false));
        assert!(!state.acquire(true));
        assert!(!state.release());
        assert!(state.release());
    }

    #[test]
    fn output_is_held_until_every_pause_is_released() {
        let report = Arc::new(MultiProgressReport {
            quiet: false,
            use_progress_ui: false,
            pause_state: Mutex::new(ProgressPauseState::default()),
            total_count: Mutex::new(0),
            completed_count: Mutex::new(0),
            header_job: Mutex::new(None),
        });
        let printed = Arc::new(Mutex::new(Vec::new()));
        let print = |line: &'static str| {
            let printed = printed.clone();
            move || printed.lock().unwrap().push(line)
        };

        report.print_unless_paused(print("before"));
        assert_eq!(*printed.lock().unwrap(), ["before"]);

        let outer = report.pause_progress();
        let inner = report.pause_progress();
        report.print_unless_paused(print("during 1"));
        report.print_unless_paused(print("during 2"));
        drop(inner);
        assert_eq!(*printed.lock().unwrap(), ["before"]);
        drop(outer);
        assert_eq!(*printed.lock().unwrap(), ["before", "during 1", "during 2"]);

        report.print_unless_paused(print("after"));
        assert_eq!(
            *printed.lock().unwrap(),
            ["before", "during 1", "during 2", "after"]
        );
    }

    #[test]
    fn progress_pause_state_preserves_an_existing_pause() {
        let mut state = ProgressPauseState::default();
        assert!(!state.acquire(true));
        assert!(!state.release());
    }
}
