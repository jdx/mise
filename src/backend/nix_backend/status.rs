//! What a user sees of Nix work that takes a while and says nothing itself: evaluating a flake,
//! downloading its packages and preparing them. In a terminal it is one line that is gone as
//! soon as nothing of this runs, so that a program, a question or an error gets a clean screen.
//! Elsewhere it is an ordinary line now and then. The installation of a tool has a row already,
//! which shows it instead.
//!
//! jdix reports its work to a [Sink], and mise reports its own the same way, with [phase].
use crate::config::Settings;
use crate::config::config_file::run_by_prompt_or_completion;
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::ui::progress_report::{SingleReport, StatusLine};
use crate::ui::resolve_progress;
use jdix_core::progress::{Event, Sink, Task, TaskId, Unit, current, scoped};
use std::collections::HashMap;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Shorter work shows nothing.
const DELAY: Duration = Duration::from_millis(400);
const INTERVAL: Duration = Duration::from_millis(100);
/// Without a terminal: when to say something first. Each time after that takes twice as long,
/// up to [MAX_WAIT]. A local build does the same.
const FIRST_WAIT: Duration = Duration::from_secs(10);
const MAX_WAIT: Duration = Duration::from_secs(60);
const FIRST_LINES: Lines = Lines {
    next: FIRST_WAIT,
    wait: FIRST_WAIT.saturating_mul(2),
};

/// What loading nixpkgs is called, also while jdix downloads it as the input of a flake.
const NIXPKGS: &str = "loading nixpkgs";

const OTHER_MISE: &str = "waiting for another mise process";

/// What the row of a tool says before and after the work that is shown in it.
const INSTALL: &str = "install";

/// Whether a status is on the screen, or prints lines. Lookups of several tools run at the same
/// time, and one of them is enough.
static IS_SHOWN: AtomicBool = AtomicBool::new(false);

/// Whether other programs can write to the terminal at any time.
static SHARED_TERMINAL: AtomicBool = AtomicBool::new(false);

/// Draw no status line from now on, since tasks that run at the same time write to the terminal.
pub fn share_terminal() {
    // Questions of the tasks only stop the output of a report that is there already.
    MultiProgressReport::get();
    SHARED_TERMINAL.store(true, Ordering::Relaxed);
}

/// Run `work` on the blocking pool, and show the user what it does. If this future is dropped, as
/// on Ctrl-C, the work can go on for a moment, but shows nothing any more.
pub(super) async fn spawn<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    spawn_in(own_view(), work).await
}

async fn spawn_in<T: Send + 'static>(
    view: View,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let status = Arc::new(Status::new(view));
    let _end = End(status.clone());
    tokio::task::spawn_blocking(move || status.show(work)).await
}

/// [lookup] on the blocking pool. Like [spawn], it shows nothing any more once this future is
/// dropped, for example since the lookup of another tool failed.
pub(super) async fn spawn_lookup<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    spawn_lookup_in(own_view(), work).await
}

async fn spawn_lookup_in<T: Send + 'static>(
    view: View,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    if resolve_progress::is_shown() {
        return resolve_progress::spawn_blocking(work).await;
    }
    spawn_in(view, || {
        let _all = loading_nixpkgs();
        work()
    })
    .await
}

/// Run `work` on this thread, and show the user what it does.
pub(crate) fn shown<T>(work: impl FnOnce() -> T) -> T {
    Arc::new(Status::new(own_view())).show(work)
}

/// Run `work`, which looks for a package in nixpkgs, on this thread. If it belongs to a lookup
/// that reports to the user, that goes on there. Otherwise show the user what it does.
pub(crate) fn lookup<T>(work: impl FnOnce() -> T) -> T {
    match resolve_progress::is_shown() {
        true => work(),
        // The parts can be short, with gaps between them. Together they take a while.
        false => shown(|| {
            let _all = loading_nixpkgs();
            work()
        }),
    }
}

