//! What a user sees of local builds: a line when each starts, how long it took
//! if that was long, and a line now and then from one that runs for long. The
//! builder's own output goes to a file, which stays if the build fails. Then
//! its last lines are shown too. With `--verbose` all of it is shown instead.
use crate::config::Settings;
use crate::file::display_path;
use jdix_core::progress::{Event, Outcome, Sink, TaskId, scoped};
use mise_util::redactions::{redact_cut_output, redact_output};
use std::collections::{HashMap, VecDeque};
use std::fs::DirBuilder;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

/// A build that takes at least this long says so when it is done.
const LONG: Duration = Duration::from_secs(5);
/// When a running build first says that it runs. Each time after that takes
/// twice as long, up to [MAX_WAIT].
const FIRST_WAIT: Duration = Duration::from_secs(10);
const MAX_WAIT: Duration = Duration::from_secs(60);
/// How many of a failed build's last lines are shown.
const TAIL: usize = 25;
/// How much of a line of output is shown while the build runs, and in the end.
const SHORT_LINE: usize = 80;
const LONG_LINE: usize = 500;
/// jdix drops the rest of a line that has more bytes.
const MAX_LINE: usize = 64 << 10;
const MISSING: &str = "… [mise did not get the rest of this line]";

/// Run `build`, which starts builders on this thread or in jdix's own workers,
/// and tell the user about them.
pub(super) fn reported<T>(build: impl FnOnce() -> T) -> T {
    let output = Arc::new(Output(Mutex::new(Builds {
        verbose: Settings::get().verbose,
        logs: crate::dirs::CACHE.join("nix-build-logs"),
        running: HashMap::new(),
    })));
    std::thread::scope(|scope| {
        let (done, wait) = mpsc::channel::<()>();
        scope.spawn({
            let output = output.clone();
            move || {
                while wait.recv_timeout(Duration::from_secs(1)) == Err(RecvTimeoutError::Timeout) {
                    // Printed under the lock, so that no build is done before its line.
                    let mut builds = output.lock();
                    builds.tick(Instant::now()).iter().for_each(Line::print);
                }
            }
        });
        // Dropped also if `build` panics, which ends the thread.
        let _done = done;
        scoped(output, build)
    })
}

struct Output(Mutex<Builds>);

