//! `[bootstrap.ssh.hardware_keys]`: one SSH key per user that this machine's
//! hardware holds: the Secure Enclave on macOS, the TPM on Linux.
//!
//! The key belongs to the declared account, so everything about it runs as
//! that account, with its files, groups and, on macOS, its login session. For
//! an account other than the one running mise, a root helper
//! (`mise bootstrap __ssh-hardware-key`) becomes the account before it does
//! anything else. Root never writes into the account's home, and the account
//! does not need to be able to run the mise executable.
//!
//! mise only ever adds: a key is made in a temporary directory and linked to
//! its name, which fails when that name is taken. Anything there that is not
//! this machine's key is reported and left alone.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use jdx_err::{Result, WrapErr, bail};
use mise_util::file::display_path;
use serde::{Deserialize, Serialize};

#[cfg(any(unix, test))]
use super::AuthorizedKey;
use super::{HardwareKeyTomlConfig, SshRequests, lookup_account};
use crate::resources::{ResourceAction, ResourceId, ResourceOrigin, ResourcePlan};

#[cfg(any(target_os = "macos", test))]
mod secure_enclave;
#[cfg(all(unix, not(target_os = "macos")))]
mod tpm;

#[cfg(target_os = "macos")]
use secure_enclave as hardware;
#[cfg(all(unix, not(target_os = "macos")))]
use tpm as hardware;

/// Names in `~/.ssh` that ssh or sshd read as something else.
const RESERVED_NAMES: &[&str] = &[
    "authorized_keys",
    "authorized_keys2",
    "config",
    "environment",
    "known_hosts",
    "known_hosts2",
    "rc",
];

/// What the account's hardware and `~/.ssh` hold for one declared key.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
enum KeyState {
    /// The key and its files are there. `public_key` is its `.pub` line.
    Present { public_key: String },
    /// There is no key yet. `obstacle` is why creating one would fail now.
    Missing { obstacle: Option<String> },
    /// The hardware holds the key, but files that point to it are gone.
    Incomplete { missing: String },
    /// Something is in the way that mise does not touch.
    Blocked { reason: String },
    /// mise could not look.
    Unknown { reason: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Inspect,
    Create,
}

#[derive(Clone, Debug)]
pub struct HardwareKeyRequest {
    pub user: String,
    name: String,
    home: PathBuf,
    /// The user does not exist yet: `[bootstrap.users]` creates it in this
    /// run, which a dry run does not do.
    pending: bool,
    state: KeyState,
    origin: ResourceOrigin,
}

impl HardwareKeyRequest {
    pub(super) fn declare(
        user: String,
        entry: HardwareKeyTomlConfig,
        origin: ResourceOrigin,
        pending: &HashSet<String>,
    ) -> Result<Self> {
        let label = format!("[bootstrap.ssh.hardware_keys.{user}]");
        validate_name(&entry.name).wrap_err_with(|| label.clone())?;
        let mut request = Self {
            home: PathBuf::from(format!("~{user}")),
            user,
            name: entry.name,
            pending: false,
            state: KeyState::Missing { obstacle: None },
            origin,
        };
        match lookup_account(&request.user)? {
            Some(account) => request.home = account.home,
            None if pending.contains(&request.user) => {
                request.pending = true;
                return Ok(request);
            }
            None => bail!(
                "{label}: user '{}' does not exist; create it first, for example with [bootstrap.users]",
                request.user
            ),
        }
        request.state = match request.run(Mode::Inspect) {
            Ok(state) => state,
            // status still shows the other rows; an apply reports it again
            Err(error) => KeyState::Unknown {
                reason: format!("{error:#}"),
            },
        };
        Ok(request)
    }

    /// The path `IdentityFile` names. On Linux only the `.pub` and `.tpm`
    /// files next to it exist, which ssh and the agent find from it.
    fn path(&self) -> PathBuf {
        self.home.join(".ssh").join(&self.name)
    }

    fn public_path(&self) -> PathBuf {
        with_suffix(&self.path(), ".pub")
    }

