//! In-process CLX host. Only events travel over the pipe. Commands and
//! prompts retain the original terminal, process group and signal handlers.
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use clx::execution::{
    Run, State,
    protocol::{self, Session},
    recording::{self, Recorder},
    render, snapshot,
};
use mise_util::env;

static SCREEN: OnceLock<Mutex<render::Screen>> = OnceLock::new();

pub fn enabled() -> bool {
    SCREEN.get().is_some()
}

pub(crate) fn clear() {
    if let Some(screen) = SCREEN.get() {
        let mut screen = screen.lock().unwrap();
        if !screen.is_empty() {
            let _ = io::stderr().write_all(
                screen
                    .redraw(vec![], console::Term::stderr().size())
                    .as_bytes(),
            );
        }
    }
}

/// Serialize a task line with a repaint without pausing unrelated displays.
pub fn print(print: impl FnOnce()) {
    let _guard = enabled().then(super::multi_progress_report::lock_pause_flag);
    clear();
    print();
}

// An interleaved task may write directly to the tty at any time. No
// cursor movement is safe until the last such child has returned.
static DIRECT: AtomicUsize = AtomicUsize::new(0);
#[must_use]
pub struct DirectOutput;

pub fn direct_output() -> DirectOutput {
    let _guard = super::multi_progress_report::lock_pause_flag();
    clear();
    DIRECT.fetch_add(1, Ordering::Relaxed);
    DirectOutput
}

impl Drop for DirectOutput {
    fn drop(&mut self) {
        DIRECT.fetch_sub(1, Ordering::Relaxed);
    }
}

// A prompt, or a child that may prompt, has the terminal. Unlike with direct
// output, not even a snapshot may be printed: it would bury the question.
static SUSPENDED: AtomicUsize = AtomicUsize::new(0);
#[derive(Debug)]
#[must_use]
pub(crate) struct Suspended(());

pub(crate) fn suspend() -> Suspended {
    let _guard = super::multi_progress_report::lock_pause_flag();
    clear();
    SUSPENDED.fetch_add(1, Ordering::Relaxed);
    Suspended(())
}

