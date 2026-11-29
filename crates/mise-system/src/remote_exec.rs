//! `mise bootstrap remote exec`: run one command on inventory hosts over SSH.
//!
//! The connection uses the same OpenSSH arguments as `mise bootstrap remote`
//! ([`SshSession::args`]): connect timeout, `BatchMode` when nobody is at the
//! terminal, `-tt` for a TTY, and the host's port, identity file, and `-o`
//! options. Each argv element is quoted for the remote POSIX shell, so the
//! command reaches the host as the same words it was given here.

use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use eyre::{Result, bail, eyre};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};

use crate::remote::{RemoteHost, SshSession};

#[derive(Clone, Debug, Default)]
pub struct ExecOptions {
    /// The executable and its arguments, one element per word
    pub command: Vec<String>,
    /// Run the command through `sudo --`
    pub sudo: bool,
    /// Ask OpenSSH for a terminal on the host (`-tt`), for prompts such as sudo's
    pub tty: bool,
    /// Run on every host at once instead of one after another
    pub parallel: bool,
    pub connect_timeout: u16,
}

/// Command-line SSH settings that replace or extend each host's own.
#[derive(Clone, Debug, Default)]
pub struct SshOverrides {
    pub port: Option<u16>,
    pub identity_file: Option<PathBuf>,
    pub ssh_options: Vec<String>,
}

/// Apply `overrides` and check only what the connection uses, unlike
/// [`RemoteHost::apply_overrides`], which also checks bootstrap settings
/// (the source, `mise_bin`) that running a command never reads.
pub fn apply_ssh_overrides(host: &mut RemoteHost, overrides: &SshOverrides) -> Result<()> {
    if let Some(port) = overrides.port {
        host.port = Some(port);
    }
    if let Some(identity_file) = &overrides.identity_file {
        host.identity_file = Some(std::path::absolute(mise_util::file::replace_path(
            identity_file,
        ))?);
    }
    for option in &overrides.ssh_options {
        if !host.ssh_options.contains(option) {
            host.ssh_options.push(option.clone());
        }
    }
    crate::remote::validate_ssh_atom("host", &host.host)?;
    if let Some(user) = &host.user {
        crate::remote::validate_ssh_atom("user", user)?;
    }
    if host.port == Some(0) {
        bail!("port must be greater than zero");
    }
    if let Some(identity) = &host.identity_file
        && !identity.is_file()
    {
        bail!("identity file does not exist: {}", identity.display());
    }
    Ok(())
}

/// How a command ended on one host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostOutcome {
    pub name: String,
    /// The exit status of `ssh`: the remote command's, or 255 when SSH itself
    /// failed. `None` when `ssh` was ended by a signal or could not run.
    pub code: Option<i32>,
    /// Why mise could not run or follow `ssh` for this host, such as a failed
    /// start or an error copying its output.
    pub error: Option<String>,
}

impl HostOutcome {
    pub fn success(&self) -> bool {
        self.code == Some(0) && self.error.is_none()
    }
}

/// What a run did on every host.
#[derive(Clone, Debug)]
pub struct ExecReport {
    pub outcomes: Vec<HostOutcome>,
    /// Why shared stdin could not be kept or replayed in full. The hosts may
    /// have received only part of it, whatever their exit status says.
    pub input_error: Option<String>,
}

/// What each `ssh` reads on its stdin.
#[derive(Clone)]
enum Input {
    Inherit,
    Null,
    /// Piped stdin, read once and given to every host.
    Shared(SharedStdin),
}

/// Stdin read once and replayed to each host: a host gets what has been read
/// so far, then the rest as it arrives. The input is kept in an unnamed
/// temporary file, which the OS removes when mise exits, not in memory, and
/// mise reads more of it only while some host is waiting for more, so a
/// producer that never stops fills neither memory nor the disk while the
/// hosts' commands are not reading. A host whose command exits stops
/// receiving, so an input that never ends holds up no host that does not read it.
#[derive(Clone)]
struct SharedStdin {
    spool: Arc<Spool>,
}

