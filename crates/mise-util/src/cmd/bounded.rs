//! Bounded capture for non-interactive vendor generators and host probes.
use super::*;
use jdx_err::err;
use std::sync::atomic::{AtomicUsize, Ordering};
// `cmd` imports this only for the unix reader, so name it here too.
use tokio::io::AsyncRead;

/// What [`CmdLineRunner::capture_isolated`] read from a command.
#[derive(Debug)]
pub struct IsolatedCapture {
    /// How the command ended, or why mise stopped it: its deadline or the output limit.
    pub status: Result<std::process::ExitStatus>,
    /// All of stdout, or what was read of it before mise stopped the command.
    pub stdout: Vec<u8>,
    /// As `stdout`, for stderr.
    pub stderr: Vec<u8>,
}

impl CmdLineRunner<'_> {
    /// Capture a finite response, with one deadline for the process and pipes.
    /// This command owns its child tree even when mise itself is nested.
    pub async fn read_isolated(self, limit: usize) -> Result<String> {
        let output = self.output_isolated(limit).await?;
        if !output.status.success() {
            bail!("command exited with non-zero status: {}", output.status);
        }
        Ok(String::from_utf8(output.stdout)?.trim_end().to_string())
    }

    /// Return the exit status and bounded output without replaying command output.
    pub async fn output_isolated(self, limit: usize) -> Result<std::process::Output> {
        let IsolatedCapture {
            status,
            stdout,
            stderr,
        } = self.capture_isolated(limit).await?;
        Ok(std::process::Output {
            status: status?,
            stdout,
            stderr,
        })
    }

    /// [`Self::output_isolated`] that also returns what the command wrote before mise had to
    /// stop it. Fails only when the command did not start.
    pub async fn capture_isolated(self, limit: usize) -> Result<IsolatedCapture> {
        self.isolated(Some(limit)).await
    }

    /// Run with the same deadline and child-tree cleanup as capture, but discard
    /// output at spawn. A descendant holding a pipe cannot hide the parent's exit.
    pub async fn status_isolated(self) -> Result<std::process::ExitStatus> {
        self.isolated(None).await?.status
    }

    async fn isolated(mut self, limit: Option<usize>) -> Result<IsolatedCapture> {
        let _read_lock = super::raw_read_lock().await;
        // Set on the runner so it also bounds the wait for a busy executable.
        let timeout = *self.timeout.get_or_insert(Duration::from_secs(5));
        self.kill_on_drop = true;
        // Through the runner, which applies them at spawn over any set earlier.
        self.stdio.stdin = Some(Stdio::null());
        let stream = || {
            if limit.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            }
        };
        self.stdio.stdout = Some(stream());
        self.stdio.stderr = Some(stream());
        #[cfg(unix)]
        {
            self.cmd.env(TASK_PGID_MANAGED_ENV, "1");
            self.cmd.process_group(0);
        }
        // Time spent waiting to spawn is time the command does not get.
        let started = Instant::now();
        let mut child = self.spawn_async_with_etxtbsy_retry().await.map_err(|err| {
            // Still busy at the deadline is this deadline's doing, and callers name the
            // setting behind it.
            if is_etxtbsy(&err) && started.elapsed() >= timeout {
                err!(err).wrap_err(format!("timed out after {timeout:?}"))
            } else {
                err.into()
            }
        })?;
        let pid = child.id();
        // Before the child is tracked, as it can be stopped from then on: Windows cannot
        // put a process that is ending into a job.
        let tree = ChildTree::new(&mut child).inspect_err(|_| {
            // No guard yet to forget the job that spawning put it into.
            #[cfg(windows)]
            if let Some(pid) = pid {
                forget_job(pid);
            }
        })?;
        let _running = self.register_guard(pid);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let result = tokio::time::timeout(timeout.saturating_sub(started.elapsed()), async {
            let Some(limit) = limit else {
                return child.wait().await;
            };
            let stdout_pipe = child.stdout.take().expect("piped stdout");
            let stderr_pipe = child.stderr.take().expect("piped stderr");
            // One shared budget prevents each pipe from allocating the full limit.
            let budget = AtomicUsize::new(limit);
            let (status, (), ()) = tokio::try_join!(
                child.wait(),
                capture(stdout_pipe, &mut stdout, &budget, limit),
                capture(stderr_pipe, &mut stderr, &budget, limit)
            )?;
            Ok(status)
        })
        .await;
        let status = match result {
            Ok(Ok(status)) => Ok(status),
            Ok(Err(err)) => {
                end(&mut child, tree).await;
                Err(err.into())
            }
            Err(_) => {
                end(&mut child, tree).await;
                Err(err!("timed out after {timeout:?}"))
            }
        };
        Ok(IsolatedCapture {
            status,
            stdout,
            stderr,
        })
    }
}

