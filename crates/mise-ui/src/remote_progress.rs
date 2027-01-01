//! One isolated, one-way CLX/1 stream per SSH connection. Only typed,
//! validated records are forwarded. stdout and stderr never enter this path.
use clx::execution::protocol::{self, Record, Session};
use std::{collections::HashMap, io, os::unix::net::UnixStream, path::Path, time::Duration};
use tokio::{io::AsyncReadExt, net::UnixListener, task::JoinHandle};

/// Translate wire IDs into this host's private namespace. A remote root is
/// only a parent reference. It cannot finish the controller or a sibling.
struct Namespace {
    parent: String,
    ids: HashMap<String, String>,
}
impl Namespace {
    fn forward(&mut self, event: &Record, mut send: impl FnMut(&Record) -> io::Result<()>) {
        let Some(mut record) = self.translate(event) else {
            return;
        };
        // Namespacing and redaction can push a valid line over PIPE_BUF.
        // CLX rejects oversized JSON before writing. Only retry that error.
        while let Err(err) = send(&record) {
            if err.kind() != io::ErrorKind::InvalidInput {
                return;
            }
            let text = match &mut record {
                Record::Start { unit, .. } | Record::Progress { unit, .. } if unit.is_some() => {
                    *unit = None;
                    continue;
                }
                Record::Start { label, .. } => label,
                Record::Message { message, .. } => message,
                _ => return,
            };
            let end = text.floor_char_boundary(text.len() / 2);
            if end == 0 {
                return;
            }
            text.truncate(end);
        }
        // Children and updates must never reference an undelivered start.
        if let (Record::Start { id, .. }, Record::Start { id: local, .. }) = (event, record) {
            self.ids.insert(id.clone(), local);
        }
    }

    fn translate(&self, event: &Record) -> Option<Record> {
        use Record::*;
        let get = |id: &str| self.ids.get(id).cloned();
        let clean = |s: &str| mise_util::redactions::redact_output(s).to_string();
        Some(match event {
            Start {
                id: _,
                parent,
                label,
                total,
                unit,
            } => {
                let parent = match parent.as_deref() {
                    None | Some(protocol::ROOT) => self.parent.clone(),
                    Some(id) => get(id)?,
                };
                let local = format!("ssh.{}.{}", self.parent, self.ids.len());
                Start {
                    id: local,
                    parent: Some(parent),
                    label: clean(label),
                    total: *total,
                    unit: unit.as_deref().map(clean),
                }
            }
            Progress {
                id,
                done,
                total,
                unit,
            } => Progress {
                id: get(id)?,
                done: *done,
                total: *total,
                unit: unit.as_deref().map(clean),
            },
            Waiting { id, on } => Waiting {
                id: get(id)?,
                on: get(on)?,
            },
            Blocked { id, kind } => Blocked {
                id: get(id)?,
                kind: *kind,
            },
            Advance { id, by } => Advance {
                id: get(id)?,
                by: *by,
            },
            Resume { id } => Resume { id: get(id)? },
            Reset { id } => Reset { id: get(id)? },
            Message { id, message } => Message {
                id: get(id)?,
                message: clean(message),
            },
            Finish { id, outcome } => Finish {
                id: get(id)?,
                outcome: if *outcome == protocol::Outcome::Success {
                    protocol::Outcome::Success
                } else {
                    protocol::Outcome::Failure
                },
            },
        })
    }
}