struct Spool {
    /// Read and written only at explicit offsets, since every host reads
    /// from its own position in the one handle.
    file: std::fs::File,
    state: std::sync::Mutex<SpoolState>,
    /// Wakes the reader when a host starts waiting for more input.
    demand: std::sync::Condvar,
    /// How many bytes the file holds, and whether the input has ended.
    progress: tokio::sync::watch::Sender<(u64, bool)>,
}

#[derive(Default)]
struct SpoolState {
    len: u64,
    /// Hosts being fed now, whose commands are running.
    active: usize,
    /// Of those, the hosts waiting for more, counted by how much of the input
    /// they had taken when they started to wait. Only the hosts that have
    /// taken all of it, `waiting[len]`, ask for more: a host still counted
    /// at an earlier length has yet to take what was read since.
    waiting: std::collections::HashMap<u64, usize>,
    /// Why the input could not be kept or replayed. Hosts then got only part
    /// of it, so the run fails even when their commands succeed.
    error: Option<String>,
}

impl SpoolState {
    /// More input is read only once every host being fed has taken all of
    /// it, so a host whose command stops reading holds the input back rather
    /// than letting the others spool it without limit.
    fn wants_more(&self) -> bool {
        self.active > 0 && self.waiting.get(&self.len) == Some(&self.active)
    }
}

/// A host being fed, counted until its command exits and the feed is dropped.
struct Active<'a>(&'a Spool);

impl<'a> Active<'a> {
    fn new(spool: &'a Spool) -> Self {
        spool.state.lock().unwrap().active += 1;
        Self(spool)
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().active -= 1;
        // the hosts still being fed may all be waiting now
        self.0.demand.notify_all();
    }
}

/// A host that has taken the first `at` bytes and waits for more, counted
/// for as long as it waits, including when its command exits and the wait
/// is dropped.
struct Waiting<'a> {
    spool: &'a Spool,
    at: u64,
}

impl<'a> Waiting<'a> {
    fn new(spool: &'a Spool, at: u64) -> Self {
        *spool.state.lock().unwrap().waiting.entry(at).or_default() += 1;
        spool.demand.notify_all();
        Self { spool, at }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut state = self.spool.state.lock().unwrap();
        if let Some(count) = state.waiting.get_mut(&self.at) {
            *count -= 1;
            if *count == 0 {
                state.waiting.remove(&self.at);
            }
        }
    }
}

#[cfg(unix)]
fn read_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

#[cfg(windows)]
fn read_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

#[cfg(unix)]
fn write_at(file: &std::fs::File, buf: &[u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, buf, offset)
}

#[cfg(windows)]
fn write_at(file: &std::fs::File, buf: &[u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, buf, offset)
}

/// Most shared stdin mise keeps for replay. Every byte stays until the run
/// ends, since a host that starts later is sent all of it, so an endless
/// producer that the hosts keep reading would otherwise fill the disk.
const MAX_SPOOL: u64 = 1024 * 1024 * 1024;

impl SharedStdin {
    fn new() -> Result<Self> {
        Ok(Self {
            spool: Arc::new(Spool {
                file: tempfile::tempfile()?,
                state: Default::default(),
                demand: Default::default(),
                progress: tokio::sync::watch::Sender::new((0, false)),
            }),
        })
    }