/// How long reaping a killed command may take before it is left to the
/// operating system. A process that has been killed is normally gone at
/// once; one that is not is no reason to outlive the deadline.
const REAP: Duration = Duration::from_secs(1);

/// End the command and account for it, without waiting on a process that
/// may not be listening. Closing the tree kills the group, but the direct
/// child can be outside it — on Windows it may never have joined the job,
/// and on unix it can have left the group — and `kill_on_drop` cannot run
/// while this is the task awaiting the child. So kill it here, and bound
/// the wait: a deadline anything can extend is not a deadline.
async fn end(child: &mut tokio::process::Child, tree: ChildTree) {
    drop(tree);
    let _ = child.start_kill();
    if tokio::time::timeout(REAP, child.wait()).await.is_err() {
        debug!("gave up reaping a killed command after {REAP:?}");
    }
}

/// Read one pipe to EOF into `output`, drawing on a budget shared with the other. The
/// overrun is an error as soon as it happens rather than once the command
/// finishes, so the caller drops the process tree while the writer is
/// still writing. `output` keeps what was read until then.
async fn capture(
    mut stream: impl AsyncRead + Unpin,
    output: &mut Vec<u8>,
    budget: &AtomicUsize,
    limit: usize,
) -> std::io::Result<()> {
    let mut buf = [0u8; 8192];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        if !spend(budget, n) {
            return Err(std::io::Error::other(format!(
                "command output exceeded {limit} bytes"
            )));
        }
        output.extend_from_slice(&buf[..n]);
    }
}

/// Take `n` bytes from the shared `budget`, or return false when fewer than
/// `n` remain. Spelled out as a compare-exchange loop because the one-call
/// form is `fetch_update` on stable Rust but deprecated as `try_update` on
/// newer toolchains.
fn spend(budget: &AtomicUsize, n: usize) -> bool {
    let mut left = budget.load(Ordering::Relaxed);
    loop {
        let Some(next) = left.checked_sub(n) else {
            return false;
        };
        match budget.compare_exchange_weak(left, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => left = actual,
        }
    }
}

#[cfg(unix)]
struct ChildTree(nix::unistd::Pid);
#[cfg(unix)]
impl ChildTree {
    fn new(child: &mut tokio::process::Child) -> Result<Self> {
        Ok(Self(nix::unistd::Pid::from_raw(
            child.id().ok_or_else(|| err!("child has no pid"))? as i32,
        )))
    }
}
#[cfg(unix)]
impl Drop for ChildTree {
    fn drop(&mut self) {
        let _ = nix::sys::signal::killpg(self.0, nix::sys::signal::Signal::SIGKILL);
    }
}

