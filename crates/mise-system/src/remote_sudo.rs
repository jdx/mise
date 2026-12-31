//! Answering sudo on remote hosts from the controlling machine.
//!
//! sudo remembers a password per terminal session by default, and mise runs
//! hooks and task commands in sessions of their own, so a `sudo -v` at the
//! start of a run does not stop later prompts. Instead, for a host whose sudo
//! needs a password, the controller gets the password once, before any change
//! on that host ([`prepare`]), checks it there with `sudo -k -S -v`, and
//! keeps it in memory for the run.
//!
//! During the run, the staged bootstrap finds a `sudo` wrapper first on PATH
//! that adds `-A`, and `SUDO_ASKPASS` names a helper that reads the password
//! from a socket SSH forwards back to the controller ([`PasswordServer`]). The
//! socket sits in the host's private staging directory, so only the bootstrap's
//! own account (and root) can reach it. The password never appears in argv,
//! in the environment, in logs, or on the host's disk.

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::process::Stdio;

use jdx_err::{Result, bail, err};
#[cfg(unix)]
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use zeroize::Zeroizing;

/// Where the controller gets a host's sudo password.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasswordSource {
    /// Ask on this terminal, once per host that needs it
    Prompt,
    /// Run this shell command on the controller; its stdout is the password.
    /// It sees `MISE_REMOTE_HOST` (the inventory name) and
    /// `MISE_REMOTE_DESTINATION` (`[user@]host`).
    Command(String),
}

pub type Password = Zeroizing<String>;

/// The longest password accepted from a source or served to a host.
const MAX_PASSWORD: usize = 4096;
/// Wrong passwords accepted before giving up on a host, when prompting.
const PROMPT_ATTEMPTS: usize = 3;

/// What a host's sudo needs, as [`prepare`] found it.
#[derive(Debug)]
pub enum Access {
    /// sudo runs without a password (NOPASSWD, or no sudo on the host)
    NoPassword,
    /// The checked password, to answer the host's sudo with during the run
    Password(Password),
}

/// The checks [`prepare`] runs on a host. A trait so the controller's logic
/// can be tested without SSH.
pub trait SudoProbe {
    /// Whether `sudo -k -n -v` succeeds: no password needed
    fn passwordless(&self) -> impl Future<Output = Result<bool>>;
    /// Whether `sudo -k -S -v` accepts `password`
    fn accepts(&self, password: &str) -> impl Future<Output = Result<bool>>;
}

/// Find out what `host` needs for sudo, and get and check its password if it
/// needs one. Runs before any change on the host; an error means the host must
/// not start.
pub async fn prepare(
    probe: &impl SudoProbe,
    host: &str,
    destination: &str,
    source: &PasswordSource,
    attended: bool,
) -> Result<Access> {
    if probe.passwordless().await? {
        return Ok(Access::NoPassword);
    }
    let attempts = match source {
        PasswordSource::Prompt => {
            if !attended {
                bail!(
                    "sudo on {host} needs a password and there is no terminal to ask for it; \
                     pass --sudo-askpass COMMAND, or allow the commands with NOPASSWD"
                );
            }
            PROMPT_ATTEMPTS
        }
        // a command gives the same answer again; asking twice would not help
        PasswordSource::Command(_) => 1,
    };
    for attempt in 1..=attempts {
        let password = match source {
            PasswordSource::Prompt => prompt(host)?,
            PasswordSource::Command(command) => askpass_command(command, host, destination).await?,
        };
        if probe.accepts(&password).await? {
            return Ok(Access::Password(password));
        }
        if attempt < attempts {
            warn!("sudo on {host} rejected the password; try again");
        }
    }
    match source {
        PasswordSource::Prompt => bail!("sudo on {host} rejected the password"),
        PasswordSource::Command(_) => {
            bail!("sudo on {host} rejected the password from --sudo-askpass")
        }
    }
}

fn prompt(host: &str) -> Result<Password> {
    if mise_util::env::prompts_disabled() {
        bail!("sudo on {host} needs a password, but `prompt` is disabled");
    }
    let _pause = mise_ui::multi_progress_report::MultiProgressReport::try_get()
        .map(|report| report.pause_progress());
    match demand::Input::new(format!("sudo password on {host}"))
        .password(true)
        .theme(&mise_ui::theme::get_theme())
        .run()
    {
        Ok(password) => Ok(Zeroizing::new(password)),
        // Ctrl-C at the prompt ends the run, not just this host
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
            Err(mise_util::exit::request(130))
        }
        Err(error) => Err(error.into()),
    }
}