    /// Append `bytes`. Only the stdin reader appends, so the length cannot
    /// change between reading it and writing at it.
    fn push(&self, mut bytes: &[u8]) -> std::io::Result<()> {
        let mut offset = self.spool.state.lock().unwrap().len;
        while !bytes.is_empty() {
            let n = write_at(&self.spool.file, bytes, offset)?;
            if n == 0 {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[n..];
            offset += n as u64;
        }
        self.spool.state.lock().unwrap().len = offset;
        self.spool
            .progress
            .send_modify(|progress| progress.0 = offset);
        Ok(())
    }

    fn end(&self) {
        self.spool
            .progress
            .send_modify(|progress| progress.1 = true);
    }

    /// Record why the input is incomplete, and end it.
    fn fail(&self, error: String) {
        self.spool.state.lock().unwrap().error.get_or_insert(error);
        self.end();
    }

    fn error(&self) -> Option<String> {
        self.spool.state.lock().unwrap().error.clone()
    }

    /// Read this process's stdin on a thread of its own: a thread blocked on a
    /// read that never returns does not keep mise from exiting, where a tokio
    /// blocking task would hold up the runtime's shutdown.
    fn from_stdin() -> Result<Self> {
        let shared = Self::new()?;
        let reader = shared.clone();
        std::thread::spawn(move || {
            use std::io::Read as _;
            // not locked across the waits below: only while a read is pending
            let mut stdin = std::io::stdin();
            let mut buf = vec![0; 64 * 1024];
            loop {
                {
                    let state = reader.spool.state.lock().unwrap();
                    drop(
                        reader
                            .spool
                            .demand
                            .wait_while(state, |state| !state.wants_more())
                            .unwrap(),
                    );
                }
                match stdin.read(&mut buf) {
                    Ok(0) => break reader.end(),
                    Ok(n) if reader.spool.state.lock().unwrap().len + n as u64 > MAX_SPOOL => {
                        break reader.fail(format!(
                            "stdin for several hosts is larger than {} MiB; send it to one host at a time",
                            MAX_SPOOL / 1024 / 1024
                        ));
                    }
                    Ok(n) => {
                        if let Err(error) = reader.push(&buf[..n]) {
                            break reader
                                .fail(format!("could not keep stdin for the hosts: {error}"));
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) => break reader.fail(format!("could not read stdin: {error}")),
                }
            }
        });
        Ok(shared)
    }

    async fn feed(&self, mut stdin: tokio::process::ChildStdin) {
        let _active = Active::new(&self.spool);
        let mut progress = self.spool.progress.subscribe();
        let mut sent = 0;
        let mut buf = vec![0; 64 * 1024];
        loop {
            let (len, ended) = *progress.borrow_and_update();
            if len > sent {
                let want = usize::try_from(len - sent).map_or(buf.len(), |n| n.min(buf.len()));
                let n = match read_at(&self.spool.file, &mut buf[..want], sent) {
                    Ok(0) => {
                        return self.fail("stdin kept for the hosts ended early".to_string());
                    }
                    Ok(n) => n,
                    Err(error) => {
                        return self.fail(format!("could not replay stdin to a host: {error}"));
                    }
                };
                // a command that does not read its input closes the pipe
                // early; that is not a failure of the run
                if stdin.write_all(&buf[..n]).await.is_err() {
                    return;
                }
                sent += n as u64;
            } else if ended {
                // dropping `stdin` closes the pipe, which ends the input
                return;
            } else {
                let _waiting = Waiting::new(&self.spool, sent);
                if progress.changed().await.is_err() {
                    return;
                }
            }
        }
    }
}

/// Run `options.command` on each host, sequentially or with
/// `options.parallel` all at once, and report how it ended on each.
///
/// With one host, stdin, stdout, and stderr belong to that host's `ssh`. With
/// more, each output line is prefixed with the host's name (unless a TTY was
/// asked for, where prompts need the terminal as it is), and piped stdin is
/// read once and sent to every host.
pub async fn exec(hosts: &[RemoteHost], options: &ExecOptions) -> Result<ExecReport> {
    let ssh = mise_util::file::which_spawnable("ssh")
        .ok_or_else(|| eyre!("required command 'ssh' not found"))?;
    let stdin_is_terminal = std::io::stdin().is_terminal();
    let input = if hosts.len() <= 1 || (stdin_is_terminal && !options.parallel) {
        Input::Inherit
    } else if stdin_is_terminal {
        Input::Null
    } else {
        Input::Shared(SharedStdin::from_stdin()?)
    };
    let shared = match &input {
        Input::Shared(shared) => Some(shared.clone()),
        _ => None,
    };
    let outcomes =
        crate::remote::interruptible(async { Ok(exec_with(&ssh, hosts, options, input).await) })
            .await?;
    Ok(ExecReport {
        outcomes,
        input_error: shared.as_ref().and_then(SharedStdin::error),
    })
}

/// Run on every host, whatever happens on the others: a host that fails,
/// even before its command starts, is reported in its outcome.
async fn exec_with(
    ssh: &Path,
    hosts: &[RemoteHost],
    options: &ExecOptions,
    input: Input,
) -> Vec<HostOutcome> {
    let width = hosts.iter().map(|host| host.name.len()).max().unwrap_or(0);
    let prefix = |host: &RemoteHost| {
        (hosts.len() > 1 && !options.tty).then(|| format!("{:width$} | ", host.name))
    };
    if options.parallel {
        let runs = hosts
            .iter()
            .map(|host| run_reported(ssh, host, options, input.clone(), prefix(host)));
        futures_util::future::join_all(runs).await
    } else {
        let mut outcomes = vec![];
        for host in hosts {
            outcomes.push(run_reported(ssh, host, options, input.clone(), prefix(host)).await);
        }
        outcomes
    }
}

/// [`run_host`], with a failure of mise's own reported in the host's outcome.
async fn run_reported(
    ssh: &Path,
    host: &RemoteHost,
    options: &ExecOptions,
    input: Input,
    prefix: Option<String>,
) -> HostOutcome {
    run_host(ssh, host, options, input, prefix)
        .await
        .unwrap_or_else(|error| HostOutcome {
            name: host.name.clone(),
            code: None,
            error: Some(format!("{error:#}")),
        })
}

/// The words the remote shell runs: the command, behind `sudo --` if asked.
pub fn remote_argv(command: &[String], sudo: bool) -> Vec<String> {
    let mut argv = vec![];
    if sudo {
        argv.extend(["sudo".to_string(), "--".to_string()]);
    }
    argv.extend_from_slice(command);
    argv
}

/// The command line the remote shell runs for `argv`. Every word is quoted
/// as needed, and the first always is, so a command named like a shell
/// keyword (`if`, `!`) is run rather than parsed as syntax.
pub fn remote_command_line(argv: &[String]) -> String {
    let mut words = argv.iter();
    let Some(first) = words.next() else {
        return String::new();
    };
    let mut line = format!("'{}'", first.replace('\'', "'\\''"));
    for word in words {
        line.push(' ');
        line.push_str(&shell_words::quote(word));
    }
    line
}

async fn run_host(
    ssh: &Path,
    host: &RemoteHost,
    options: &ExecOptions,
    input: Input,
    prefix: Option<String>,
) -> Result<HostOutcome> {
    let session = SshSession {
        relay: false,
        ssh: PathBuf::from(ssh),
        host,
        connect_timeout: options.connect_timeout,
        // one connection per host: a control master would only outlive it
        control_path: None,
        // exec writes its own prefixes, around output it reads itself
        prefix: None,
        batch_mode: false,
    };
    let command_line = remote_command_line(&remote_argv(&options.command, options.sudo));
    let args = session.args_for_command(options.tty, command_line);
    debug!("$ {} {}", ssh.display(), shell_words::join(&args));
    let mut command = tokio::process::Command::new(ssh);
    command.args(args).kill_on_drop(true);
    command.stdin(match &input {
        Input::Inherit => Stdio::inherit(),
        Input::Null => Stdio::null(),
        Input::Shared(_) => Stdio::piped(),
    });
    if prefix.is_some() {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut child = command
        .spawn()
        .map_err(|error| eyre!("failed to run ssh for '{}': {error}", host.name))?;
    let stdin = child.stdin.take();
    let output = prefix.as_ref().map(|prefix| {
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        (prefix, stdout, stderr)
    });
    let copy = async {
        if let Some((prefix, stdout, stderr)) = output {
            tokio::try_join!(
                copy_prefixed(stdout, prefix, Stream::Stdout),
                copy_prefixed(stderr, prefix, Stream::Stderr),
            )?;
        }
        Ok::<_, std::io::Error>(())
    };
    // the host is done when its command exits, whether or not it took all
    // of the input
    let wait = async {
        let feed = async {
            if let (Some(stdin), Input::Shared(shared)) = (stdin, &input) {
                shared.feed(stdin).await;
            }
            std::future::pending::<()>().await
        };
        tokio::select! {
            status = child.wait() => status,
            () = feed => unreachable!("feeding never finishes on its own"),
        }
    };
    // an error copying output ends this host at once rather than after its
    // command finishes; dropping the child then stops `ssh` (`kill_on_drop`)
    let ((), status) = tokio::try_join!(copy, wait)?;
    Ok(HostOutcome {
        name: host.name.clone(),
        code: status.code(),
        error: None,
    })
}

#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

/// Longest piece of output written as one line; a host that never ends a line
/// is cut into pieces this long instead of being held in memory.
const MAX_LINE: u64 = 64 * 1024;

async fn copy_prefixed(
    reader: impl AsyncRead + Unpin,
    prefix: &str,
    stream: Stream,
) -> std::io::Result<()> {
    let mut reader = tokio::io::BufReader::new(reader);
    let mut line = vec![];
    loop {
        line.clear();
        if (&mut reader)
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)
            .await?
            == 0
        {
            return Ok(());
        }
        let out = prefixed_line(prefix, &line);
        // one write under the lock, so lines from hosts running in parallel
        // never interleave
        match stream {
            Stream::Stdout => std::io::stdout().lock().write_all(&out)?,
            Stream::Stderr => std::io::stderr().lock().write_all(&out)?,
        }
    }
}

fn prefixed_line(prefix: &str, line: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + line.len() + 1);
    out.extend_from_slice(prefix.as_bytes());
    out.extend_from_slice(line);
    if !line.ends_with(b"\n") {
        out.push(b'\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The NUL-separated words `line` prints when a POSIX shell runs it.
    #[cfg(unix)]
    fn run_line(line: &str) -> Vec<String> {
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(line)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .split_terminator('\0')
            .map(str::to_string)
            .collect()
    }

    /// Every argv element reaches the remote shell as one word, unchanged,
    /// whatever it holds.
    #[cfg(unix)]
    #[test]
    fn argv_elements_survive_the_remote_shell() {
        let command: Vec<String> = [
            "launchctl",
            "print",
            "system/dev.mise.ci.actions-runner",
            "two words",
            "it's",
            "\"double\"",
            "$HOME",
            "`id`",
            "$(id)",
            "a;b && c | d > e",
            "back\\slash",
            "*",
            "~",
            "--flag=x y",
            "line\nbreak",
            "",
        ]
        .iter()
        .map(|word| word.to_string())
        .collect();
        let mut argv = vec!["printf".to_string(), "%s\\0".to_string()];
        argv.extend(remote_argv(&command, false));
        assert_eq!(run_line(&remote_command_line(&argv)), command);
    }

    /// A command named like a shell keyword is run, not parsed as syntax.
    #[cfg(unix)]
    #[test]
    fn a_command_named_like_a_keyword_runs() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let program = temp.path().join("if");
        std::fs::write(&program, "#!/bin/sh\nprintf '%s\\0' ran \"$@\"\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let line = format!(
            "PATH={}:$PATH; {}",
            shell_words::quote(&temp.path().to_string_lossy()),
            remote_command_line(&["if".into(), "a b".into()])
        );
        assert_eq!(run_line(&line), ["ran", "a b"]);
    }

    #[test]
    fn sudo_runs_the_command_after_a_double_dash() {
        let command = vec!["-n".to_string(), "x".to_string()];
        assert_eq!(remote_argv(&command, true), ["sudo", "--", "-n", "x"]);
        assert_eq!(remote_argv(&command, false), ["-n", "x"]);
    }

    #[test]
    fn lines_get_the_prefix_and_end_with_a_newline() {
        assert_eq!(prefixed_line("mac1 | ", b"hello\n"), b"mac1 | hello\n");
        assert_eq!(prefixed_line("mac1 | ", b"partial"), b"mac1 | partial\n");
    }

    fn host(name: &str) -> RemoteHost {
        crate::remote::ad_hoc_host(name, std::env::temp_dir(), &[]).unwrap()
    }

    /// A stand-in `ssh` that runs the remote command line with the local
    /// shell, so the whole path from argv to output is exercised.
    #[cfg(unix)]
    fn fake_ssh(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let ssh = dir.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        ssh
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_each_hosts_exit_status_and_feeds_piped_stdin() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let ssh = fake_ssh(temp.path());
        let out = temp.path().join("out");
        let script = format!(
            "cat >> {}; exit $(printf %s \"$1\" | wc -c)",
            shell_words::quote(&out.to_string_lossy())
        );
        let hosts = [host("a"), host("bb")];
        for parallel in [false, true] {
            std::fs::write(&out, "")?;
            let options = ExecOptions {
                command: vec!["sh".into(), "-c".into(), script.clone(), "sh".into()]
                    .into_iter()
                    .chain(["xyz".to_string()])
                    .collect(),
                parallel,
                connect_timeout: 10,
                ..Default::default()
            };
            let shared = SharedStdin::new()?;
            shared.push(b"secret\n")?;
            shared.end();
            let outcomes = exec_with(&ssh, &hosts, &options, Input::Shared(shared)).await;
            assert_eq!(
                outcomes,
                [
                    HostOutcome {
                        name: "a".into(),
                        code: Some(3),
                        error: None,
                    },
                    HostOutcome {
                        name: "bb".into(),
                        code: Some(3),
                        error: None,
                    },
                ]
            );
            assert_eq!(std::fs::read_to_string(&out)?, "secret\nsecret\n");
        }
        Ok(())
    }

    #[test]
    fn a_failed_spool_is_reported_not_taken_for_the_end() -> Result<()> {
        let shared = SharedStdin::new()?;
        shared.push(b"part")?;
        shared.fail("disk full".into());
        shared.fail("later".into());
        assert_eq!(shared.error().as_deref(), Some("disk full"));
        assert!(shared.spool.progress.borrow().1);
        Ok(())
    }

    #[test]
    fn input_waits_for_every_host_being_fed() -> Result<()> {
        let shared = SharedStdin::new()?;
        let spool = &shared.spool;
        let wants_more = || spool.state.lock().unwrap().wants_more();
        assert!(!wants_more());
        let _a = Active::new(spool);
        let _b = Active::new(spool);
        let first = Waiting::new(spool, 0);
        assert!(!wants_more(), "one of two hosts is still behind");
        let second = Waiting::new(spool, 0);
        assert!(wants_more());
        // a chunk is published while both hosts are still counted as waiting
        // for the length before it: neither has taken it, so no more is read
        shared.push(b"chunk")?;
        assert!(!wants_more());
        drop(first);
        let _first = Waiting::new(spool, 5);
        assert!(!wants_more(), "the second host has not taken the chunk");
        drop(second);
        let _second = Waiting::new(spool, 5);
        assert!(wants_more());
        Ok(())
    }

    /// A host mise cannot start `ssh` for is reported, and the rest still run.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_host_that_cannot_start_does_not_stop_the_others() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let options = ExecOptions {
            command: vec!["true".into()],
            connect_timeout: 10,
            ..Default::default()
        };
        for parallel in [false, true] {
            let options = ExecOptions {
                parallel,
                ..options.clone()
            };
            let missing = temp.path().join("no-such-ssh");
            let outcomes =
                exec_with(&missing, &[host("a"), host("b")], &options, Input::Null).await;
            assert_eq!(outcomes.len(), 2);
            assert!(outcomes.iter().all(|o| o.error.is_some() && !o.success()));
        }
        Ok(())
    }

