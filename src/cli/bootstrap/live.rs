//! A pull service can run as root. Never publish a command, path, event
//! label, free-form message, environment variable or log line to readers.
use crate::system::pull::{self, Paths};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    #[default]
    Fetch,
    Verify,
    Apply,
    Brew,
    Services,
    Hooks,
    Health,
    Tasks,
}

impl Phase {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Fetch => "fetching repository",
            Self::Verify => "verifying commit",
            Self::Apply => "applying bootstrap",
            Self::Brew => "installing Brew packages",
            Self::Services => "applying services",
            Self::Hooks => "running hooks",
            Self::Health => "checking health",
            Self::Tasks => "running tasks",
        }
    }
}

/// Only typed, bounded values also accepted from a remote status response.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Progress {
    pub updated_at: u64,
    pub elapsed_s: u64,
    pub phase: Phase,
    pub active: usize,
    pub completed: usize,
    pub failed: usize,
    pub waiting: usize,
    pub stalled: usize,
    pub retries: u64,
    pub requires_human: bool,
    pub bytes: u64,
    pub total_bytes: u64,
}

impl Progress {
    pub(crate) fn describe(&self) -> String {
        let mut text = format!("{} · {}s", self.phase.name(), self.elapsed_s);
        if self.requires_human {
            text.push_str(" · input required");
        }
        for (n, word) in [
            (self.failed, "failed"),
            (self.stalled, "stalled"),
            (self.waiting, "waiting"),
            (self.retries as usize, "retries"),
        ] {
            if n > 0 {
                text.push_str(&format!(" · {n} {word}"));
            }
        }
        text.push_str(&format!(
            " · {} done, {} active",
            self.completed, self.active
        ));
        if self.total_bytes > 0 {
            text.push_str(&format!(" · {}/{} bytes", self.bytes, self.total_bytes));
        }
        text
    }

    pub(crate) fn read(paths: &Paths) -> Option<Self> {
        let path = paths.dir.join("progress.json");
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > 4096 {
            return None;
        }
        let progress: Self = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        // A killed service may not have run its cleanup. Decide freshness
        // on this host so clock skew never revives a remote run.
        (pull::now_secs().checked_sub(progress.updated_at)? <= 10).then_some(progress)
    }
}

#[cfg(unix)]
pub(super) use observe::Observer;