async fn askpass_command(command: &str, host: &str, destination: &str) -> Result<Password> {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _};
    let failed = |error: std::io::Error| err!("failed to run --sudo-askpass for {host}: {error}");
    let mut child = tokio::process::Command::new("sh")
        .args(["-c", command])
        .env("MISE_REMOTE_HOST", host)
        .env("MISE_REMOTE_DESTINATION", destination)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(failed)?;
    let mut reader = tokio::io::BufReader::new(child.stdout.take().expect("piped stdout"));
    // keep only the first line, and at most one byte past the longest
    // password; the rest is read and dropped, so the command can finish
    let mut stdout = Zeroizing::new(Vec::new());
    (&mut reader)
        .take(MAX_PASSWORD as u64 + 2)
        .read_until(b'\n', &mut stdout)
        .await
        .map_err(failed)?;
    tokio::io::copy(&mut reader, &mut tokio::io::sink())
        .await
        .map_err(failed)?;
    let status = child.wait().await.map_err(failed)?;
    if !status.success() {
        bail!("--sudo-askpass failed for {host} with {status}");
    }
    password_from_output(&stdout).ok_or_else(|| {
        err!("--sudo-askpass gave {host} no usable password (empty, not UTF-8, or too long)")
    })
}

/// The password in an askpass command's stdout: up to the first newline, like
/// sudo's own askpass.
fn password_from_output(stdout: &[u8]) -> Option<Password> {
    let line = stdout
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.is_empty() || line.len() > MAX_PASSWORD {
        return None;
    }
    std::str::from_utf8(line)
        .ok()
        .map(|password| Zeroizing::new(password.to_string()))
}

/// The remote shell command that checks a password given on stdin. `-v`
/// checks the account's credentials without authorizing any one command, as
/// sudoers rules differ per command; `-k` ignores a cached credential, so the
/// password itself is checked, and the empty prompt keeps sudo from writing
/// one.
pub const CHECK_PASSWORD_ARGV: &[&str] = &["sudo", "-k", "-S", "-p", "", "-v"];
/// The remote command that succeeds when sudo needs no password. With
/// sudoers' default `verifypw=all`, `sudo -n -v` succeeds only when every rule
/// for the account is `NOPASSWD`, so a host where some command the run needs
/// still asks for one is not taken for passwordless; `-k` keeps a cached
/// credential, which runs in other sessions would not see, from passing for
/// that. A host that sets `verifypw=any` or `never` can still pass with mixed
/// rules, and then a sudo that needs a password fails in the run.
pub const PASSWORDLESS_SCRIPT: &str =
    "command -v sudo >/dev/null 2>&1 || exit 0; sudo -k -n -v </dev/null >/dev/null 2>&1";
/// Prints the host's sudo and PATH, for the wrapper.
pub const LOCATE_SCRIPT: &str = "command -v sudo || exit 0; printf '%s\\n' \"$PATH\"";

/// The input for [`CHECK_PASSWORD_ARGV`].
pub fn password_input(password: &str) -> Password {
    Zeroizing::new(format!("{password}\n"))
}

/// What the run on a host needs to answer sudo: the files to write into its
/// staging directory and the environment for the bootstrap.
#[derive(Debug, PartialEq, Eq)]
pub struct RemoteSetup {
    /// The directory the wrapper and the helper go in
    pub directory: String,
    /// The forwarded socket the helper reads the password from
    pub socket: String,
    /// The setup script: writes the wrapper and helper, private to the account
    pub script: String,
    /// `NAME=VALUE` words for `env` in front of the bootstrap
    pub env: Vec<String>,
}