    pub(super) fn plan(&self) -> ResourcePlan {
        let (current, action) = match &self.state {
            _ if self.pending => ("user not created yet".to_string(), ResourceAction::Create),
            KeyState::Present { public_key } => (describe(public_key), ResourceAction::Noop),
            KeyState::Missing { obstacle: None } => ("absent".to_string(), ResourceAction::Create),
            KeyState::Missing {
                obstacle: Some(obstacle),
            } => (format!("absent; {obstacle}"), ResourceAction::Create),
            KeyState::Incomplete { missing } => {
                (format!("{missing} is missing"), ResourceAction::Update)
            }
            KeyState::Blocked { reason } | KeyState::Unknown { reason } => {
                (reason.clone(), ResourceAction::Unknown)
            }
        };
        ResourcePlan::new(
            ResourceId::new("ssh-hardware-key", &self.user),
            current,
            format!("key held in hardware, {}", self.public_path().display()),
            action,
        )
        .with_origin(self.origin.clone())
    }

    pub(super) fn warn_about_current(&self) {
        match &self.state {
            KeyState::Blocked { reason } => {
                warn!("ssh: hardware key of {}: {reason}", self.user);
            }
            KeyState::Missing {
                obstacle: Some(obstacle),
            } => warn!(
                "ssh: a hardware key for {} cannot be created now: {obstacle}",
                self.user
            ),
            _ => {}
        }
    }