/// Loading nixpkgs, as a [phase].
pub(super) fn loading_nixpkgs() -> Task {
    phase(NIXPKGS)
}

/// Run `wait`, which waits until another mise is done with the Nix packages. For example, one that
/// asks whether to remove them. This is shown as a [phase], or alone if no status is shown yet.
pub(super) fn waiting_for_other_mise<T>(wait: impl FnOnce() -> T) -> T {
    shown(|| {
        let _waiting = phase(OTHER_MISE);
        wait()
    })
}

/// Run `work`, which installs a tool, on this thread and show what it does in `row`.
pub(super) fn shown_in<T>(row: Arc<dyn SingleReport>, work: impl FnOnce() -> T) -> T {
    let settings = Settings::get();
    let view = View::Row {
        row,
        // Showing each change of the numbers would be a line for each package.
        lines: (settings.verbose || settings.raw).then_some(FIRST_LINES),
        message: String::new(),
        detail: String::new(),
    };
    Arc::new(Status::new(view)).show(work)
}

fn own_view() -> View {
    if run_by_prompt_or_completion() {
        return View::None;
    }
    let has_line = !SHARED_TERMINAL.load(Ordering::Relaxed)
        && MultiProgressReport::get().use_tty_install_output();
    match has_line {
        true => View::Line(None),
        false => View::Text(FIRST_LINES),
    }
}

/// A part of the work that jdix doesn't report. It lasts until it is dropped, and a part that
/// starts later is shown instead of it. End it before anything else may use the terminal.
pub(crate) fn phase(label: &str) -> Task {
    Task::start(label)
}

/// `body`, whose bytes the status counts.
pub(super) fn counted<R: Read>(body: R) -> impl Read + use<R> {
    struct Counted<R>(R, Task);
    impl<R: Read> Read for Counted<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = self.0.read(buf)?;
            self.1.advance(read as u64);
            Ok(read)
        }
    }
    Counted(body, Task::bytes("downloading", None))
}

struct Status {
    state: Mutex<State>,
    changed: Condvar,
}

/// Ends a status, also if its work panics or is no longer waited for.
struct End(Arc<Status>);

impl Drop for End {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.is_done = true;
        state.clear();
        self.0.changed.notify_all();
    }
}

impl Status {
    fn new(view: View) -> Self {
        Self {
            state: Mutex::new(State::new(view)),
            changed: Condvar::new(),
        }
    }