/// Build the remote setup for a host whose sudo is at `sudo` (an absolute
/// path) and whose PATH is `path`, with `mise` the staged mise command.
pub fn remote_setup(staging: &str, mise: &str, sudo: &str, path: &str) -> Result<RemoteSetup> {
    if !sudo.starts_with('/') || sudo.contains(['\n', '\r', '\0']) {
        bail!("unexpected sudo path on the host: {sudo:?}");
    }
    if path.contains(['\n', '\r', '\0']) {
        bail!("unexpected PATH on the host");
    }
    let directory = format!("{staging}/sudo");
    let socket = format!("{staging}/sudo.sock");
    let wrapper = wrapper_script(sudo);
    let askpass = format!(
        "#!/bin/sh\nexec {} ssh --sudo-askpass {}\n",
        shell_quote(mise),
        shell_quote(&socket)
    );
    let dir = shell_quote(&directory);
    let script = format!(
        "set -eu\numask 077\nmkdir {dir}\ncat > {dir}/sudo <<'MISE_SUDO_EOF'\n{wrapper}MISE_SUDO_EOF\ncat > {dir}/askpass <<'MISE_SUDO_EOF'\n{askpass}MISE_SUDO_EOF\nchmod 700 {dir}/sudo {dir}/askpass\n"
    );
    let path = if path.is_empty() {
        directory.clone()
    } else {
        format!("{directory}:{path}")
    };
    Ok(RemoteSetup {
        env: vec![
            format!("PATH={path}"),
            format!("SUDO_ASKPASS={directory}/askpass"),
        ],
        directory,
        socket,
        script,
    })
}

/// The body of the `sudo` wrapper, after the line that sets `sudo`. It adds
/// `-A` and drops `-n` (`--non-interactive`) from sudo's own options, since
/// sudo refuses askpass with `-n` and this run has a checked password to
/// answer with. Options after the command, or after `--`, are the command's
/// and stay as they are.
const WRAPPER_BODY: &str = r#"opts=1 value=0 stdin=0 n=$#
while [ "$n" -gt 0 ]; do
  a=$1
  shift
  n=$((n - 1))
  if [ "$value" = 1 ]; then
    value=0
  elif [ "$opts" = 1 ]; then
    case $a in
      --) opts=0 ;;
      -n | --non-interactive) continue ;;
      -S | --stdin) stdin=1 ;;
      --close-from | --chdir | --group | --prompt | --chroot | --role | --command-timeout | --type | --other-user | --user) value=1 ;;
      --*) ;;
      -?*)
        # short options: only the ones before the first that takes a value
        # are flags, and a value-taking last letter reads the next word
        pre=${a%%[CDgpRrTtUu]*}
        rest=${a#"$pre"}
        case $rest in ?) value=1 ;; esac
        case $pre in *S*) stdin=1 ;; esac
        pre=$(printf '%s' "$pre" | tr -d n)
        a=$pre$rest
        [ "$a" = - ] && continue
        ;;
      *) opts=0 ;;
    esac
  fi
  set -- "$@" "$a"
done
# a caller that gives the password on stdin keeps doing so: sudo refuses -A
# with -S
if [ "$stdin" = 1 ]; then
  exec "$sudo" "$@"
fi
exec "$sudo" -A "$@"
"#;

/// The `sudo` wrapper that goes first on the host's PATH for the run.
fn wrapper_script(sudo: &str) -> String {
    format!("#!/bin/sh\nsudo={}\n{WRAPPER_BODY}", shell_quote(sudo))
}

fn shell_quote(value: &str) -> String {
    shell_words::quote(value).into_owned()
}