pub struct Receiver(JoinHandle<()>);
impl Receiver {
    pub fn listen(path: &Path) -> Option<Self> {
        let parent = super::activity::current_id()?;
        let listener = UnixListener::bind(path).ok()?;
        Some(Self(tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut namespace = Namespace {
                parent,
                ids: HashMap::new(),
            };
            let mut session = Session::new("remote".into());
            let mut buf = [0; 8192];
            while let Ok(n) = stream.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                session.feed_frames(Duration::ZERO, &buf[..n], |frame| {
                    namespace.forward(&frame.record, |record| {
                        let forwarded = protocol::Frame {
                            record: record.clone(),
                            metrics: frame.metrics.clone(),
                            result: frame.result,
                        };
                        match forwarded.send() {
                            // A longer local ID may leave no room for optional counters.
                            Err(e)
                                if e.kind() == io::ErrorKind::InvalidInput
                                    && !frame.metrics.is_empty() =>
                            {
                                protocol::send(record)
                            }
                            result => result,
                        }
                    });
                });
            }
        })))
    }

    pub async fn drain(mut self) {
        // An older remote mise ignores the socket. Never make an apply wait
        // for a writer that won't connect, or a descendant holding the fd.
        let _ = tokio::time::timeout(Duration::from_millis(200), &mut self.0).await;
    }
}
impl Drop for Receiver {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Give workers only the write end during single-threaded startup.
pub(crate) fn inherit(writer: &io::PipeWriter) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = writer.as_raw_fd();
    if fd < 3 {
        return Err(io::Error::other("missing standard descriptor"));
    }
    // Just like a local host, pass only the write end on to workers.
    // SAFETY: writer is live, and startup is still single-threaded.
    if unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFD, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }

    mise_util::env::set_var("CLX_PROTOCOL_VERSION", protocol::VERSION);
    mise_util::env::set_var("CLX_PARENT_ID", protocol::ROOT);
    mise_util::env::set_var("CLX_PROGRESS_FD", fd.to_string());
    Ok(())
}

/// Keep the pipe alive until the remote command has finished writing.
pub struct Sender {
    writer: Option<io::PipeWriter>,
    done: std::sync::mpsc::Receiver<()>,
}
impl Sender {
    /// Called during single-threaded startup, before any progress jobs.
    pub fn connect(path: &Path) -> io::Result<Self> {
        let mut socket = UnixStream::connect(path)?;
        socket.set_write_timeout(Some(Duration::from_millis(500)))?;
        let (mut reader, writer) = io::pipe()?;
        inherit(&writer)?;
        let (tx, done) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("clx-ssh".into())
            .spawn(move || {
                let _ = io::copy(&mut reader, &mut socket);
                let _ = tx.send(());
            })?;
        Ok(Self {
            writer: Some(writer),
            done,
        })
    }
}
impl Drop for Sender {
    fn drop(&mut self) {
        self.writer.take();
        let _ = self.done.recv_timeout(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn oversized_labels_are_shortened_and_failed_starts_leave_no_mapping() {
        let mut scope = Namespace {
            parent: "mise.12345.2".into(),
            ids: HashMap::new(),
        };
        let start = Record::Start {
            id: "a".into(),
            parent: None,
            label: "🦀".repeat(103),
            total: None,
            unit: None,
        };
        scope.forward(&start, |_| Err(io::ErrorKind::BrokenPipe.into()));
        assert!(
            scope
                .translate(&Record::Resume { id: "a".into() })
                .is_none()
        );
        let mut attempts = 0;
        scope.forward(&start, |r| {
            attempts += 1;
            let Record::Start { label, .. } = r else {
                unreachable!()
            };
            if label.len() > 400 {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            assert!(label.starts_with('🦀'));
            Ok(())
        });
        assert_eq!(attempts, 2);
        assert_eq!(scope.ids["a"], "ssh.mise.12345.2.0");
    }

    #[test]
    fn sibling_ids_and_dependencies_are_isolated() {
        for parent in ["m.1", "m.2"] {
            let mut scope = Namespace {
                parent: parent.into(),
                ids: HashMap::new(),
            };
            let mut session = Session::new("remote".into());
            let mut seen = vec![];
            session.feed(
                0,
                br#"{"event":"start","id":"a","label":"fetch"}
{"event":"start","id":"b","parent":"a","label":"install"}
{"event":"waiting","id":"b","on":"a"}
{"event":"finish","id":"root","outcome":"failure"}
{"event":"advance","id":"m.2"}
"#,
                |record| {
                    scope.forward(record, |r| {
                        match r {
                            Record::Start {
                                parent: Some(p), ..
                            } => seen.push(p.clone()),
                            Record::Waiting { id, on } => seen.extend([id.clone(), on.clone()]),
                            _ => panic!("unexpected record {r:?}"),
                        }
                        Ok(())
                    })
                },
            );
            assert_eq!(session.rejected, 2);
            assert_eq!(
                seen,
                [
                    parent.to_owned(),
                    format!("ssh.{parent}.0"),
                    format!("ssh.{parent}.1"),
                    format!("ssh.{parent}.0")
                ]
            );
        }
    }
}
