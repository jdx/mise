//! What a user sees of local builds: a line when each starts, how long it took
//! if that was long, and a line now and then from one that runs for long. The
//! builder's own output goes to a file, which stays if the build fails. Then
//! its last lines are shown too. With `--verbose` all of it is shown instead.
use crate::config::Settings;
use crate::file::display_path;
use jdix_core::progress::{Event, Outcome, Sink, TaskId, scoped};
use mise_util::redactions::redact_output;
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
                    let lines = output.lock().tick(Instant::now());
                    lines.iter().for_each(Line::print);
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
        // A build that Ctrl-C stopped did not fail, and its log goes.
        if let Event::Finish {
            id,
            outcome: Outcome::Failed,
        } = event
            && crate::ui::ctrlc::is_cancelled()
        {
            builds.running.remove(id);
            return;
        }
        let lines = builds.event(event, Instant::now());
        drop(builds);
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
                if line.trim_start().starts_with("@nix {") {
                    return vec![];
                }
                let line = plain(line);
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
            && let Err(err) = writeln!(log, "{}", redact_output(&line))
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
        let cut_off = self.lines > shown || self.tail.iter().any(|line| line.len() > LONG_LINE);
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
    fn verbose_shows_the_output_as_it_comes() {
        let dir = tempfile::tempdir().unwrap();
        let mut builds = builds(dir.path(), true);
        let now = Instant::now();
        builds.event(&start("building hello-1", None), now);
        let shown = builds.event(&log("10%\r20%\r\u{7}30%\r"), now);
        assert_eq!(shown, info("hello-1> 30%"));
        assert_eq!(
            builds.event(&log("@nix { \"action\": \"setPhase\" }"), now),
            []
        );
        let failed = builds.event(&finish(Outcome::Failed), now);
        assert_eq!(failed, [Line::Failure("building hello-1 failed".into())]);
        assert!(!builds.logs.exists());
    }
}