/// Serves one host's sudo password on a private local socket for the length
/// of the run. SSH forwards the host's staging socket to it.
#[cfg(unix)]
pub struct PasswordServer {
    directory: tempfile::TempDir,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl PasswordServer {
    pub fn start(host: &str, password: Password) -> Result<Self> {
        // socket paths have a small length limit, which TMPDIR can exceed;
        // the directory is created private to this account
        let directory = tempfile::Builder::new()
            .prefix("mise-sudo-")
            .tempdir_in("/tmp")?;
        let listener = tokio::net::UnixListener::bind(directory.path().join("sudo.sock"))?;
        let host = host.to_string();
        let task = tokio::spawn(async move {
            let mut answered = 0_usize;
            while let Ok((mut stream, _)) = listener.accept().await {
                answered += 1;
                debug!("answering sudo on {host} ({answered})");
                let reply = password_input(&password);
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        Ok(Self { directory, task })
    }

    pub fn socket(&self) -> PathBuf {
        self.directory.path().join("sudo.sock")
    }
}

#[cfg(unix)]
impl Drop for PasswordServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The helper `SUDO_ASKPASS` runs on the host: print the password the
/// controller serves on `socket`.
#[cfg(unix)]
pub async fn askpass(socket: &Path) -> Result<()> {
    let mut stream = tokio::net::UnixStream::connect(socket)
        .await
        .map_err(|error| err!("the controlling mise is not answering sudo: {error}"))?;
    let mut reply = Zeroizing::new(Vec::new());
    (&mut stream)
        .take(MAX_PASSWORD as u64 + 2)
        .read_to_end(&mut reply)
        .await?;
    if reply.is_empty() || reply.len() > MAX_PASSWORD + 1 {
        bail!("the controlling mise gave no usable password");
    }
    let mut stdout = tokio::io::stdout();
    let written = async {
        stdout.write_all(&reply).await?;
        stdout.flush().await
    };
    written.await.map_err(mise_util::output::mark_closed)?;
    Ok(())
}

#[cfg(not(unix))]
pub async fn askpass(_socket: &Path) -> Result<()> {
    bail!("the sudo askpass helper runs only on Linux and macOS")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct FakeHost {
        passwordless: bool,
        password: &'static str,
        tried: RefCell<Vec<String>>,
    }

    impl SudoProbe for FakeHost {
        async fn passwordless(&self) -> Result<bool> {
            Ok(self.passwordless)
        }
        async fn accepts(&self, password: &str) -> Result<bool> {
            self.tried.borrow_mut().push(password.to_string());
            Ok(password == self.password)
        }
    }

    fn host(passwordless: bool) -> FakeHost {
        FakeHost {
            passwordless,
            password: "hunter2",
            tried: RefCell::new(vec![]),
        }
    }

    #[tokio::test]
    async fn passwordless_hosts_are_never_asked() {
        let host = host(true);
        // no terminal and no command: still fine, nothing to ask
        let access = prepare(&host, "m1", "m1", &PasswordSource::Prompt, false)
            .await
            .unwrap();
        assert!(matches!(access, Access::NoPassword));
        assert!(host.tried.borrow().is_empty());
    }

    #[tokio::test]
    async fn without_a_terminal_a_prompt_fails_before_any_change() {
        let host = host(false);
        let error = prepare(&host, "m1", "m1", &PasswordSource::Prompt, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("sudo on m1 needs a password"), "{error}");
        assert!(error.contains("--sudo-askpass"), "{error}");
        assert!(host.tried.borrow().is_empty());
    }

    // --sudo-askpass runs `sh -c`, which only Unix controllers use
    #[cfg(unix)]
    #[tokio::test]
    async fn askpass_command_gets_the_host_and_is_checked() {
        let host = host(false);
        let source = PasswordSource::Command(
            r#"test "$MISE_REMOTE_HOST" = m1 && test "$MISE_REMOTE_DESTINATION" = admin@m1 && echo hunter2"#
                .to_string(),
        );
        let access = prepare(&host, "m1", "admin@m1", &source, false)
            .await
            .unwrap();
        assert!(matches!(access, Access::Password(password) if *password == "hunter2"));
        assert_eq!(*host.tried.borrow(), ["hunter2"]);
    }

    // --sudo-askpass runs `sh -c`, which only Unix controllers use
    #[cfg(unix)]
    #[tokio::test]
    async fn a_wrong_askpass_password_is_tried_once() {
        let host = host(false);
        let source = PasswordSource::Command("echo wrong".to_string());
        let error = prepare(&host, "m1", "m1", &source, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("rejected the password"), "{error}");
        assert_eq!(host.tried.borrow().len(), 1);
    }

    // --sudo-askpass runs `sh -c`, which only Unix controllers use
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_askpass_command_is_an_error() {
        let host = host(false);
        let source = PasswordSource::Command("exit 3".to_string());
        let error = prepare(&host, "m1", "m1", &source, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("--sudo-askpass failed for m1"), "{error}");
    }

    #[test]
    fn askpass_output_is_its_first_line() {
        assert_eq!(
            password_from_output(b"hunter2\n")
                .as_deref()
                .map(String::as_str),
            Some("hunter2")
        );
        assert_eq!(
            password_from_output(b"hunter2\r\nrest")
                .as_deref()
                .map(String::as_str),
            Some("hunter2")
        );
        assert!(password_from_output(b"").is_none());
        assert!(password_from_output(b"\n").is_none());
        assert!(password_from_output(&vec![b'a'; MAX_PASSWORD + 1]).is_none());
    }

    #[test]
    fn remote_setup_puts_the_wrapper_first_and_keeps_the_password_out() {
        let setup = remote_setup(
            "/tmp/mise-bootstrap.abc",
            "/tmp/mise-bootstrap.abc/mise",
            "/usr/bin/sudo",
            "/usr/bin:/bin",
        )
        .unwrap();
        assert_eq!(setup.directory, "/tmp/mise-bootstrap.abc/sudo");
        assert_eq!(setup.socket, "/tmp/mise-bootstrap.abc/sudo.sock");
        assert_eq!(
            setup.env,
            [
                "PATH=/tmp/mise-bootstrap.abc/sudo:/usr/bin:/bin",
                "SUDO_ASKPASS=/tmp/mise-bootstrap.abc/sudo/askpass",
            ]
        );
        assert!(setup.script.contains("sudo=/usr/bin/sudo\n"));
        assert!(setup.script.contains("exec \"$sudo\" -A \"$@\""));
        assert!(setup.script.contains(
            "exec /tmp/mise-bootstrap.abc/mise ssh --sudo-askpass /tmp/mise-bootstrap.abc/sudo.sock"
        ));
        assert!(setup.script.contains("umask 077"));
    }

    #[cfg(unix)]
    #[test]
    fn the_wrapper_adds_askpass_and_drops_non_interactive() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // a fake sudo that prints each argument on a line
        let fake = dir.path().join("fake-sudo");
        std::fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        let wrapper = dir.path().join("sudo");
        std::fs::write(&wrapper, wrapper_script(fake.to_str().unwrap())).unwrap();
        for path in [&fake, &wrapper] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let run = |args: &[&str]| {
            let output = std::process::Command::new(&wrapper)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(run(&["-n", "true"]), ["-A", "true"]);
        assert_eq!(run(&["--non-interactive", "true"]), ["-A", "true"]);
        assert_eq!(run(&["-nE", "true"]), ["-A", "-E", "true"]);
        assert_eq!(run(&["-nu", "root", "id"]), ["-A", "-u", "root", "id"]);
        assert_eq!(run(&["-u", "-n", "id"]), ["-A", "-u", "-n", "id"]);
        assert_eq!(run(&["-unobody", "-n", "id"]), ["-A", "-unobody", "id"]);
        assert_eq!(
            run(&["--user", "n", "-n", "id"]),
            ["-A", "--user", "n", "id"]
        );
        // the command's own -n stays
        assert_eq!(run(&["echo", "-n", "x"]), ["-A", "echo", "-n", "x"]);
        assert_eq!(run(&["--", "-n"]), ["-A", "--", "-n"]);
        assert_eq!(run(&["a b", ""]), ["-A", "a b", ""]);
        // a caller that answers on stdin gets no -A
        assert_eq!(run(&["-S", "-p", "", "id"]), ["-S", "-p", "", "id"]);
        assert_eq!(run(&["-kS", "id"]), ["-kS", "id"]);
        assert_eq!(run(&["--stdin", "-n", "id"]), ["--stdin", "id"]);
        assert_eq!(run(&["echo", "-S"]), ["-A", "echo", "-S"]);
    }

    #[test]
    fn remote_setup_refuses_odd_sudo_paths() {
        assert!(remote_setup("/tmp/s", "mise", "sudo", "/bin").is_err());
        assert!(remote_setup("/tmp/s", "mise", "/usr/bin/sudo\n", "/bin").is_err());
        assert!(remote_setup("/tmp/s", "mise", "/usr/bin/sudo", "/bin\nx").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_server_answers_each_request() {
        let server = PasswordServer::start("m1", Zeroizing::new("hunter2".to_string())).unwrap();
        for _ in 0..2 {
            let mut stream = tokio::net::UnixStream::connect(server.socket())
                .await
                .unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).await.unwrap();
            assert_eq!(reply, "hunter2\n");
        }
    }
}