    #[test]
    fn ssh_overrides_ignore_bootstrap_only_settings() -> Result<()> {
        let mut host = host("a");
        host.mise_bin = Some(PathBuf::from("/nonexistent/mise"));
        host.source = PathBuf::from("/nonexistent/source");
        let overrides = SshOverrides {
            port: Some(2222),
            ssh_options: vec!["ProxyJump=bastion".into()],
            ..Default::default()
        };
        apply_ssh_overrides(&mut host, &overrides)?;
        assert_eq!(host.port, Some(2222));
        assert_eq!(host.ssh_options, ["ProxyJump=bastion"]);
        host.identity_file = Some(PathBuf::from("/nonexistent/key"));
        assert!(apply_ssh_overrides(&mut host, &SshOverrides::default()).is_err());
        Ok(())
    }

    /// Input that never ends holds up no host whose command does not read it.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_open_input_does_not_hold_up_a_finished_command() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let ssh = fake_ssh(temp.path());
        let shared = SharedStdin::new()?;
        shared.push(b"partial")?;
        let options = ExecOptions {
            command: vec!["true".into()],
            parallel: true,
            connect_timeout: 10,
            ..Default::default()
        };
        let outcomes = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            exec_with(
                &ssh,
                &[host("a"), host("b")],
                &options,
                Input::Shared(shared),
            ),
        )
        .await?;
        assert!(outcomes.iter().all(HostOutcome::success));
        Ok(())
    }
}
