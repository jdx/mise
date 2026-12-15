//! The SSH side of `mise run --on <host>`: a private workspace on one host that
//! task inputs are sent to, a mise that runs there, and the files it sends back.
//!
//! The connection, the staging directory and the way mise gets onto the host
//! are those of `mise bootstrap remote` ([`crate::remote`]). What differs is
//! what runs: the caller starts `mise run` on the host itself, with the command
//! line [`TaskHost::command`] returns, so that the task's output goes through
//! the same handling as a task that runs on this machine.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use eyre::{Context, Result, bail, eyre};

use crate::remote::{
    FORWARDED_SECRETS_SCRIPT, RemoteArtifactResolver, RemoteHost, SshSession,
    forwarded_secrets_file, normalize_arch, normalize_os, provision_mise, shell_quote,
    staging_creation_script, validate_staging_path,
};

/// An open workspace on a host. [`TaskHost::close`] removes it.
pub struct TaskHost {
    host: RemoteHost,
    ssh: PathBuf,
    connect_timeout: u16,
    /// Holds the OpenSSH control socket every command of the run shares.
    control_directory: Option<tempfile::TempDir>,
    staging: String,
    mise: String,
    os: String,
    arch: String,
}

/// One `mise run` on the host.
#[derive(Clone, Debug, Default)]
pub struct TaskCommand {
    /// The directory to run in, relative to the workspace, with `/` between
    /// its parts. Empty for the workspace itself.
    pub dir: String,
    /// The arguments of `mise`, starting with `run`
    pub args: Vec<String>,
    /// Variables the host's mise gets with this machine's values. They are
    /// sent in a file only the SSH user can read, never on a command line.
    pub env: Vec<(String, String)>,
    /// Variables that are unset on this machine and must be on the host too
    pub unset: Vec<String>,
    /// The config environments to load: the ones this machine loaded
    pub mise_env: Vec<String>,
}

impl TaskHost {
    /// Check the parts of `host` a task run uses, before anything connects.
    pub fn validate(host: &RemoteHost) -> Result<()> {
        host.validate_with_source(false)?;
        // `mise bootstrap remote` uploads the project before it looks for mise;
        // here mise is found first, in a workspace that is still empty.
        if let Some(remote_mise) = &host.remote_mise
            && remote_mise.contains('/')
            && !remote_mise.starts_with('/')
            && !remote_mise.starts_with("~/")
        {
            bail!(
                "remote_mise {remote_mise:?} is a path in the project, which is not on the host yet when mise is looked for; use an absolute path, a `~/` path or a command name"
            );
        }
        Ok(())
    }

    /// Connect to `host`, create its workspace and put mise there. A
    /// notification on `given_up` ends that early: the `ssh` that was waited
    /// for is ended, and the workspace is removed if it exists by then. A
    /// command the host runs without reading its input, such as a
    /// `bootstrap_command`, does not notice and is not looked for.
    pub async fn connect(
        host: RemoteHost,
        connect_timeout: u16,
        given_up: std::sync::Arc<tokio::sync::Notify>,
    ) -> Result<Self> {
        let ssh = mise_util::file::which_spawnable("ssh")
            .ok_or_else(|| eyre!("required command 'ssh' not found"))?;
        let control_directory = if cfg!(unix) {
            Some(
                tempfile::Builder::new()
                    .prefix("mise-ssh-")
                    .tempdir_in("/tmp")?,
            )
        } else {
            None
        };
        let mut this = Self {
            host,
            ssh,
            connect_timeout,
            control_directory,
            staging: String::new(),
            mise: String::new(),
            os: String::new(),
            arch: String::new(),
        };
        let name = this.host.name.clone();
        // dropping `open` ends the `ssh` it waits for
        let opened = tokio::select! {
            opened = this.open() => opened,
            () = given_up.notified() => {
                Err(eyre!("the run ended before remote host '{name}' was ready"))
            }
        };
        if let Err(err) = opened {
            this.close().await;
            return Err(err);
        }
        Ok(this)
    }

    async fn open(&mut self) -> Result<()> {
        // the first connection may ask for a passphrase or a new host key
        let staging = self
            .session(false)
            .output_async(&["sh", "-c", staging_creation_script()])
            .await?
            .trim()
            .to_string();
        validate_staging_path(&staging)?;
        self.staging = staging;
        let project = self.project();
        let session = self.session(true);
        session.output_async(&["mkdir", "-p", &project]).await?;
        let platform = session
            .output_async(&["sh", "-c", "uname -s && uname -m"])
            .await?;
        let mut lines = platform.lines();
        let os = normalize_os(lines.next().unwrap_or_default());
        let arch = normalize_arch(lines.next().unwrap_or_default());
        if os.is_empty() || arch.is_empty() {
            bail!(
                "could not tell which platform remote host '{}' runs: `uname` printed {platform:?}",
                self.host.name
            );
        }
        let artifacts = tokio::sync::Mutex::new(RemoteArtifactResolver::default());
        let mise = provision_mise(&session, &self.staging, &project, false, &artifacts)
            .await?
            .path;
        self.mise = mise;
        self.os = os;
        self.arch = arch;
        Ok(())
    }