#[cfg(unix)]
mod observe {
    use super::*;
    use clx::execution::{
        Run, State,
        protocol::{self, Record, Session},
    };
    use nix::libc;
    use std::{
        collections::HashMap,
        io::{self, Read},
        os::{fd::AsRawFd, unix::process::CommandExt},
        process::Command,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    /// Track byte motion separately from messages and repeated samples.
    #[derive(Default)]
    struct Meter {
        transfers: HashMap<u32, (u64, u64, u64)>,
        retries: u64,
    }

    impl Meter {
        fn sample(&mut self, run: &Run, phase: Phase, elapsed_s: u64) -> Progress {
            let mut p = Progress {
                updated_at: pull::now_secs(),
                elapsed_s,
                phase,
                retries: self.retries,
                ..Default::default()
            };
            let mut current = None;
            for a in run.activities.values().filter(|a| a.parent.is_some()) {
                match a.state {
                    State::Done => {
                        p.completed += 1;
                        continue;
                    }
                    State::Failed => {
                        p.failed += 1;
                        continue;
                    }
                    State::Waiting { .. } => p.waiting += 1,
                    State::Blocked { .. } => p.requires_human = true,
                    State::Running => {}
                }
                p.active += 1;
                let mut stalled = false;
                if a.state == State::Running
                    && let Some(c) = &a.count
                    && c.unit == "bytes"
                    && c.total > c.done
                {
                    let last = self
                        .transfers
                        .entry(a.id)
                        .or_insert((c.done, c.total, elapsed_s));
                    if (last.0, last.1) != (c.done, c.total) {
                        *last = (c.done, c.total, elapsed_s);
                    }
                    stalled = elapsed_s.saturating_sub(last.2) >= 15;
                    p.stalled += usize::from(stalled);
                    p.bytes = p.bytes.saturating_add(c.done);
                    p.total_bytes = p.total_bytes.saturating_add(c.total);
                } else {
                    self.transfers.remove(&a.id);
                }
                let rank = (stalled, a.state == State::Running, a.changed_at, a.id);
                if current.is_none_or(|prev| rank > prev) {
                    current = Some(rank);
                    p.phase = match a.label.as_str() {
                        "User services" | "System services" => Phase::Services,
                        "Health check" => Phase::Health,
                        s if s.starts_with("brew:") => Phase::Brew,
                        s if s.ends_with(" hooks") => Phase::Hooks,
                        _ => Phase::Tasks,
                    };
                }
            }
            p
        }
    }

    pub(crate) struct Observer {
        writer: io::PipeWriter,
        phase: mpsc::Sender<Option<Phase>>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl Observer {
        pub(crate) fn start(paths: &Paths) -> io::Result<Self> {
            let (mut reader, writer) = io::pipe()?;
            let fd = reader.as_raw_fd();
            // SAFETY: only this reader uses the read end. The write end is
            // a separate open file description and stays blocking.
            if writer.as_raw_fd() < 3
                || unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0
            {
                return Err(io::Error::other("no progress pipe"));
            }
            let path = paths.dir.join("progress.json");
            let (phase, rx) = mpsc::channel();
            let worker = thread::Builder::new().name("pull-progress".into()).spawn(move || {
                let mut session = Session::new("bootstrap".into());
                let mut meter = Meter::default();
                let start = Instant::now();
                let mut phase = Phase::Fetch;
                let mut next = start;
                let mut buf = [0; 8192];
                loop {
                    let t = start.elapsed().as_secs();
                    // Bound each pass so even a noisy descendant cannot keep
                    // the run alive after the direct child exits.
                    let mut busy = false;
                    for _ in 0..32 {
                        match reader.read(&mut buf) {
                            Ok(0) | Err(_) => { busy = false; break; }
                            Ok(n) => {
                                busy = true;
                                session.feed(t as u32, &buf[..n], |r| {
                                    if matches!(r, Record::Message {message, ..} if message == "retrying") {
                                        meter.retries += 1;
                                    }
                                });
                            }
                        }
                    }
                    if Instant::now() >= next {
                        let progress = meter.sample(&session.run, phase, t);
                        if let Ok(bytes) = serde_json::to_vec(&progress) {
                            let _ = pull::write_file(&path, bytes, 0o644);
                        }
                        next = Instant::now() + Duration::from_secs(1);
                    }
                    match rx.recv_timeout(if busy { Duration::ZERO } else { Duration::from_millis(10) }) {
                        Ok(Some(p)) => { phase = p; next = Instant::now(); }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        _ => break,
                    }
                }
                let _ = std::fs::remove_file(path);
            })?;
            Ok(Self {
                writer,
                phase,
                worker: Some(worker),
            })
        }

        pub(crate) fn set(&self, phase: Phase) {
            let _ = self.phase.send(Some(phase));
        }

        pub(crate) fn attach(&self, command: &mut Command) {
            let fd = self.writer.as_raw_fd();
            command
                .env("CLX_PROGRESS_FD", fd.to_string())
                .env("CLX_PROTOCOL_VERSION", protocol::VERSION)
                .env("CLX_PARENT_ID", protocol::ROOT)
                .env("MISE_CLX", "off")
                .env_remove("MISE_CLX_EVENTS");
            // SAFETY: the observer outlives spawn. Change CLOEXEC only in
            // the bootstrap child, using an async-signal-safe syscall.
            unsafe {
                command.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }

    impl Drop for Observer {
        fn drop(&mut self) {
            let _ = self.phase.send(None);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    #[test]
    fn reports_a_stall_without_exposing_labels_or_messages() {
        let mut session = Session::new("root".into());
        session.feed(0, b"{\"event\":\"start\",\"id\":\"p\",\"label\":\"brew:private\",\"total\":20,\"unit\":\"bytes\"}\n", |_| {});
        let mut meter = Meter::default();
        assert_eq!(meter.sample(&session.run, Phase::Apply, 0).stalled, 0);
        session.feed(
            13,
            b"{\"event\":\"message\",\"id\":\"p\",\"message\":\"private\"}\n",
            |_| {},
        );
        let snapshot = meter.sample(&session.run, Phase::Apply, 15);
        assert_eq!(snapshot.stalled, 1);
        assert!(
            !serde_json::to_string(&snapshot)
                .unwrap()
                .contains("private")
        );
        session.feed(16, b"{\"event\":\"advance\",\"id\":\"p\"}\n", |_| {});
        assert_eq!(meter.sample(&session.run, Phase::Apply, 16).stalled, 0);
    }
}