    fn show<T>(self: Arc<Self>, work: impl FnOnce() -> T) -> T {
        // Another status can be there already, such as the row of a tool that is built.
        if Settings::get().quiet || current().is_some() {
            return work();
        }
        std::thread::scope(|scope| {
            scope.spawn(|| self.draw());
            let _end = End(self.clone());
            scoped(self.clone(), work)
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn draw(&self) {
        let mut state = self.lock();
        while !state.is_done {
            state = if state.phases.is_empty() {
                // Nothing to do while the program runs that all this was for.
                self.changed.wait(state)
            } else {
                state.tick(Instant::now());
                let waited = self.changed.wait_timeout(state, INTERVAL);
                waited.map(|(state, _)| state).map_err(|err| {
                    let (state, _) = err.into_inner();
                    PoisonError::new(state)
                })
            }
            .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Sink for Status {
    fn event(&self, event: &Event) {
        let mut state = self.lock();
        let was_idle = state.phases.is_empty();
        state.event(event, Instant::now());
        if was_idle && !state.phases.is_empty() {
            self.changed.notify_all();
        }
    }
}

enum View {
    /// For the prompt and completions.
    None,
    /// A line of its own in the terminal, while it is needed.
    Line(Option<StatusLine>),
    /// Ordinary lines.
    Text(Lines),
    Row {
        row: Arc<dyn SingleReport>,
        /// If the row prints ordinary lines and can't repeat them itself.
        lines: Option<Lines>,
        message: String,
        detail: String,
    },
}

/// When the next ordinary line is due, and how long to wait after that.
#[derive(Clone, Copy)]
struct Lines {
    next: Duration,
    wait: Duration,
}

impl Lines {
    /// Print a line if it is due, but not into an open question. It then comes after the answer.
    fn print(&mut self, elapsed: Duration, line: impl FnOnce()) {
        if elapsed >= self.next {
            MultiProgressReport::get().with_progress_unpaused(|| {
                self.next = elapsed + self.wait;
                self.wait = (self.wait * 2).min(MAX_WAIT);
                line();
            });
        }
    }
}

struct State {
    view: View,
    /// What runs now, the latest last.
    phases: Vec<Phase>,
    /// Downloads that run now, each with the task that it is a part of.
    downloads: HashMap<TaskId, Option<TaskId>>,
    /// When the first of all phases started, and the first of those since something else ran.
    started: Option<Instant>,
    busy_since: Option<Instant>,
    /// Whether this is the one that [IS_SHOWN] is about.
    is_shown: bool,
    is_done: bool,
}

struct Phase {
    id: TaskId,
    label: String,
    done: u64,
    total: Option<u64>,
    bytes: u64,
}

impl State {
    fn new(view: View) -> Self {
        Self {
            view,
            phases: vec![],
            downloads: HashMap::new(),
            started: None,
            busy_since: None,
            is_shown: false,
            is_done: false,
        }
    }

    fn event(&mut self, event: &Event, now: Instant) {
        match event {
            Event::Start {
                id,
                parent,
                unit: Unit::Bytes,
                ..
            } => {
                self.downloads.insert(*id, *parent);
            }
            Event::Start {
                id, label, total, ..
            } => {
                self.started.get_or_insert(now);
                self.busy_since.get_or_insert(now);
                let is_nixpkgs = label == "fetching flake inputs"
                    && self.phases.iter().any(|phase| phase.label == NIXPKGS);
                self.phases.push(Phase {
                    id: *id,
                    label: if is_nixpkgs { NIXPKGS } else { label }.to_string(),
                    done: 0,
                    total: *total,
                    bytes: 0,
                });
            }
            Event::Total { id, total } => {
                if let Some(phase) = self.phases.iter_mut().find(|phase| phase.id == *id) {
                    phase.total = Some(*total);
                }
            }
            Event::Advance { id, by } if self.downloads.contains_key(id) => {
                if let Some(phase) = self.downloading(self.downloads[id]) {
                    phase.bytes += by;
                }
            }
            Event::Advance { id, by } => {
                if let Some(phase) = self.phases.iter_mut().find(|phase| phase.id == *id) {
                    phase.done += by;
                }
            }
            Event::Finish { id, .. } if self.downloads.remove(id).is_none() => {
                self.phases.retain(|phase| phase.id != *id);
                if self.phases.is_empty() {
                    self.clear();
                }
            }
            _ => {}
        }
    }

    /// The phase that a download belongs to: its parent, or the latest that can download. A build
    /// can't, and it can run next to downloads.
    fn downloading(&mut self, parent: Option<TaskId>) -> Option<&mut Phase> {
        let of_parent = |phase: &Phase| Some(phase.id) == parent && !phase.is_build();
        let at = (self.phases.iter().position(of_parent))
            .or_else(|| self.phases.iter().rposition(|phase| !phase.is_build()))?;
        self.phases.get_mut(at)
    }

    /// Nothing runs any more. This returns once the line is off the screen.
    fn clear(&mut self) {
        self.busy_since = None;
        match &mut self.view {
            View::Line(line) => *line = None,
            View::Row {
                row,
                lines,
                message,
                detail,
            } => {
                if !detail.is_empty() {
                    detail.clear();
                    row.set_detail(String::new());
                }
                // What comes next can have no message of its own. Waiting is over at once, and the
                // rest once all work is done. A line that was printed can stay.
                let is_over = !message.is_empty() && (self.is_done || message == OTHER_MISE);
                if is_over && lines.is_none() {
                    message.clear();
                    row.set_message(INSTALL.to_string());
                }
            }
            View::None | View::Text(..) => {}
        }
        if std::mem::take(&mut self.is_shown) {
            IS_SHOWN.store(false, Ordering::Relaxed);
        }
    }

    fn tick(&mut self, now: Instant) {
        // Ctrl-C leaves the work alone while mise exits, and nothing would remove the line then.
        if mise_util::wind_down::requested() {
            return self.clear();
        }
        let (Some(phase), Some(started), Some(since)) =
            (self.phases.last(), self.started, self.busy_since)
        else {
            return;
        };
        let (what, how_much) = (phase.what(), phase.how_much());
        let text = match how_much.is_empty() {
            true => what.clone(),
            false => format!("{what}: {how_much}"),
        };
        let elapsed = now.duration_since(started);
        // A build has lines of its own while nothing changes.
        let has_build = self.phases.iter().any(Phase::is_build);
        let is_shown = &mut self.is_shown;
        let mut may_show = || {
            *is_shown |= !IS_SHOWN.swap(true, Ordering::Relaxed);
            *is_shown
        };
        match &mut self.view {
            View::None => {}
            View::Line(Some(line)) => line.set(text),
            View::Line(line) => {
                if now.duration_since(since) >= DELAY && may_show() {
                    let new = MultiProgressReport::get().status_line("nix");
                    new.set(text);
                    *line = Some(new);
                }
            }
            View::Text(lines) => {
                if elapsed >= lines.next && may_show() {
                    lines.print(elapsed, || {
                        if !has_build {
                            info!("still {text}");
                        }
                    });
                }
            }
            View::Row {
                row,
                lines,
                message,
                detail,
            } => {
                if *message != what {
                    let mut show = || {
                        row.set_message(what.clone());
                        *message = what.clone();
                    };
                    match lines {
                        // As below. The next tick tries again.
                        Some(_) => MultiProgressReport::get().with_progress_unpaused(show),
                        None => show(),
                    }
                }
                match lines {
                    // The row leaves out a message that it has just shown, so say how long it is.
                    Some(lines) => lines.print(elapsed, || {
                        if !has_build {
                            row.set_message(format!("still {text} ({} s)", elapsed.as_secs()));
                        }
                    }),
                    None if *detail != how_much => {
                        row.set_detail(how_much.clone());
                        *detail = how_much;
                    }
                    None => {}
                }
            }
        }
    }
}

impl Phase {
    fn is_build(&self) -> bool {
        self.label.starts_with("building")
            || (self.label.starts_with("waiting for ") && self.label != OTHER_MISE)
    }

    /// After the last download jdix waits until everything is on the disk. That takes long if
    /// other programs write a lot.
    fn is_writing(&self) -> bool {
        self.label == "installing store paths" && self.bytes > 0 && self.total == Some(self.done)
    }

    fn what(&self) -> String {
        let has_downloads = self.bytes > 0;
        match self.label.as_str() {
            "fetching flake inputs" if has_downloads => "downloading flake inputs",
            "fetching flake inputs" => "reading flake inputs",
            NIXPKGS if has_downloads => "downloading nixpkgs",
            "looking up store paths" => "looking up packages in the Nix cache",
            "installing store paths" if self.is_writing() => "writing packages to disk",
            "installing store paths" if has_downloads => "downloading packages",
            "installing store paths" | "verifying store paths" | "checking store paths" => {
                "checking packages"
            }
            "relocating store paths" => "preparing packages",
            "building" => "building packages",
            // The flake chooses some names in these.
            label => return super::flake::visible(label),
        }
        .to_string()
    }

    /// Only what is known. jdix counts what is already here as done.
    fn how_much(&self) -> String {
        if self.is_writing() {
            return String::new();
        }
        let count = (self.total.filter(|total| *total > 1))
            .map(|total| format!("{} of {total} done", self.done.min(total)));
        let size = match self.bytes {
            0..1_000_000 => None,
            1_000_000..1_000_000_000 => Some(format!("{} MB", self.bytes / 1_000_000)),
            _ => Some(format!("{:.1} GB", self.bytes as f64 / 1e9)),
        };
        let parts: Vec<_> = count.into_iter().chain(size).collect();
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jdix_core::progress::Outcome;

    fn start(id: u64, label: &str, total: Option<u64>) -> Event {
        Event::Start {
            id: TaskId(id),
            parent: None,
            label: label.into(),
            unit: Unit::Items,
            total,
        }
    }

    fn download(id: u64) -> Event {
        Event::Start {
            id: TaskId(id),
            parent: None,
            label: "downloading".into(),
            unit: Unit::Bytes,
            total: None,
        }
    }

    fn advance(id: u64, by: u64) -> Event {
        Event::Advance { id: TaskId(id), by }
    }

    fn finish(id: u64) -> Event {
        Event::Finish {
            id: TaskId(id),
            outcome: Outcome::Done,
        }
    }

    #[derive(Debug, Default)]
    struct Row(Mutex<Vec<String>>, Condvar);

    impl SingleReport for Row {
        fn set_message(&self, message: String) {
            self.0.lock().unwrap().push(message);
            self.1.notify_all();
        }
        fn set_detail(&self, detail: String) {
            self.0.lock().unwrap().push(format!("↳ {detail}"));
        }
    }

    fn row(has_counts: bool) -> (Arc<Row>, State) {
        let row = Arc::new(Row::default());
        let view = View::Row {
            row: row.clone(),
            lines: (!has_counts).then_some(FIRST_LINES),
            message: String::new(),
            detail: String::new(),
        };
        (row, State::new(view))
    }

    /// Run the events, each followed by a tick, and return what the row got.
    fn seen(has_counts: bool, events: &[Event]) -> Vec<String> {
        let (row, mut state) = row(has_counts);
        for event in events {
            state.event(event, Instant::now());
            state.tick(Instant::now());
        }
        std::mem::take(&mut *row.0.lock().unwrap())
    }

    #[test]
    fn the_latest_phase_is_shown_with_what_is_known() {
        let events = [
            start(1, "preparing the flake shell", None),
            start(2, "installing store paths", Some(3)),
            advance(2, 1),
            download(3),
            advance(3, 999_999),
            advance(3, 1),
            finish(3),
            advance(2, 1),
            advance(2, 1),
            finish(2),
            finish(1),
        ];
        let expected = [
            "preparing the flake shell",
            "checking packages",
            "↳ 0 of 3 done",
            "↳ 1 of 3 done",
            "downloading packages",
            "↳ 1 of 3 done, 1 MB",
            "↳ 2 of 3 done, 1 MB",
            "writing packages to disk",
            "↳ ",
            // Back in the outer one, which downloaded nothing itself.
            "preparing the flake shell",
        ];
        assert_eq!(seen(true, &events), expected);
        // With --verbose each change is a line, so there is only one for each phase.
        let phases = expected.iter().filter(|line| !line.starts_with('↳'));
        assert_eq!(seen(false, &events), phases.copied().collect::<Vec<_>>());
    }

    #[test]
    fn nixpkgs_is_no_flake_input() {
        let events = [
            start(1, NIXPKGS, None),
            start(2, "fetching flake inputs", Some(1)),
            download(3),
            advance(3, 2_000_000),
            finish(2),
        ];
        let expected = [
            "loading nixpkgs",
            "downloading nixpkgs",
            "↳ 2 MB",
            "loading nixpkgs",
            "↳ ",
        ];
        assert_eq!(seen(true, &events), expected);
    }

    #[test]
    fn a_build_downloads_nothing() {
        let part_of = |parent| Event::Start {
            id: TaskId(9),
            parent,
            label: "downloading".into(),
            unit: Unit::Bytes,
            total: None,
        };
        // Whether jdix says what it belongs to, says that it is the build, or doesn't know.
        for parent in [Some(TaskId(2)), Some(TaskId(3)), None] {
            let events = [
                start(1, "preparing the package", None),
                start(2, "fetching flake inputs", None),
                start(3, "building x", None),
                part_of(parent),
                advance(9, 2_000_000),
                finish(3),
            ];
            let expected = [
                "preparing the package",
                "reading flake inputs",
                "building x",
                "downloading flake inputs",
                "↳ 2 MB",
            ];
            assert_eq!(seen(true, &events), expected, "{parent:?}");
        }
        // Of two phases, the parent gets the bytes.
        let events = [
            start(1, "fetching flake inputs", None),
            start(2, "looking up store paths", None),
            part_of(Some(TaskId(1))),
            advance(9, 2_000_000),
        ];
        let expected = [
            "reading flake inputs",
            "looking up packages in the Nix cache",
        ];
        assert_eq!(seen(true, &events), expected);
    }

    #[test]
    fn a_label_cannot_control_the_terminal() {
        let events = [start(1, "evaluating \u{1b}[2Jx\u{7}", None)];
        assert_eq!(seen(true, &events), ["evaluating x"]);
    }

    #[test]
    fn a_download_alone_shows_nothing() {
        assert!(seen(true, &[download(1), advance(1, 5_000_000), finish(1)]).is_empty());
    }

    #[test]
    fn lines_without_a_terminal_come_more_and_more_rarely() {
        let mut lines = FIRST_LINES;
        let mut printed = vec![];
        for seconds in 0..=190 {
            lines.print(Duration::from_secs(seconds), || printed.push(seconds));
        }
        assert_eq!(printed, [10, 30, 70, 130, 190]);
    }

    #[test]
    fn a_verbose_tool_repeats_a_long_phase() {
        let (row, mut state) = row(false);
        let started = Instant::now();
        state.event(&start(1, "installing store paths", Some(3)), started);
        for seconds in 0..=30 {
            state.tick(started + Duration::from_secs(seconds));
        }
        let expected = [
            "checking packages",
            "still checking packages: 0 of 3 done (10 s)",
            "still checking packages: 0 of 3 done (30 s)",
        ];
        assert_eq!(*row.0.lock().unwrap(), expected);
        // A build says it itself, and waiting for another mise is no build.
        state.event(&start(2, "building x", None), started);
        state.tick(started + Duration::from_secs(70));
        state.event(&finish(2), started);
        state.event(&start(3, OTHER_MISE, None), started);
        state.tick(started + Duration::from_secs(130));
        let expected = [
            "building x",
            "waiting for another mise process",
            "still waiting for another mise process (130 s)",
        ];
        assert_eq!(row.0.lock().unwrap()[3..], expected);
    }

    #[test]
    fn a_line_without_a_terminal_waits_until_a_question_is_answered() {
        let report = MultiProgressReport::get();
        let mut state = State::new(View::Text(FIRST_LINES));
        let started = Instant::now();
        state.event(&start(1, "reading the flake", None), started);
        let next = |state: &State| match state.view {
            View::Text(lines) => lines.next,
            _ => unreachable!(),
        };
        let question = report.pause_progress();
        state.tick(started + FIRST_WAIT * 2);
        assert_eq!(next(&state), FIRST_WAIT);
        drop(question);
        state.tick(started + FIRST_WAIT * 2);
        assert_eq!(next(&state), FIRST_WAIT * 4);
        state.clear();

        // The same for the row of a tool with --verbose. It shows only what is still going on.
        let (row, mut state) = row(false);
        let question = report.pause_progress();
        state.event(&start(1, OTHER_MISE, None), started);
        state.tick(started);
        state.event(&finish(1), started);
        state.event(&start(2, "relocating store paths", None), started);
        state.tick(started + FIRST_WAIT);
        assert!(row.0.lock().unwrap().is_empty());
        drop(question);
        state.tick(started + INTERVAL);
        assert_eq!(*row.0.lock().unwrap(), ["preparing packages"]);
    }

    #[test]
    fn work_ends_the_status_and_keeps_its_result() {
        let row = Arc::new(Row::default());
        let result = shown_in(row.clone(), || {
            let _phase = phase("reading the flake");
            let mut body = counted(&b"abc"[..]);
            let mut text = String::new();
            body.read_to_string(&mut text).unwrap();
            // The work can start another status, which would be a second line.
            shown(|| {
                let shown = row.0.lock().unwrap();
                let limit = Duration::from_secs(30);
                drop(
                    row.1
                        .wait_timeout_while(shown, limit, |shown| shown.is_empty()),
                );
            });
            text
        });
        assert_eq!(result, "abc");
        assert_eq!(*row.0.lock().unwrap(), ["reading the flake", INSTALL]);
        assert!(current().is_none());
    }

    #[test]
    fn a_row_does_not_keep_a_message_that_is_over() {
        // Waiting is over before the rest of the work goes on.
        let events = [
            start(1, OTHER_MISE, None),
            finish(1),
            start(2, "relocating store paths", None),
            finish(2),
        ];
        let expected = [OTHER_MISE, INSTALL, "preparing packages"];
        assert_eq!(seen(true, &events), expected);
        // An ordinary line can't be taken back, and another one would only be noise.
        assert_eq!(seen(false, &events), [OTHER_MISE, "preparing packages"]);

        let shown = |has_counts, events: &[Event]| {
            let (row, state) = row(has_counts);
            let status = Arc::new(Status {
                state: Mutex::new(state),
                changed: Condvar::new(),
            });
            for event in events {
                status.event(event);
                status.lock().tick(Instant::now());
            }
            drop(End(status));
            std::mem::take(&mut *row.0.lock().unwrap())
        };
        let events = [start(1, "relocating store paths", None), finish(1)];
        assert_eq!(shown(true, &events), ["preparing packages", INSTALL]);
        assert_eq!(shown(false, &events), ["preparing packages"]);
        // Nothing was shown, so the row still says what it did before.
        assert!(shown(true, &[]).is_empty());
    }

    #[test]
    fn work_that_nobody_waits_for_shows_nothing_more() {
        let row = Arc::new(Row::default());
        let status = Arc::new(Status::new(View::Row {
            row: row.clone(),
            lines: None,
            message: String::new(),
            detail: String::new(),
        }));
        drop(End(status.clone()));
        status.show(|| {
            let _phase = phase("reading the flake");
            std::thread::sleep(INTERVAL * 2);
        });
        assert!(row.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_lookup_that_nobody_waits_for_shows_nothing_more() {
        let row = Arc::new(Row::default());
        let view = View::Row {
            row: row.clone(),
            lines: None,
            message: String::new(),
            detail: String::new(),
        };
        let (go_on, wait) = std::sync::mpsc::channel();
        let (done, is_done) = tokio::sync::oneshot::channel();
        let lookup = tokio::spawn(spawn_lookup_in(view, move || {
            wait.recv().unwrap();
            let _phase = phase("reading the flake");
            std::thread::sleep(INTERVAL * 2);
            done.send(()).unwrap();
        }));
        // Shown while something waits for it.
        while row.0.lock().unwrap().is_empty() {
            tokio::time::sleep(INTERVAL).await;
        }
        lookup.abort();
        assert!(lookup.await.unwrap_err().is_cancelled());
        go_on.send(()).unwrap();
        is_done.await.unwrap();
        assert_eq!(*row.0.lock().unwrap(), [NIXPKGS, INSTALL]);
    }

    #[test]
    fn a_panic_ends_the_status() {
        let row = Arc::new(Row::default());
        let work = std::panic::AssertUnwindSafe(|| {
            shown_in(row, || {
                let _phase = phase("reading the flake");
                panic!("expected");
            })
        });
        assert!(std::panic::catch_unwind(work).is_err());
        assert!(current().is_none());
    }
}