    fn session(&self, batch_mode: bool) -> SshSession<'_> {
        SshSession {
            ssh: self.ssh.clone(),
            host: &self.host,
            relay: false,
            connect_timeout: self.connect_timeout,
            control_path: self
                .control_directory
                .as_ref()
                .map(|directory| directory.path().join("control")),
            quiet: false,
            prefix: None,
            batch_mode,
        }
    }

    /// The host's inventory name, or the destination it was given as.
    pub fn name(&self) -> &str {
        &self.host.name
    }

    /// The workspace directory on the host.
    pub fn project(&self) -> String {
        format!("{}/project", self.staging)
    }

    /// The host's operating system and architecture, as `os-arch`.
    pub fn platform(&self) -> String {
        format!("{}-{}", self.os, self.arch)
    }

    /// Whether the host runs the operating system and architecture mise runs
    /// on here, so that what a task builds there is what it would build here.
    pub fn same_platform(&self) -> bool {
        self.os == normalize_os(std::env::consts::OS)
            && self.arch == normalize_arch(std::env::consts::ARCH)
    }

    /// Extract the gzipped tar `archive` into the workspace.
    pub async fn upload(&self, archive: &Path) -> Result<()> {
        let project = self.project();
        self.session(true)
            .status_with_stdin_async(&["tar", "-xzf", "-", "-C", &project], File::open(archive)?)
            .await
    }

    /// Remove `paths`, which are relative to the workspace, from it: files
    /// that this machine sent and no longer has.
    pub async fn remove(&self, paths: &[String]) -> Result<()> {
        let project = self.project();
        let session = self.session(true);
        for paths in paths.chunks(200) {
            let mut argv = vec!["sh", "-c", REMOVE_SCRIPT, "sh", project.as_str()];
            argv.extend(
                paths
                    .iter()
                    .map(String::as_str)
                    .filter(|path| !path.is_empty()),
            );
            session.output_async(&argv).await?;
        }
        Ok(())
    }

    /// A path in the staging directory, outside the workspace, for a file
    /// that `mise run` on the host writes and [`Self::download`] fetches.
    pub fn scratch_path(&self, name: &str) -> Result<String> {
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            bail!("invalid remote scratch file name: {name:?}");
        }
        Ok(format!("{}/{name}", self.staging))
    }

    /// The `ssh` command line that runs `command` on the host. Its stdout and
    /// stderr are the task's, and its exit status is the status of `mise run`
    /// there. Uploads `command.env` first when it holds anything; `id` keeps
    /// the files of commands that run at the same time apart.
    pub async fn command(&self, id: &str, command: &TaskCommand) -> Result<(PathBuf, Vec<String>)> {
        let project = self.project();
        let mut argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            RECORD_PID_SCRIPT.to_string(),
            "sh".to_string(),
            self.scratch_path(&format!("pid-{id}"))?,
            "env".to_string(),
        ];
        // `env` only takes -u before NAME=VALUE words
        for name in &command.unset {
            validate_env_name(name)?;
            argv.extend(["-u".to_string(), name.clone()]);
        }
        argv.extend([
            // The environments this machine loaded, so the host reads the same config
            // files. An empty value selects none, whatever the host's own miserc says.
            format!("MISE_ENV={}", command.mise_env.join(",")),
            // the workspace holds what this machine sent, which it trusts
            format!("MISE_TRUSTED_CONFIG_PATHS={project}"),
            // the staging directory sits in the host's shared /tmp, so config
            // search stops there
            format!("MISE_CEILING_PATHS={}", self.staging),
            // what a run records about this workspace (freshness, `[deps]` state)
            // is worth nothing once the workspace is gone, so it goes with it
            format!("MISE_STATE_DIR={}/state", self.staging),
            "MISE_EXPERIMENTAL=1".to_string(),
            // this machine already asked what the task asks before it runs
            "MISE_YES=1".to_string(),
        ]);
        if !command.env.is_empty() {
            for (name, _) in &command.env {
                validate_env_name(name)?;
            }
            let file = self.scratch_path(&format!("env-{id}"))?;
            self.upload_private(&file, forwarded_secrets_file(&command.env))
                .await
                .wrap_err_with(|| {
                    format!("failed to send the task's environment to {}", self.name())
                })?;
            // read and removed before mise starts, so only its environment
            // holds the values
            argv.extend([
                "sh".to_string(),
                "-c".to_string(),
                FORWARDED_SECRETS_SCRIPT.to_string(),
                "sh".to_string(),
                file,
            ]);
        }
        let dir = if command.dir.is_empty() {
            project
        } else {
            format!("{project}/{}", command.dir)
        };
        argv.extend([self.mise.clone(), "--cd".to_string(), dir]);
        argv.extend(command.args.iter().cloned());
        let argv = argv.iter().map(String::as_str).collect::<Vec<_>>();
        Ok((self.ssh.clone(), self.session(true).args(false, &argv)))
    }

    /// Write `contents` to `remote`, readable by the SSH user alone, through
    /// SSH's standard input.
    async fn upload_private(&self, remote: &str, contents: String) -> Result<()> {
        use std::io::Write as _;
        // a file of its own, readable by this user alone, and gone with the call
        let mut local = tempfile::NamedTempFile::new()?;
        local.write_all(contents.as_bytes())?;
        local.flush()?;
        let script = format!(
            "umask 077 && rm -f -- {file} && cat > {file}",
            file = shell_quote(remote)
        );
        self.session(true)
            .status_with_stdin_async(&["sh", "-c", &script], local.reopen()?)
            .await
    }

    /// Copy the file `remote` on the host to `local`.
    pub async fn download(&self, remote: &str, local: &Path) -> Result<()> {
        let session = self.session(true);
        let args = session.args(false, &["cat", "--", remote]);
        debug!("$ {} {}", self.ssh.display(), shell_words::join(&args));
        let mut child = tokio::process::Command::new(&self.ssh)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(File::create(local)?))
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stderr = child.stderr.take().expect("piped stderr");
        let (stderr, status) = tokio::join!(read_some(stderr), child.wait());
        let status = status?;
        if !status.success() {
            bail!(
                "could not fetch {remote} from remote host '{}' ({status}): {}",
                self.name(),
                stderr.trim()
            );
        }
        Ok(())
    }

    /// End what still runs on the host of the task with the job `id`, or of every
    /// task, with the processes they started. A run that timed out or was
    /// interrupted ended its `ssh`, which a task without a terminal does not
    /// notice. A host without `ps` keeps the task until it next writes output.
    pub async fn stop(&self, id: Option<&str>) {
        if self.staging.is_empty() {
            return;
        }
        let session = self.session(true);
        let mut stop = vec!["sh", "-c", STOP_SCRIPT, "sh", &self.staging, STOP_GRACE];
        stop.extend(id);
        let stop = session.output_async(&stop);
        match tokio::time::timeout(Duration::from_secs(15), stop).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => warn!(
                "could not stop every process the tasks started on {}: {error:#}",
                self.host.name
            ),
            Err(_) => warn!(
                "timed out stopping what the tasks started on {}; some of it may still run there",
                self.host.name
            ),
        }
    }

    /// Remove the workspace and end the connection. Failures only warn: the
    /// tasks have already ended one way or the other.
    pub async fn close(&self) {
        let session = self.session(true);
        if !self.staging.is_empty() {
            self.stop(None).await;
            let mut cleanup = Err(eyre!("remote cleanup not attempted"));
            for _ in 0..2 {
                cleanup = session.cleanup(&self.staging).await;
                if cleanup.is_ok() {
                    break;
                }
            }
            if let Err(error) = cleanup {
                warn!(
                    "failed to clean remote staging on {}: {}: {error:#}",
                    self.host.name, self.staging
                );
            }
        }
        session.close().await;
    }
}