impl Drop for Suspended {
    fn drop(&mut self) {
        SUSPENDED.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct Host {
    _writer: io::PipeWriter,
    exit_code: i32,
    stop: mpsc::Sender<i32>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Host {
    /// Called once during single-threaded startup.
    pub fn start(label: &'static str) -> io::Result<Self> {
        let (reader, writer) = io::pipe()?;
        // SAFETY: only the reader thread uses this end of the pipe.
        if unsafe {
            nix::libc::fcntl(
                reader.as_raw_fd(),
                nix::libc::F_SETFL,
                nix::libc::O_NONBLOCK,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        super::remote_progress::inherit(&writer)?;
        let recorder = recording::enabled()
            .then(Recorder::create)
            .transpose()
            .ok()
            .flatten();
        if let Some(r) = &recorder {
            env::set_var("CLX_RUN_ID", r.id());
        } else {
            env::remove_var("CLX_RUN_ID");
        }
        let clear_host = || {
            for key in [
                "CLX_PROGRESS_FD",
                "CLX_PARENT_ID",
                "CLX_PROTOCOL_VERSION",
                "CLX_RUN_ID",
            ] {
                env::remove_var(key);
            }
        };
        let (stop, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("clx-terminal".into())
            .spawn(move || display(label, reader, rx, recorder))
            .inspect_err(|_| clear_host())?;
        if !protocol::attach() {
            let _ = stop.send(1);
            let _ = thread.join();
            clear_host();
            return Err(io::Error::other("cannot attach progress reader"));
        }
        SCREEN.get_or_init(Default::default);
        mise_util::cmd::set_terminal_pause(|| {
            Box::new(super::multi_progress_report::MultiProgressReport::get().pause_progress())
        });
        Ok(Self {
            _writer: writer,
            exit_code: 1,
            stop,
            thread: Some(thread),
        })
    }

    pub fn finish(mut self, code: i32) {
        self.exit_code = code;
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.stop.send(self.exit_code);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        clear();
    }
}

// Workers include non-Rust programs that write CLX records themselves.
// Redact parsed fields before truncation, styling or line wrapping can hide
// part of a match. Keep the original counts and strings for protocol updates.
fn redacted(run: &Run) -> Run {
    use mise_util::redactions::redact_output;
    let mut activities = run.activities.clone();
    for a in activities.values_mut() {
        a.label = redact_output(&a.label);
        a.detail = redact_output(&a.detail);
        if let Some(count) = &mut a.count {
            count.unit = redact_output(&count.unit);
        }
    }
    Run {
        activities,
        sequence: run.sequence,
    }
}

// Read the public text of a snapshot only through this. See `redacted`.
fn redact_snapshot(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => *s = mise_util::redactions::redact_output(s),
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact_snapshot),
        serde_json::Value::Object(map) => map.values_mut().for_each(redact_snapshot),
        _ => {}
    }
}

// Say where a successful run's time went. A failed one ends with its error,
// which has to stay the last thing on the screen.
fn summarize(session: &Session, t: u32) {
    let mut run = session.snapshot(t);
    snapshot::finish(&mut run, 0);
    redact_snapshot(&mut run);
    let lines = super::run_summary::take(&run);
    if !lines.is_empty() {
        clear();
        let _ = writeln!(io::stderr(), "{}", lines.join("\n"));
    }
}

fn display(
    label: &str,
    mut reader: io::PipeReader,
    stop: mpsc::Receiver<i32>,
    mut recorder: Option<Recorder>,
) {
    let mut session = Session::new(label.into());
    let mut visible = Run::default();
    let mut bytes = [0; 8192];
    let start = Instant::now();
    let mut next = start + Duration::from_millis(180);
    let mut last = String::new();
    let mut direct_at = None;
    let ghostty = std::env::var("TERM_PROGRAM").as_deref() == Ok("ghostty")
        || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some();
    let rex = env::var_is_true("CLX_REX");
    let mut exit = None;
    let mut last_sample = Duration::ZERO;
    loop {
        let elapsed = start.elapsed();
        let t = elapsed.as_secs() as u32;
        // Drain promptly, but check for shutdown even with a busy descendant.
        let mut busy = false;
        for _ in 0..32 {
            match reader.read(&mut bytes) {
                Ok(0) | Err(_) => {
                    busy = false;
                    break;
                }
                Ok(n) => {
                    busy = true;
                    session.feed_frames(elapsed, &bytes[..n], |_| {});
                }
            }
        }
        // Drain once after receiving the exit status, including very short tasks.
        if exit.is_some() || elapsed >= last_sample {
            session.tick(elapsed);
            last_sample = elapsed + Duration::from_millis(100);
            if let Some(r) = &mut recorder
                && r.capture(&session, t, exit, mise_util::redactions::redact_output)
                    .is_err()
            {
                recorder = None;
            }
        }
        if let Some(code) = exit {
            if code == 0 {
                summarize(&session, t);
            }
            break;
        }
        if Instant::now() >= next && session.run.activities.len() > 1 {
            if visible.sequence != session.run.sequence {
                visible = redacted(&session.run);
            }
            let settings = mise_settings::last_cached();
            if settings
                .as_ref()
                .is_some_and(|s| !s.ci && !s.raw && !s.quiet && !s.verbose)
                && let Some(_guard) = super::multi_progress_report::try_render()
                && SUSPENDED.load(Ordering::Relaxed) == 0
                && let Some(screen) = SCREEN.get()
            {
                let run = &visible;
                let active = run
                    .activities
                    .values()
                    .any(|a| a.parent.is_some() && !matches!(a.state, State::Done | State::Failed));
                let direct = DIRECT.load(Ordering::Relaxed) != 0;
                let nested = run
                    .activities
                    .values()
                    .any(|a| run.depth(a) > 1 && !matches!(a.state, State::Done | State::Failed));
                if !direct || !nested {
                    direct_at = None;
                }
                if active
                    && (!direct
                        || (nested
                            && direct_at.is_none_or(|previous: Instant| {
                                previous.elapsed() >= Duration::from_secs(10)
                            })))
                {
                    let size = console::Term::stderr().size();
                    let lines = render::frame_at(
                        run,
                        t,
                        elapsed.as_millis() as usize / 100,
                        size.1.into(),
                        size.0.into(),
                        console::colors_enabled_stderr(),
                    );
                    if direct {
                        direct_at = Some(Instant::now());
                        let _ = writeln!(io::stderr(), "{}", lines.join("\n"));
                    } else {
                        let frame = screen.lock().unwrap().redraw(lines, size);
                        let _ = io::stderr().write_all(frame.as_bytes());
                    }
                } else {
                    clear();
                }
                if settings.is_some_and(|s| s.terminal_progress) {
                    let state = metadata(run, ghostty, rex, active);
                    if last != state {
                        let _ = io::stderr().write_all(state.as_bytes());
                        last = state;
                    }
                }
            }
            next = Instant::now() + Duration::from_millis(100);
        }
        let wait = if busy {
            Duration::ZERO
        } else {
            Duration::from_millis(10)
        };
        match stop.recv_timeout(wait) {
            Ok(code) => exit = Some(code),
            Err(mpsc::RecvTimeoutError::Disconnected) => exit = Some(1),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    if !last.is_empty() {
        let _ = io::stderr().write_all(metadata(&session.run, ghostty, rex, false).as_bytes());
    }
}

// Emit fixed states only. No user text belongs inside OSC.
fn metadata(run: &Run, ghostty: bool, rex: bool, active: bool) -> String {
    let mut text = String::new();
    if ghostty {
        let (state, percent) = if !active {
            (0, 0)
        } else if matches!(run.focus().state, State::Blocked { .. }) {
            (4, 0)
        } else {
            run.percent().map_or((3, 0), |percent| (1, percent))
        };
        text.push_str(&format!("\x1b]9;4;{state};{percent}\x1b\\"));
    }
    if rex {
        if active {
            text.push_str(&render::rex(run));
        } else {
            text.push_str("\x1b]7501;state=done:app=clx\x1b\\");
        }
    }
    text
}

#[test]
fn install_warning_clears_live_frame() {
    use crate::progress_report::{ProgressReport, SingleReport};
    // Isolate the process-wide screen and check the actual stderr byte order.
    const CHILD: &str = "MISE_TEST_INSTALL_WARNING_CHILD";
    if std::env::var_os(CHILD).is_some() {
        mise_settings::set_loader(mise_settings::load_defaults);
        clx::progress::set_output(clx::progress::ProgressOutput::Text);
        let report = ProgressReport::new("example".into());
        let screen = SCREEN.get_or_init(Default::default);
        screen
            .lock()
            .unwrap()
            .redraw(vec!["installing".into()], (24, 80));
        report.println("install warning".into());
        assert!(screen.lock().unwrap().is_empty());
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "terminal_host::install_warning_clears_live_frame",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let (before, _) = stderr
        .split_once("install warning")
        .expect("missing warning");
    assert!(before.contains("\x1b[2K"), "{stderr}");
}