// A job closes the whole tree even after the direct child exits. Merely
// taskkilling the child's PID cannot find descendants once it has exited.
//
// The job can only be joined once the child exists, and `tokio` hands back
// a running process rather than a suspended one, so a descendant spawned
// between the two escapes the job. It does not escape the deadline: the
// direct child is still killed by `kill_on_drop`, and a generator that
// forks that fast is misbehaving rather than hostile. Joining at creation
// would need `PROC_THREAD_ATTRIBUTE_JOB_LIST`, which `tokio` does not
// expose.
#[cfg(windows)]
struct ChildTree(Option<usize>);
#[cfg(windows)]
impl ChildTree {
    fn new(child: &mut tokio::process::Child) -> Result<Self> {
        use windows_sys::Win32::System::JobObjects::*;
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let mut job = Self(Some(handle as usize));
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of_val(&info) as u32,
            ) == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            let process = child
                .raw_handle()
                .ok_or_else(|| err!("child has no handle"))?;
            if AssignProcessToJobObject(handle, process as _) == 0 {
                let err = std::io::Error::last_os_error();
                // A command short enough to have exited already cannot be
                // joined, and has no tree left to close: failing there would
                // turn the quickest generators into errors. A child that is
                // still running is the other thing entirely — nothing would
                // close its tree — so say so rather than proceed unbounded.
                return match child.try_wait() {
                    Ok(Some(_)) => {
                        debug!("child exited before it could join a job object: {err}");
                        job.close();
                        Ok(job)
                    }
                    _ => Err(err.into()),
                };
            }
            Ok(job)
        }
    }

    fn close(&mut self) {
        if let Some(handle) = self.0.take() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(handle as _);
            }
        }
    }
}
#[cfg(windows)]
impl Drop for ChildTree {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn captures_failed_probe_status_without_replaying_output() {
        let dir = tempfile::tempdir().unwrap();
        let output = CmdLineRunner::new("/bin/sh")
            .current_dir(dir.path())
            .args(["-c", "printf result; printf detail >&2; exit 7"])
            .output_isolated(1024)
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout, b"result");
        assert_eq!(output.stderr, b"detail");
    }

    #[tokio::test]
    async fn keeps_what_a_stopped_command_wrote() {
        for (script, timeout, reason) in [
            ("printf out; printf err >&2; sleep 30", 400, "timed out"),
            (
                "printf out; printf err >&2; sleep 0.1; yes x",
                9000,
                "exceeded",
            ),
        ] {
            let capture = CmdLineRunner::new("/bin/sh")
                .args(["-c", script])
                .with_timeout(Duration::from_millis(timeout))
                .capture_isolated(1024)
                .await
                .unwrap();
            let err = capture.status.unwrap_err().to_string();
            assert!(err.contains(reason), "{err}");
            assert!(capture.stdout.starts_with(b"out"), "{:?}", capture.stdout);
            assert_eq!(capture.stderr, b"err");
        }
    }

    #[tokio::test]
    async fn bounds_output_and_inherited_pipes() {
        let started = Instant::now();
        for script in ["yes x", "sleep 30 & exit 0", "sleep 30 & wait"] {
            let err = CmdLineRunner::new("/bin/sh")
                .args(["-c", script])
                .with_timeout(Duration::from_millis(150))
                .read_isolated(1024)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("exceeded") || err.to_string().contains("timed out"),
                "{err}"
            );
        }
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn the_two_pipes_share_one_budget() {
        // Just under the limit on each pipe, over it together, and then a
        // sleep: a per-pipe budget would accept both halves and only object
        // once the command ended, which here is never.
        let half = "x".repeat(700);
        let script = "printf %s \"$H\"; printf %s \"$H\" >&2; sleep 30";
        let err = CmdLineRunner::new("/bin/sh")
            .args(["-c", script])
            .env("H", &half)
            .with_timeout(Duration::from_secs(5))
            .read_isolated(1024)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("exceeded"),
            "the overrun is caught while the command still runs: {err}"
        );
    }

    #[tokio::test]
    async fn cleans_up_descendants_when_parent_exits() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let script = "sleep 30 >/dev/null 2>&1 & echo $! > \"$PIDFILE\"; printf ok";
        let result = CmdLineRunner::new("/bin/sh")
            .args(["-c", script])
            .env("PIDFILE", &pidfile)
            .read_isolated(1024)
            .await
            .unwrap();
        assert_eq!(result, "ok");
        let pid: i32 = std::fs::read_to_string(pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // `killpg` only queues the signal, so on a loaded machine the orphan
        // can still be running when `ps` first looks. It sleeps for 30
        // seconds, so one still alive well after the kill was never killed;
        // the wait stays under the 2s per-test ceiling of the Mac runners. A
        // killed orphan can also briefly be a zombie before init reaps it.
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            let status = CmdLineRunner::new("/bin/ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .read()
                .await;
            let stat = match status {
                Err(_) => return,
                Ok(stat) if stat.trim().starts_with('Z') => return,
                Ok(stat) => stat,
            };
            assert!(
                Instant::now() < deadline,
                "orphan {pid} survived its parent: stat {stat:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