/// Writes the process id to the file `$1`, then becomes the command that
/// follows, so the id is that of the `mise run` on the host.
const RECORD_PID_SCRIPT: &str = r#"echo "$$" >"$1" && shift && exec "$@""#;

/// Ends every `mise run` that [`RECORD_PID_SCRIPT`] recorded under the staging
/// directory `$1` and that still runs, with the processes they started; with a
/// job id as `$3`, only the one of that job. mise
/// ends only the task's own process when it is told to stop, so the script
/// signals the whole of each tree, all of them before it waits for any. What
/// is left after `$2` tenths of a second is killed, and the script fails when
/// some of that outlives even that. A process id whose command does not name
/// the workspace belongs to something else by now and is left alone, and so
/// is a process that has ended and only waits for its parent to notice.
/// Processes are known by their id and start time together, so an id that
/// went to a new process during the wait is not killed. A `ps` without
/// `lstart` leaves it at the first signal.
const STOP_SCRIPT: &str = r#"staging=$1
roots=
for f in "$staging"/pid-${3:-*}; do
  test -f "$f" || continue
  p=$(cat "$f")
  case "$p" in '' | *[!0-9]*) continue ;; esac
  case "$(ps -o args= -p "$p" 2>/dev/null)" in
  *"$staging/project"*) roots="$roots $p" ;;
  esac
