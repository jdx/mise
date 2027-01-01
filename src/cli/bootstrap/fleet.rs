//! A read-only query. Unlike remote status, this never uploads a source,
//! installs mise, renders templates on the host, or asks for credentials.
#[cfg(unix)]
use std::io::{IsTerminal, Write};
use std::time::Duration;

use futures_util::StreamExt;
use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};

use super::{live::Progress, remote::select_remote_inventory};
use crate::{
    config::Config,
    system::{
        self,
        pull::{self, Outcome, Paths},
        remote,
    },
};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Running,
    Applied,
    UpToDate,
    NotApplied,
    Rejected,
    Failed,
    FetchFailed,
    Backoff,
    Unavailable,
    Timeout,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Applied => "applied",
            Self::UpToDate => "up to date",
            Self::NotApplied => "no record",
            Self::Rejected => "rejected",
            Self::Failed => "failed",
            Self::FetchFailed => "fetch failed",
            Self::Backoff => "backing off",
            Self::Unavailable => "unavailable",
            Self::Timeout => "timeout",
        }
    }

    fn action(self) -> Option<&'static str> {
        match self {
            Self::Rejected => Some("Check the pinned ref and allowed signers"),
            Self::Failed => Some("Check the failed apply in the host's pull.log"),
            Self::FetchFailed => Some("Check repository access on the host"),
            Self::Backoff => Some("Check the previous failure before retrying"),
            Self::Timeout | Self::Unavailable => {
                Some("Check SSH access and the installed mise version")
            }
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Snapshot {
    status: Status,
    progress: Option<Progress>,
    commit: Option<String>,
    applied_at: Option<String>,
    retry_after: Option<u64>,
    last_failure: Option<Failure>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Failure {
    at: String,
    outcome: Outcome,
}

impl Snapshot {
    fn empty(status: Status) -> Self {
        Self {
            status,
            progress: None,
            commit: None,
            applied_at: None,
            retry_after: None,
            last_failure: None,
        }
    }

    fn local(paths: &Paths) -> Result<Self> {
        if !paths.pin().try_exists()? {
            let mut result = Self::empty(Status::NotApplied);
            if let Some(last) = system::last_applied::try_read_latest()? {
                result.status = Status::Applied;
                result.applied_at = Some(last.applied_at);
                result.commit = last.source.and_then(|source| source.commit);
            }
            return Ok(result);
        }
        let state = pull::State::load(paths)?;
        let progress = Progress::read(paths);
        let status = if progress.is_some() {
            Status::Running
        } else {
            match state.last_run.as_ref().map(|r| r.outcome) {
                Some(Outcome::Applied) => Status::Applied,
                Some(Outcome::UpToDate) => Status::UpToDate,
                Some(Outcome::Rejected) => Status::Rejected,
                Some(Outcome::Failed) => Status::Failed,
                Some(Outcome::FetchFailed) => Status::FetchFailed,
                Some(Outcome::BackingOff) => Status::Backoff,
                None => Status::NotApplied,
            }
        };
        Ok(Self {
            status,
            progress,
            commit: state.good_commit,
            applied_at: state.good_at,
            retry_after: state.retry_after,
            last_failure: state.last_error.map(|e| Failure {
                at: e.at,
                outcome: e.outcome,
            }),
        })
    }
}

#[derive(Serialize)]
struct Row {
    host: String,
    #[serde(flatten)]
    snapshot: Snapshot,
    action: Option<&'static str>,
}

impl Row {
    fn new(host: &str, mut snapshot: Snapshot) -> Self {
        // Rebuild advice locally. A remote never supplies terminal text.
        snapshot.commit = snapshot
            .commit
            .filter(|s| s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        snapshot.applied_at = snapshot
            .applied_at
            .filter(|s| s.parse::<jiff::Timestamp>().is_ok());
        snapshot.last_failure = snapshot
            .last_failure
            .filter(|f| f.at.parse::<jiff::Timestamp>().is_ok());
        let action = match &snapshot.progress {
            Some(p) if p.requires_human => Some("Check the blocked operation on the host"),
            Some(p) if p.failed > 0 => Some("Check pull.log for the failed operation"),
            Some(p) if p.stalled > 0 => Some("Inspect the transfer before retrying"),
            _ => snapshot.status.action(),
        };
        Self {
            host: host.chars().filter(|c| !c.is_control()).collect(),
            snapshot,
            action,
        }
    }

    fn line(&self, width: usize) -> String {
        let s = &self.snapshot;
        let detail = if let Some(progress) = &s.progress {
            if width < 88 {
                let phase = progress.phase.name();
                if progress.requires_human {
                    format!("input required · {phase}")
                } else if progress.failed > 0 {
                    format!("{} failed · {phase}", progress.failed)
                } else if progress.stalled > 0 {
                    format!("{} stalled · {phase}", progress.stalled)
                } else if progress.waiting > 0 {
                    format!("{} waiting · {phase}", progress.waiting)
                } else {
                    format!("{phase} · {}s", progress.elapsed_s)
                }
            } else {
                progress.describe()
            }
        } else if let Some(action) = self.action {
            action.to_string()
        } else {
            format!(
                "{}  {}",
                s.commit
                    .as_deref()
                    .map(|c| &c[..c.len().min(8)])
                    .unwrap_or(""),
                s.applied_at.as_deref().unwrap_or("")
            )
        };
        let host = console::truncate_str(&self.host, (width / 3).clamp(1, 20), "…");
        let line = if width < 65 {
            format!("{host}  {}  {detail}", s.status.name())
        } else {
            format!("{host:<20}  {:<12}  {detail}", s.status.name())
        };
        console::truncate_str(line.trim_end(), width, "…").into_owned()
    }
}

pub(super) async fn run(tags: &[String], watch: bool, json: bool) -> Result<()> {
    let hosts = if tags.is_empty() {
        Default::default()
    } else {
        let config = Config::get().await?;
        let inventory = remote::hosts_from_config(&config, &remote::excludes_from_config(&config))?;
        let hosts = select_remote_inventory(&inventory, &[], false, tags)?;
        if hosts.is_empty() {
            bail!("no inventory host has the tag {}", tags.join(" or "));
        }
        hosts
    };
    #[cfg(unix)]
    let mut screen = clx::execution::render::Screen::default();
    #[cfg(unix)]
    let terminal = watch
        && !json
        && std::io::stdout().is_terminal()
        && std::env::var("TERM").as_deref() != Ok("dumb")
        && !*crate::env::AI_AGENT
        && !crate::env::var_is_true("CI");
    let paths = Paths::new(pull::default_dir());
    loop {
        let mut rows = Vec::new();
        if hosts.is_empty() {
            rows.push(Row::new("localhost", Snapshot::local(&paths)?));
        } else {
            rows = futures_util::stream::iter(hosts.values())
                .map(|host| async move {
                    let response =
                        tokio::time::timeout(Duration::from_secs(10), remote::live_status(host))
                            .await;
                    let snapshot = match response {
                        Ok(Ok(line)) => serde_json::from_str::<Vec<Snapshot>>(&line)
                            .ok()
                            .filter(|rows| rows.len() == 1)
                            .and_then(|mut rows| rows.pop())
                            .unwrap_or_else(|| Snapshot::empty(Status::Unavailable)),
                        Ok(Err(_)) => Snapshot::empty(Status::Unavailable),
                        Err(_) => Snapshot::empty(Status::Timeout),
                    };
                    Row::new(&host.name, snapshot)
                })
                .buffered(8)
                .collect()
                .await;
        }
        match json {
            true => {
                miseprintln!("{}", serde_json::to_string(&rows)?);
            }
            #[cfg(unix)]
            false if terminal => {
                let size = console::Term::stdout().size();
                let width = usize::from(size.1.saturating_sub(1)).max(1);
                let cap = usize::from(size.0.saturating_sub(2)).max(1);
                let mut lines: Vec<_> = rows.iter().take(cap).map(|row| row.line(width)).collect();
                if rows.len() > cap {
                    lines.push(
                        console::truncate_str(
                            &format!("+ {} more hosts", rows.len() - cap),
                            width,
                            "…",
                        )
                        .into_owned(),
                    );
                }
                let mut out = std::io::stdout().lock();
                // Leave the cursor on a fresh line between polls, including
                // when Ctrl-C stops the watch during an SSH request.
                let previous = if screen.is_empty() { "" } else { "\x1b[1A" };
                writeln!(out, "{previous}{}", screen.redraw(lines, size))?;
                out.flush()?;
            }
            false => {
                for row in &rows {
                    miseprintln!("{}", row.line(usize::MAX));
                }
            }
        }
        if !watch {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_snapshot_keeps_failure_and_ignores_remote_advice() {
        let failure: Snapshot =
            serde_json::from_str(r#"{"status":"failed","action":"private"}"#).unwrap();
        let row = Row::new("mini", failure);
        assert_eq!(row.snapshot.status, Status::Failed);
        assert!(row.action.unwrap().contains("pull.log"));
        assert!(!row.line(48).contains("private"));
        assert!(row.snapshot.progress.is_none());
    }
}