impl Output {
    fn lock(&self) -> std::sync::MutexGuard<'_, Builds> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Sink for Output {
    fn event(&self, event: &Event) {
        let mut builds = self.lock();
        // A build that a signal stopped did not fail, and its log goes.
        if mise_util::wind_down::requested() && builds.is_failure(event) {
            return;
        }
        let lines = builds.event(event, Instant::now());
        lines.iter().for_each(Line::print);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Line {
    Info(String),
    Failure(String),
}

impl Line {
    fn print(&self) {
        match self {
            Self::Info(text) => {
                info!("{text}");
            }
            Self::Failure(text) => {
                error!("{text}");
            }
        }
    }
}

struct Build {
    name: String,
    started: Instant,
    /// How long after the start to say that it still runs, and how long to wait
    /// after that.
    next: (Duration, Duration),
    tail: VecDeque<String>,
    lines: usize,
    log: Option<NamedTempFile>,
}

struct Builds {
    verbose: bool,
    logs: PathBuf,
    running: HashMap<TaskId, Build>,
}

impl Builds {
    fn event(&mut self, event: &Event, now: Instant) -> Vec<Line> {
        match event {
            Event::Start {
                id, label, total, ..
            } => match label.strip_prefix("building ") {
                Some(name) if total.is_none() => {
                    let build = Build {
                        name: name.to_string(),
                        started: now,
                        next: (FIRST_WAIT, FIRST_WAIT * 2),
                        tail: VecDeque::new(),
                        lines: 0,
                        log: None,
                    };
                    self.running.insert(*id, build);
                    vec![Line::Info(format!("building {name}"))]
                }
                _ if label.starts_with("waiting for ") => vec![Line::Info(label.clone())],
                _ => vec![],
            },
            Event::Log { id, line } => {
                // Messages to Nix about the phase of the build.
                if plain(line).trim_start().starts_with("@nix {") {
                    return vec![];
                }
                let line = redacted(line);
                match self.running.get_mut(id) {
                    Some(build) if self.verbose => {
                        vec![Line::Info(format!("{}> {line}", build.name))]
                    }
                    Some(build) => {
                        build.keep(line, &self.logs);
                        vec![]
                    }
                    // About the builds, not from one.
                    None => vec![Line::Info(line)],
                }
            }
            Event::Finish { id, outcome } => match self.running.remove(id) {
                Some(build) => build.finish(*outcome, now),
                None => vec![],
            },
            _ => vec![],
        }
    }

    /// Whether `event` only says that a build failed. Forgets that build.
    fn is_failure(&mut self, event: &Event) -> bool {
        match event {
            Event::Finish {
                id,
                outcome: Outcome::Failed,
            } => {
                self.running.remove(id);
                true
            }
            // What jdix says for a build that is over. A build's own output can have it, too.
            Event::Log { id, line } => {
                line.starts_with("/nix/store/")
                    && line.ends_with(" failed to build")
                    && !self.running.contains_key(id)
            }
            _ => false,
        }
    }

    /// What to say about builds that run for long.
    fn tick(&mut self, now: Instant) -> Vec<Line> {
        let mut due: Vec<_> = self
            .running
            .values_mut()
            .filter(|build| now.duration_since(build.started) >= build.next.0)
            .collect();
        due.sort_by_key(|build| build.started);
        due.into_iter()
            .map(|build| {
                let elapsed = now.duration_since(build.started);
                let (_, wait) = build.next;
                build.next = (elapsed + wait, (wait * 2).min(MAX_WAIT));
                let last = match build.tail.iter().rev().find(|line| !line.trim().is_empty()) {
                    Some(line) => format!(": {}", cut(line.trim(), SHORT_LINE)),
                    None => String::new(),
                };
                let name = &build.name;
                Line::Info(format!(
                    "still building {name} after {}{last}",
                    time(elapsed)
                ))
            })
            .collect()
    }
}

impl Build {
    fn keep(&mut self, line: String, logs: &PathBuf) {
        self.lines += 1;
        if self.lines == 1 {
            self.log = match new_log(&self.name, logs) {
                Ok(log) => Some(log),
                Err(err) => {
                    debug!("cannot keep the log of {}: {err}", self.name);
                    None
                }
            };
        }
        if let Some(log) = &mut self.log
            && let Err(err) = writeln!(log, "{line}")
        {
            debug!("cannot write the log of {}: {err}", self.name);
            self.log = None;
        }
        if self.tail.len() == TAIL {
            self.tail.pop_front();
        }
        self.tail.push_back(line);
    }

    fn finish(self, outcome: Outcome, now: Instant) -> Vec<Line> {
        let elapsed = now.duration_since(self.started);
        let long = elapsed >= LONG;
        if outcome == Outcome::Done {
            return match long {
                true => vec![Line::Info(format!(
                    "built {} in {}",
                    self.name,
                    time(elapsed)
                ))],
                false => vec![],
            };
        }
        let mut text = format!("building {} failed", self.name);
        if long {
            text.push_str(&format!(" after {}", time(elapsed)));
        }
        let shown = self.tail.len();
        if shown > 0 {
            text.push_str(&match self.lines > shown {
                true => format!(". The last {shown} lines of its log:"),
                false => ". Its log:".to_string(),
            });
            for line in &self.tail {
                text.push_str(&format!("\n  {}", cut(line, LONG_LINE)));
            }
        }
        let is_long = |line: &String| line.chars().count() > LONG_LINE;
        let cut_off = self.lines > shown || self.tail.iter().any(is_long);
        if cut_off && let Some(log) = self.log {
            match log.keep() {
                Ok((_, path)) => {
                    text.push_str(&format!("\nThe whole log is in {}", display_path(path)));
                }
                Err(err) => debug!("cannot keep the log of {}: {err}", self.name),
            }
        }
        vec![Line::Failure(text)]
    }
}

/// A file that only the user can read, since a log can have anything in it. It
/// is deleted when dropped.
fn new_log(name: &str, logs: &PathBuf) -> std::io::Result<NamedTempFile> {
    DirBuilder::new().recursive(true).mode(0o700).create(logs)?;
    // With the random part, still a valid file name.
    let name: String = name.chars().filter(|c| *c != '/').take(200).collect();
    tempfile::Builder::new()
        .prefix(&format!("{name}-"))
        .suffix(".log")
        .tempfile_in(logs)
}

/// The [plain] text of a whole line without secrets. Do this before anything shortens it.
fn redacted(line: &str) -> String {
    let is_cut = line.len() >= MAX_LINE;
    let redact = |text: &str| match is_cut {
        true => redact_cut_output(text, 64),
        false => redact_output(text),
    };
    // First as the builder wrote it: of a secret with a carriage return in it, plain text has
    // only the end. Then again, for a secret with colors in it. Its start can also be longer
    // than what the first step drops at the end of a line that was cut.
    let mut text = redact(&plain(&redact(line)));
    if is_cut {
        text.push_str(MISSING);
    }
    text
}

/// `line` as text that cannot move the cursor. Of a line that a program wrote
/// over and over, the last state.
fn plain(line: &str) -> String {
    let line = console::strip_ansi_codes(line);
    let line = line.trim_end_matches('\r');
    let line = line.rsplit('\r').next().unwrap_or_default();
    line.chars()
        .filter(|c| *c == '\t' || !c.is_control())
        .collect()
}

fn cut(line: &str, max: usize) -> String {
    match line.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_string(),
    }
}

/// As `45s` or `3m 5s`.
fn time(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds / 60 {
        0 => format!("{seconds}s"),
        minutes => format!("{minutes}m {}s", seconds % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: TaskId = TaskId(1);

    fn builds(logs: &std::path::Path, verbose: bool) -> Builds {
        Builds {
            verbose,
            logs: logs.join("logs"),
            running: HashMap::new(),
        }
    }

    fn start(label: &str, total: Option<u64>) -> Event {
        Event::Start {
            id: ID,
            parent: None,
            label: label.into(),
            unit: jdix_core::progress::Unit::Items,
            total,
        }
    }

    fn log(line: impl Into<String>) -> Event {
        Event::Log {
            id: ID,
            line: line.into(),
        }
    }

    fn finish(outcome: Outcome) -> Event {
        Event::Finish { id: ID, outcome }
    }

    fn info(text: &str) -> Vec<Line> {
        vec![Line::Info(text.into())]
    }

    #[test]
    fn a_build_says_when_it_starts_and_that_it_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut builds = builds(dir.path(), false);
        let t = Instant::now();
        let at = |seconds| t + Duration::from_secs(seconds);
        // The walk over the whole graph is no build.
        assert_eq!(builds.event(&start("building", Some(3)), t), []);
        let started = builds.event(&start("building hello-1", None), t);
        assert_eq!(started, info("building hello-1"));
        assert_eq!(builds.tick(at(9)), []);
        assert_eq!(
            builds.tick(at(10)),
            info("still building hello-1 after 10s")
        );
        assert_eq!(
            builds.event(&log("compiling \u{1b}[31mmain\u{1b}[0m"), t),
            []
        );
        assert_eq!(builds.event(&log(" "), t), []);
        assert_eq!(
            builds.event(&log("@nix { \"action\": \"setPhase\" }"), t),
            []
        );
        assert_eq!(builds.tick(at(29)), []);
        let expected = info("still building hello-1 after 30s: compiling main");
        assert_eq!(builds.tick(at(30)), expected);
        assert_eq!(builds.tick(at(69)), []);
        assert_eq!(builds.tick(at(70)).len(), 1);
        // From here on once a minute.
        assert_eq!(builds.tick(at(130)).len(), 1);
        assert_eq!(builds.tick(at(189)), []);
        let built = builds.event(&finish(Outcome::Done), at(185));
        assert_eq!(built, info("built hello-1 in 3m 5s"));
        assert_eq!(builds.tick(at(500)), []);
        // The log of a build that worked is gone.
        assert_eq!(builds.logs.read_dir().unwrap().count(), 0);

        builds.event(&start("building quick-1", None), t);
        assert_eq!(builds.event(&finish(Outcome::Done), at(4)), []);
    }

    #[test]
    fn a_failed_build_shows_the_end_of_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut builds = builds(dir.path(), false);
        let now = Instant::now();
        let mut fail = |lines: usize| {
            builds.event(&start("building bad-1", None), now);
            for n in 0..lines {
                builds.event(&log(format!("line {n}")), now);
                builds.event(&log("@nix { \"action\": \"setPhase\" }"), now);
            }
            match &builds.event(&finish(Outcome::Failed), now)[..] {
                [Line::Failure(text)] => text.clone(),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(fail(0), "building bad-1 failed");
        assert_eq!(
            fail(2),
            "building bad-1 failed. Its log:\n  line 0\n  line 1"
        );
        let text = fail(TAIL + 1);
        assert!(
            text.contains("The last 25 lines of its log:\n  line 1\n"),
            "{text}"
        );
        assert!(text.contains("  line 25\nThe whole log is in "), "{text}");
        let logs = dir.path().join("logs");
        let kept: Vec<_> = logs.read_dir().unwrap().flatten().collect();
        assert_eq!(kept.len(), 1);
        let contents = std::fs::read_to_string(kept[0].path()).unwrap();
        assert!(contents.starts_with("line 0\nline 1\n"), "{contents}");
        assert_eq!(contents.lines().count(), TAIL + 1);
    }

    #[test]
    fn a_build_that_was_stopped_leaves_nothing_to_say() {
        let dir = tempfile::tempdir().unwrap();
        let mut builds = builds(dir.path(), false);
        let now = Instant::now();
        let start = start("building bad-1", None);
        assert!(!builds.is_failure(&start));
        builds.event(&start, now);
        assert!(!builds.is_failure(&log("line")));
        assert!(!builds.is_failure(&log("/nix/store/other-1.drv failed to build")));
        builds.event(&log("line"), now);
        assert!(!builds.is_failure(&finish(Outcome::Done)));
        assert!(builds.is_failure(&finish(Outcome::Failed)));
        assert!(builds.running.is_empty());
        assert!(builds.is_failure(&log("/nix/store/bad-1.drv failed to build")));
        // Anything else is not about a build that was stopped.
        for line in ["cannot reach the cache", "bad-1 failed to build"] {
            assert!(!builds.is_failure(&log(line)));
        }
        assert_eq!(builds.logs.read_dir().unwrap().count(), 0);
    }

    #[test]
    fn a_shortened_line_shows_no_part_of_a_secret() {
        const SECRET: &str = "registered-build-output-secret";
        {
            use mise_util::redactions::GLOBAL_REDACTOR;
            let mut redactor = GLOBAL_REDACTOR.lock().unwrap();
            *redactor = redactor.with_additional([SECRET.to_string()]);
        }
        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let shows = |text: &str| {
            for part in ["reg", "user", "hunter"] {
                assert!(!text.contains(part), "{text}");
            }
        };
        for secret in [SECRET, "https://user:hunter2hunter2@host/file"] {
            for limit in [SHORT_LINE, LONG_LINE, MAX_LINE] {
                // It starts before the limit and ends after it.
                for before in [4, 10, 20] {
                    let start_of_line = "-".repeat(limit - before);
                    let mut line = format!("{start_of_line}{secret} and more");
                    // As jdix does.
                    line.truncate(MAX_LINE);
                    let mut builds = builds(dir.path(), false);
                    builds.event(&start("building bad-1", None), now);
                    builds.event(&log(line.clone()), now);
                    let running = builds.tick(now + FIRST_WAIT);
                    let failed = builds.event(&finish(Outcome::Failed), now);
                    let [Line::Info(running)] = &running[..] else {
                        panic!("{running:?}");
                    };
                    let [Line::Failure(failed)] = &failed[..] else {
                        panic!("{failed:?}");
                    };
                    shows(running);
                    shows(failed);
                    for file in builds.logs.read_dir().into_iter().flatten().flatten() {
                        let kept = std::fs::read_to_string(file.path()).unwrap();
                        shows(&kept);
                        assert_eq!(kept.trim_end().ends_with(MISSING), limit == MAX_LINE);
                        std::fs::remove_file(file.path()).unwrap();
                    }
                    builds.verbose = true;
                    builds.event(&start("building bad-1", None), now);
                    let shown = builds.event(&log(line), now);
                    let [Line::Info(shown)] = &shown[..] else {
                        panic!("{shown:?}");
                    };
                    shows(shown);
                    assert_eq!(shown.ends_with(MISSING), limit == MAX_LINE);
                }
            }
        }
    }

    #[test]
    fn a_secret_with_control_characters_is_redacted() {
        const RETURN: &str = "carriage-head\rcarriage-tail";
        const COLORED: &str = "colorful-secret";
        {
            use mise_util::redactions::GLOBAL_REDACTOR;
            let mut redactor = GLOBAL_REDACTOR.lock().unwrap();
            *redactor = redactor.with_additional([RETURN.to_string(), COLORED.to_string()]);
        }
        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let show = |line: &str| {
            let mut builds = builds(dir.path(), true);
            builds.event(&start("building a-1", None), now);
            match &builds.event(&log(line), now)[..] {
                [Line::Info(text)] => text.strip_prefix("a-1> ").unwrap().to_string(),
                other => panic!("{other:?}"),
            }
        };
        // Each character in a color of its own.
        let colors: String = (COLORED.chars())
            .map(|c| format!("\u{1b}[38;5;208m{c}"))
            .collect();
        assert_eq!(show(&format!("a {RETURN} b")), "a [redacted] b");
        assert_eq!(show(&format!("a {RETURN} b\rlast")), "last");
        assert_eq!(show("a colorful-\u{1b}[31msecret b"), "a [redacted] b");
        assert_eq!(show(&format!("a {colors}\u{1b}[0m b")), "a [redacted] b");
        for secret in [RETURN, &colors] {
            // jdix's cut is within the secret, or up to 200 bytes after it.
            for before in 1..secret.len() + 200 {
                let mut line = "0".repeat(MAX_LINE - before) + secret + &"1".repeat(200);
                line.truncate(MAX_LINE);
                let shown = show(&line);
                let text = shown.strip_suffix(MISSING).unwrap();
                let rest = text.trim_start_matches('0').trim_end_matches('1');
                // The end that is dropped can be within this word.
                assert!("[redacted]".starts_with(rest), "{before}: {rest}");
                assert!(text.starts_with("000") || secret == RETURN, "{before}");
            }
        }
    }

    #[test]
    fn a_whole_line_of_wide_characters_needs_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut builds = builds(dir.path(), false);
        let now = Instant::now();
        builds.event(&start("building bad-1", None), now);
        builds.event(&log("字".repeat(LONG_LINE)), now);
        let failed = builds.event(&finish(Outcome::Failed), now);
        assert!(!format!("{failed:?}").contains("The whole log"));
    }

    #[test]
    fn verbose_shows_the_output_as_it_comes() {
        let dir = tempfile::tempdir().unwrap();
        let mut builds = builds(dir.path(), true);
        let now = Instant::now();
        builds.event(&start("building hello-1", None), now);
        let shown = builds.event(&log("10%\r20%\r\u{7}30%\r"), now);
        assert_eq!(shown, info("hello-1> 30%"));
        assert_eq!(
            builds.event(&log("10%\r@nix { \"action\": \"setPhase\" }"), now),
            []
        );
        let failed = builds.event(&finish(Outcome::Failed), now);
        assert_eq!(failed, [Line::Failure("building hello-1 failed".into())]);
        assert!(!builds.logs.exists());
    }
}