done
test -n "$roots" || exit 0
tree=$(ps -A -o pid= -o ppid= | awk -v roots="$roots" '
  BEGIN { n = split(roots, root, " "); for (i = 1; i <= n; i++) keep[root[i]] = 1 }
  { parent[$1] = $2 }
  END {
    do {
      added = 0
      for (pid in parent) if (!(pid in keep) && (parent[pid] in keep)) { keep[pid] = 1; added = 1 }
    } while (added)
    for (pid in keep) printf "%s ", pid
  }')
test -n "$tree" || tree=$roots
list=$(echo $tree | tr ' ' ',')
running() {
  ps -o pid= -o stat= -o lstart= -p "$list" 2>/dev/null | awk '$2 !~ /^Z/ { $2 = ""; print }'
}
running >"$staging/stopping-${3:-all}"
kill -TERM $tree 2>/dev/null
left() {
  running | grep -Fxf "$staging/stopping-${3:-all}" | awk '{ printf "%s ", $1 }'
}
pause() {
  if sleep 0.1 2>/dev/null; then i=$((i + 1)); else sleep 1 && i=$((i + 10)); fi
}
i=0
while pids=$(left) && test -n "$pids" && test "$i" -lt "$2"; do pause; done
test -n "$pids" || exit 0
kill -KILL $pids 2>/dev/null
pause
pids=$(left)
test -z "$pids" && exit 0
echo "still running: $pids" >&2
exit 1"#;

/// How long [`STOP_SCRIPT`] lets the tasks end by themselves, in tenths of a
/// second.
const STOP_GRACE: &str = "50";

/// Removes the paths after `$1` from the directory `$1`.
const REMOVE_SCRIPT: &str = r#"cd "$1" && shift && rm -rf -- "$@""#;

/// Up to 64 KiB of what a failed transfer wrote to stderr, for its error.
async fn read_some(reader: impl tokio::io::AsyncRead + Unpin) -> String {
    use tokio::io::AsyncReadExt as _;
    let mut buf = Vec::new();
    let _ = reader.take(64 * 1024).read_to_end(&mut buf).await;
    String::from_utf8_lossy(&buf).into_owned()
}

/// A name the host's `sh` can export, and `env -u` can take as one word.
fn validate_env_name(name: &str) -> Result<()> {
    let mut bytes = name.bytes();
    let plain = bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    // the script that reads the file keeps its text in this variable
    if !plain || name == "__mise_forwarded_secrets" {
        bail!("the environment variable {name:?} cannot be sent to a remote host");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_variable_names_are_sent() {
        for name in ["NODE_ENV", "_x", "a1"] {
            validate_env_name(name).unwrap();
        }
        for name in ["", "1A", "A-B", "A B", "A=B", "__mise_forwarded_secrets"] {
            assert!(validate_env_name(name).is_err(), "{name:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_stop_script_ends_only_what_runs_in_its_workspace() {
        use std::process::Command;

        if mise_util::file::which_spawnable("ps").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().to_str().unwrap();
        // Waits on its stdin. Its last argument stands in for the workspace in the
        // command line of a `mise run` on a host.
        let waiting = |script: &str, argument: String| {
            Command::new("sh")
                .args(["-c", script, "sh", &argument])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        };
        // Two tasks that each started a child first, as a task does. One of the
        // children does not end when it is asked to.
        let asked = waiting("sleep 300 & read line", format!("{staging}/project"));
        let deaf = waiting(
            "(trap '' TERM; exec sleep 300) & read line",
            format!("{staging}/project"),
        );
        let mut other = waiting("read line", "elsewhere/project".to_string());
        std::fs::write(dir.path().join("pid-1"), format!("{}\n", asked.id())).unwrap();
        std::fs::write(dir.path().join("pid-2"), format!("{}\n", deaf.id())).unwrap();
        // a process id that something else got since the task ended
        std::fs::write(dir.path().join("pid-3"), format!("{}\n", other.id())).unwrap();
        std::fs::write(dir.path().join("pid-4"), "1; echo no\n").unwrap();

        // The tasks are children of this test, which does not look at them while
        // the script runs: it must not wait for a process that has ended.
        let stop = |job: &[&str]| {
            let stopped = Command::new("sh")
                .args(["-c", STOP_SCRIPT, "sh", staging, "1"])
                .args(job)
                .output()
                .unwrap();
            assert!(stopped.status.success(), "{stopped:?}");
        };
        // one job alone, as before the task is tried again
        let mut deaf = deaf;
        stop(&["1"]);
        // their stdout closes once the children they started have ended too
        assert!(!asked.wait_with_output().unwrap().status.success());
        assert!(deaf.try_wait().unwrap().is_none());
        stop(&[]);
        assert!(!deaf.wait_with_output().unwrap().status.success());
        assert!(other.try_wait().unwrap().is_none());
        other.kill().unwrap();
        other.wait().unwrap();
    }
}