    fn apply(&self) -> Result<()> {
        let label = || format!("[bootstrap.ssh.hardware_keys.{}]", self.user);
        if self.pending {
            bail!("{}: user '{}' does not exist", label(), self.user);
        }
        if let KeyState::Present { .. } = self.state {
            return Ok(());
        }
        let state = self.run(Mode::Create).wrap_err_with(label)?;
        let KeyState::Present { public_key } = state else {
            bail!("{}: the key was not created: {state:?}", label());
        };
        let verb = match self.state {
            KeyState::Incomplete { .. } => "restored the files of",
            _ => "created",
        };
        info!(
            "ssh: {verb} the hardware key of {}, {}; add its public key, printed here too, to authorized_keys on the machines it may log in to",
            self.user,
            display_path(self.public_path())
        );
        miseprintln!("{public_key}");
        if let Some(note) = AFTER_CREATE {
            info!("ssh: {note}");
        }
        Ok(())
    }
}

/// What still has to happen before ssh can use a new key.
const AFTER_CREATE: Option<&str> = if cfg!(target_os = "macos") {
    None
} else {
    Some(
        "ssh reaches this key through `mise bootstrap ssh agent`, which finds a new key by itself; https://mise.jdx.dev/bootstrap/ssh.html#tpm-agent shows how to keep it running",
    )
};

/// Whether an apply creates or restores a key.
pub(super) fn pending(requests: &SshRequests) -> bool {
    requests
        .hardware_keys
        .iter()
        .any(|request| request.pending || !matches!(request.state, KeyState::Present { .. }))
}

pub(super) fn apply(requests: &SshRequests, dry_run: bool) -> Result<()> {
    for request in &requests.hardware_keys {
        if !dry_run {
            request.apply()?;
            continue;
        }
        let user = &request.user;
        let path = request.public_path();
        match &request.state {
            _ if request.pending => miseprintln!(
                "would create a hardware-held SSH key for {user} once [bootstrap.users] creates the account"
            ),
            KeyState::Present { .. } => {}
            KeyState::Missing { .. } => {
                miseprintln!(
                    "would create a hardware-held SSH key for {user}, {}",
                    path.display()
                )
            }
            KeyState::Incomplete { missing } => {
                miseprintln!("would restore {missing} of the hardware-held SSH key of {user}")
            }
            // already warned about
            KeyState::Blocked { .. } => {}
            KeyState::Unknown { reason } => miseprintln!(
                "would create a hardware-held SSH key for {user}, {}, unless it exists ({reason})",
                path.display()
            ),
        }
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<()> {
    let valid = name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !valid {
        bail!(
            "name '{name}' must be a file name of letters, digits, '_', '.' and '-', starting with a letter, digit or '_'"
        );
    }
    // a Mac's file system usually ignores case
    let lowercase = name.to_ascii_lowercase();
    if lowercase.ends_with(".pub") || lowercase.ends_with(".tpm") {
        bail!("name '{name}' must not end in .pub or .tpm; mise adds those itself");
    }
    if RESERVED_NAMES.contains(&lowercase.as_str()) {
        bail!("name '{name}' is a file that ssh or sshd uses for something else");
    }
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

/// The type and fingerprint of a `.pub` line.
fn describe(public_key: &str) -> String {
    match super::parse_existing_line(public_key) {
        Ok(Some(key)) => format!("{} {}", key.kind, key.fingerprint()),
        _ => "unreadable".to_string(),
    }
}

/// The key a `.pub` file holds.
#[cfg(any(unix, test))]
fn parse_public_file(text: &str) -> Option<AuthorizedKey> {
    text.lines()
        .find_map(|line| super::parse_existing_line(line).ok().flatten())
        .filter(|key| key.options.is_none())
}

/// Run the SSH agent for your own hardware keys until it is stopped.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn serve_agent(socket: Option<PathBuf>, dry_run: bool) -> Result<()> {
    tpm::agent::serve(&mise_util::dirs::HOME.join(".ssh"), socket, dry_run)
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
pub fn serve_agent(_socket: Option<PathBuf>, _dry_run: bool) -> Result<()> {
    bail!(
        "`mise bootstrap ssh agent` serves keys that a TPM holds, which mise only uses on Linux; on a Mac, set security_key_provider and ssh needs no agent"
    )
}

// --- running as the account -------------------------------------------------

#[cfg(not(unix))]
impl HardwareKeyRequest {
    fn run(&self, _mode: Mode) -> Result<KeyState> {
        bail!("[bootstrap.ssh] is only supported on Linux and macOS")
    }
}

#[cfg(not(unix))]
pub fn run_privileged_plan_from_stdin() -> Result<()> {
    bail!("[bootstrap.ssh] is only supported on Linux and macOS")
}

#[cfg(unix)]
pub use account::run_privileged_plan_from_stdin;

#[cfg(unix)]
mod account {
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    #[cfg(target_os = "macos")]
    use std::os::unix::process::CommandExt;
    #[cfg(target_os = "macos")]
    use std::process::Output;
    use std::process::{Command, Stdio};

    use nix::unistd::geteuid;

    use super::*;

    /// The search path for another account, whose own is not known.
    #[cfg(target_os = "macos")]
    const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

    /// The arguments that make mise the helper.
    const HELPER: [&str; 5] = [
        "--no-config",
        "--no-env",
        "--no-hooks",
        "bootstrap",
        "__ssh-hardware-key",
    ];

    /// What the helper is asked to do, for one account.
    #[derive(Clone, Debug, Serialize, Deserialize)]
    struct Plan {
        mode: Mode,
        user: String,
        name: String,
        /// For your own user the `$HOME` mise uses, which need not be the one
        /// the account database names.
        home: PathBuf,
        /// Set once the helper has entered the account's login session.
        #[serde(default)]
        in_session: bool,
        /// Your own `PATH`, or the system's for another account.
        #[cfg(target_os = "macos")]
        search_path: String,
    }

    /// The helper's answer. A failure is part of it, so that it reaches the user
    /// as mise's own error and not only as the helper's exit status.
    #[derive(Debug, Serialize, Deserialize)]
    struct Reply {
        result: std::result::Result<KeyState, String>,
    }

    /// The account a key belongs to, from inside a process that runs as it.
    pub(super) struct Account {
        pub(super) name: String,
        pub(super) home: PathBuf,
        /// The `PATH` to find Apple's tools in.
        #[cfg(target_os = "macos")]
        pub(super) search_path: String,
    }

    impl HardwareKeyRequest {
        pub(super) fn run(&self, mode: Mode) -> Result<KeyState> {
            let Some(user) = mise_util::unix_accounts::user_by_name(&self.user)? else {
                bail!("user '{}' does not exist", self.user);
            };
            let own = user.uid == geteuid();
            #[cfg(target_os = "macos")]
            let search_path = own
                .then(|| std::env::var("PATH").ok())
                .flatten()
                .unwrap_or_else(|| DEFAULT_PATH.to_string());
            let account = Account {
                name: user.name,
                home: self.home.clone(),
                #[cfg(target_os = "macos")]
                search_path: search_path.clone(),
            };
            hardware::check_account(user.uid)?;
            let elevate = if own {
                hardware::needs_helper(&account, mode)?
            } else {
                None
            };
            if own && elevate.is_none() {
                return account.run(&self.name, mode);
            }
            let plan = Plan {
                mode,
                user: account.name.clone(),
                name: self.name.clone(),
                home: self.home.clone(),
                in_session: false,
                #[cfg(target_os = "macos")]
                search_path,
            };
            let executable = std::env::current_exe()?.to_string_lossy().to_string();
            let output = crate::sudo::run_with_input_output(
                &executable,
                &HELPER.map(String::from),
                &serde_json::to_vec(&plan)?,
            );
            let output = match elevate {
                Some(reason) => output.wrap_err(reason)?,
                None => output?,
            };
            let reply: Reply = serde_json::from_slice(&output)?;
            reply.result.map_err(|error| jdx_err::err!(error))
        }
    }

    /// The privileged helper behind `mise bootstrap __ssh-hardware-key`: it
    /// becomes the account the plan names, for good, before it does anything.
    pub fn run_privileged_plan_from_stdin() -> Result<()> {
        let plan: Plan = serde_json::from_reader(std::io::stdin().lock())?;
        validate_name(&plan.name)?;
        let result = run_plan(&plan).map_err(|error| format!("{error:#}"));
        mise_util::stdoutln!("{}", serde_json::to_string(&Reply { result })?)?;
        Ok(())
    }

    /// Run the helper again under `session`, a command that enters the
    /// account's login session. That command needs root, and the helper has
    /// it: sudo is only ever asked to run mise.
    fn run_in_session(plan: &Plan, session: &[String]) -> Result<KeyState> {
        let plan = Plan {
            in_session: true,
            ..plan.clone()
        };
        let mut child = Command::new(&session[0])
            .args(&session[1..])
            .arg(std::env::current_exe()?)
            .args(HELPER)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .wrap_err_with(|| format!("failed to run {}", session[0]))?;
        child
            .stdin
            .take()
            .expect("piped stdin is available")
            .write_all(&serde_json::to_vec(&plan)?)?;
        let output = child.wait_with_output()?;
        if !output.status.success() {
            bail!("{} failed: {}", session.join(" "), output.status);
        }
        let reply: Reply = serde_json::from_slice(&output.stdout)?;
        reply.result.map_err(|error| jdx_err::err!(error))
    }

    fn run_plan(plan: &Plan) -> Result<KeyState> {
        let Some(user) = mise_util::unix_accounts::user_by_name(&plan.user)? else {
            bail!("user '{}' does not exist", plan.user);
        };
        let groups = crate::account_tools::supplementary_groups(&user.name, user.gid.as_raw())?;
        if !geteuid().is_root() {
            bail!("the hardware key helper needs root");
        }
        if !plan.in_session
            && let Some(session) = hardware::login_session(user.uid)?
        {
            return run_in_session(plan, &session);
        }
        crate::account_tools::drop_privileges(user.uid, user.gid, &groups)
            .wrap_err_with(|| format!("failed to become user '{}'", user.name))?;
        Account {
            name: user.name,
            home: plan.home.clone(),
            #[cfg(target_os = "macos")]
            search_path: plan.search_path.clone(),
        }
        .run(&plan.name, plan.mode)
    }

    /// Read a file of the account's, or `None` when there is none. Anything
    /// but a regular file is an error: a named pipe would never end.
    pub(super) fn read(path: &Path) -> Result<Option<String>> {
        let mut text = String::new();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(path);
        let result = match file {
            Ok(file) if !file.metadata()?.is_file() => bail!(
                "{} is not a regular file; move it away or set another name",
                path.display()
            ),
            Ok(mut file) => file.read_to_string(&mut text),
            Err(error) => Err(error),
        };
        match result {
            Ok(_) => Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).wrap_err_with(|| format!("failed to read {}", path.display())),
        }
    }

    impl Account {
        /// Inspect or create the key called `name`, as this account.
        fn run(&self, name: &str, mode: Mode) -> Result<KeyState> {
            let state = hardware::inspect(self, name)?;
            match (mode, state) {
                (Mode::Create, KeyState::Blocked { reason } | KeyState::Unknown { reason }) => {
                    bail!(reason)
                }
                (
                    Mode::Create,
                    state @ (KeyState::Missing { .. } | KeyState::Incomplete { .. }),
                ) => {
                    self.create_ssh_directory()?;
                    hardware::create(self, name, &state)?;
                    match hardware::inspect(self, name)? {
                        state @ KeyState::Present { .. } => Ok(state),
                        KeyState::Blocked { reason } => bail!(reason),
                        state => bail!("the key is not usable after it was created: {state:?}"),
                    }
                }
                (_, state) => Ok(state),
            }
        }

        pub(super) fn ssh_directory(&self) -> PathBuf {
            self.home.join(".ssh")
        }

        fn create_ssh_directory(&self) -> Result<()> {
            let path = self.ssh_directory();
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                    Err(error).wrap_err_with(|| format!("failed to create {}", path.display()))
                }
                _ => Ok(()),
            }
        }

        /// A private directory next to the key's final place, so the key can
        /// be linked there.
        pub(super) fn temporary_directory(&self) -> Result<tempfile::TempDir> {
            tempfile::Builder::new()
                .prefix(".mise-key-")
                .tempdir_in(self.ssh_directory())
                .wrap_err_with(|| {
                    format!(
                        "'{}' cannot write to {}",
                        self.name,
                        self.ssh_directory().display()
                    )
                })
        }

        /// Give a finished file its name. Fails when the name is taken.
        pub(super) fn link(&self, from: &Path, to: &Path) -> Result<()> {
            std::fs::hard_link(from, to).wrap_err_with(|| {
                format!("failed to create {}; mise replaces nothing", to.display())
            })
        }

        /// Write a new `.pub` file. Fails when the name is taken.
        pub(super) fn write_public(&self, path: &Path, key: &AuthorizedKey) -> Result<()> {
            let line = AuthorizedKey {
                comment: self.comment(),
                ..key.clone()
            }
            .line();
            self.write_new(path, &format!("{line}\n"), 0o644)
        }

        /// Write a new file, whole or not at all: part of one would be in the
        /// way of the next apply. Fails when the name is taken.
        pub(super) fn write_new(&self, path: &Path, text: &str, mode: u32) -> Result<()> {
            let directory = self.temporary_directory()?;
            let temporary = directory.path().join("new");
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&temporary)
                .and_then(|mut file| {
                    file.write_all(text.as_bytes())?;
                    file.sync_all()
                })
                .wrap_err_with(|| format!("failed to write {}", path.display()))?;
            self.link(&temporary, path)
        }

        /// `user@host`, as `ssh-keygen` names a key.
        pub(super) fn comment(&self) -> String {
            let host = nix::unistd::gethostname()
                .ok()
                .map(|host| host.to_string_lossy().into_owned())
                .unwrap_or_default();
            // a comment runs to the end of its line, and ours is one word
            let host = host
                .split(|c: char| c.is_whitespace() || c.is_control())
                .next();
            match host {
                Some(host) if !host.is_empty() => format!("{}@{host}", self.name),
                _ => self.name.clone(),
            }
        }

        /// Run a tool as this account, answering its prompts from `input`.
        ///
        /// Without a controlling terminal, since `ssh-keygen` asks there for
        /// a passphrase and before it overwrites a file. The environment is
        /// built from scratch.
        #[cfg(target_os = "macos")]
        pub(super) fn output(&self, program: &Path, args: &[&str], input: &str) -> Result<Output> {
            self.output_in(program, args, input, Path::new("/"))
        }

        #[cfg(target_os = "macos")]
        pub(super) fn output_in(
            &self,
            program: &Path,
            args: &[&str],
            input: &str,
            directory: &Path,
        ) -> Result<Output> {
            let mut command = Command::new(program);
            command
                .args(args)
                .env_clear()
                .env("HOME", &self.home)
                .env("USER", &self.name)
                .env("LOGNAME", &self.name)
                .env("PATH", &self.search_path)
                .env("LC_ALL", "C")
                .current_dir(directory)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            // SAFETY: setsid is async-signal-safe.
            unsafe {
                command.pre_exec(|| {
                    nix::unistd::setsid()?;
                    Ok(())
                });
            }
            let mut child = command
                .spawn()
                .wrap_err_with(|| format!("failed to run {}", program.display()))?;
            // the tool may exit without reading its answers
            let _ = child
                .stdin
                .take()
                .expect("piped stdin is available")
                .write_all(input.as_bytes());
            Ok(child.wait_with_output()?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_inside_the_ssh_directory() {
        for name in ["id_hardware", "id_ecdsa_tpm", "work.key", "_a-1"] {
            validate_name(name).unwrap();
        }
        for name in [
            "",
            ".",
            "..",
            "../id",
            "a/b",
            "-f",
            ".hidden",
            "a b",
            "id.pub",
            "id.tpm",
            "config",
            "authorized_keys",
            "Config",
            "id.PUB",
        ] {
            assert!(validate_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn the_default_name_is_valid() {
        let default: HardwareKeyTomlConfig = toml::from_str("").unwrap();
        validate_name(&default.name).unwrap();
    }
}
