//! `[bootstrap.user].login_shell` - declarative current-user login shell,
//! applied by `mise bootstrap user apply` or `mise bootstrap`.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use jdx_err::{Result, WrapErr};

#[cfg(unix)]
mod termux;

/// The shell as written in config: an absolute path, or a bare name such as
/// `fish` that is resolved to an executable when the shell is checked or applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginShellRequest {
    pub shell: String,
}

impl LoginShellRequest {
    /// Absolute path to apply, or `None` when a bare name is not installed yet.
    pub fn resolve(&self) -> Option<String> {
        if Path::new(&self.shell).is_absolute() {
            return Some(self.shell.clone());
        }
        resolve_shell_name(&self.shell, &search_dirs()).map(|p| p.to_string_lossy().to_string())
    }
}

/// Directories package managers install into that may not be in the invoking
/// process's `PATH`, such as right after Homebrew was installed.
const EXTRA_SEARCH_DIRS: &[&str] = &[
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/home/linuxbrew/.linuxbrew/bin",
    "/usr/bin",
    "/bin",
];

fn search_dirs() -> Vec<PathBuf> {
    search_dirs_from(
        &mise_util::env::PATH,
        mise_util::file::is_mise_shims_dir,
        target_home().as_deref(),
    )
}

/// Home of the account `chsh` changes, which is not `$HOME` under `sudo`.
fn target_home() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        target_user().ok().map(|user| user.dir)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// `path` without mise shim directories, followed by the package-manager locations.
fn search_dirs_from(
    path: &[PathBuf],
    is_shims_dir: impl Fn(&Path) -> bool,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = path
        .iter()
        .filter(|dir| dir.is_absolute())
        .cloned()
        .collect();
    if let Some(home) = home {
        dirs.push(home.join(".linuxbrew/bin"));
    }
    dirs.extend(EXTRA_SEARCH_DIRS.iter().map(PathBuf::from));
    dirs.retain(|dir| !is_shims_dir(dir));
    dirs
}

/// First executable regular file called `name` in `dirs`. Never a mise shim.
fn resolve_shell_name(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Whether the account mise runs as may execute the regular file `path`.
/// The kernel answers (access(2)), so the owner, group and other bits, ACLs,
/// the directories on the way and a `noexec` mount all count. An execute bit
/// that belongs to somebody else is not enough, which is where this differs
/// from [`is_executable_file`].
///
/// Root's answer says nothing about another account: root passes with any
/// execute bit set.
fn account_can_execute(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use nix::unistd::{AccessFlags, access};
        path.is_file() && access(path, AccessFlags::X_OK).is_ok()
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginShellState {
    /// A bare shell name that no installed executable matches yet
    Unresolved,
    Set,
    Differs {
        current: String,
    },
    MissingFromShells {
        current: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginShellStatus {
    pub request: LoginShellRequest,
    pub user: String,
    pub current: String,
    /// Absolute path the request resolves to, if any
    pub resolved: Option<String>,
    /// Whether `/etc/shells` has the shell. `None` where that file has no say,
    /// as in Termux.
    pub shell_listed: Option<bool>,
    pub state: LoginShellState,
}

pub fn is_available() -> bool {
    #[cfg(unix)]
    if termux::Termux::detect().is_some() {
        return true;
    }
    cfg!(unix) && mise_util::file::which("chsh").is_some()
}

/// The question to ask before [`apply`] changes the login shell to `shell`.
pub fn prompt(shell: &str) -> String {
    #[cfg(unix)]
    if let Some(termux) = termux::Termux::detect() {
        return termux.prompt(shell);
    }
    format!("login_shell: run `chsh -s {shell}`?")
}

pub fn unavailable_reason() -> String {
    if cfg!(unix) {
        "`chsh` not found".to_string()
    } else {
        "only available on unix".to_string()
    }
}

pub fn status(request: &LoginShellRequest) -> Result<LoginShellStatus> {
    let user = target_user()?;
    #[cfg(unix)]
    if let Some(termux) = termux::Termux::detect() {
        return termux.status(request, user.name);
    }
    let current = display_shell(user.shell);
    let resolved = request.resolve();
    let (shell_listed, state) = match &resolved {
        Some(shell) => {
            let listed = shell_is_listed(shell)?;
            (Some(listed), login_shell_state(&current, shell, listed))
        }
        None => (Some(false), LoginShellState::Unresolved),
    };
    Ok(LoginShellStatus {
        request: request.clone(),
        user: user.name,
        current,
        resolved,
        shell_listed,
        state,
    })
}

fn login_shell_state(current: &str, requested: &str, shell_listed: bool) -> LoginShellState {
    if current == requested && shell_listed {
        LoginShellState::Set
    } else if current == requested {
        LoginShellState::MissingFromShells {
            current: current.to_string(),
        }
    } else {
        LoginShellState::Differs {
            current: current.to_string(),
        }
    }
}

/// [`apply`] for a name that no executable matches.
fn apply_unresolved(request: &LoginShellRequest, dry_run: bool) -> Result<()> {
    if dry_run {
        miseprintln!(
            "# login_shell: `{}` is not installed yet, its path is resolved after installation",
            request.shell
        );
        return Ok(());
    }
    jdx_err::bail!(
        "login_shell: could not find an executable named `{}`, leaving the login shell unchanged",
        request.shell
    );
}

pub fn apply(request: &LoginShellRequest, dry_run: bool) -> Result<()> {
    #[cfg(unix)]
    if let Some(termux) = termux::Termux::detect() {
        return termux.apply(request, dry_run);
    }
    let Some(shell) = request.resolve() else {
        return apply_unresolved(request, dry_run);
    };
    let user = target_user()?;
    ensure_shell_listed(&shell, dry_run)?;
    let is_root = crate::sudo::is_root();
    let sudo = if is_root {
        None
    } else {
        crate::sudo::unprompted("chsh", &chsh_args(&shell, &user.name, ChshRunner::Sudo))
    };
    // asked after `/etc/shells`: a password sudo was given for that write
    // still counts
    let sudo_expected = || sudo.as_ref().is_some_and(|sudo| sudo.expected_to_run());
    if dry_run {
        // nothing may run, so sudo's own answer picks the command to show
        let runner = chsh_runner(is_root, root_acts_for_sudo_user(), sudo_expected);
        match &sudo {
            Some(sudo) if runner == ChshRunner::Sudo => {
                miseprintln!("{}", shell_words::join(sudo.argv()))
            }
            _ => miseprintln!(
                "chsh {}",
                shell_words::join(chsh_args(&shell, &user.name, runner))
            ),
        }
        return Ok(());
    }
    // `sudo` is only there when mise is not root, so mise runs as the account
    // whose shell is being set and the kernel's answer is that account's
    let account_can_run_shell = account_can_execute(Path::new(&shell));
    let runner = chsh_runner(is_root, root_acts_for_sudo_user(), || {
        tries_sudo(sudo.is_some(), account_can_run_shell, sudo_expected)
    });
    match &sudo {
        Some(sudo) if runner == ChshRunner::Sudo => {
            // the user's own chsh refuses a shell the account cannot run;
            // root's sets it with a warning, and the account can then no
            // longer log in
            if !account_can_run_shell {
                jdx_err::bail!(
                    "login_shell: {shell} is not a file that {} can execute, leaving the login shell unchanged",
                    user.name
                );
            }
            chsh_through_sudo(
                &shell_words::join(sudo.argv()),
                &user.name,
                || {
                    let output = sudo.run()?;
                    Ok(SudoAttempt {
                        success: output.status.success(),
                        stderr: output.stderr,
                    })
                },
                || run_chsh(chsh_args(&shell, &user.name, ChshRunner::User)),
            )
        }
        _ => run_chsh(chsh_args(&shell, &user.name, runner)),
    }
}

/// Whether a real run starts with `sudo chsh`: whenever sudo may be used.
/// What sudo says beforehand does not rule it out, because that answer can be
/// a wrong no (see [`crate::sudo::UnpromptedCommand::expected_to_run`]) and
/// [`chsh_through_sudo`] falls back when sudo refuses.
///
/// A shell the account cannot execute (see [`account_can_execute`]) is the
/// exception. Root's `chsh` must not get it, so mise stops with an error if
/// sudo says it would run `chsh`, and otherwise leaves the path to the user's
/// own `chsh`, which refuses it.
fn tries_sudo(
    sudo_available: bool,
    account_can_run_shell: bool,
    sudo_expected: impl FnOnce() -> bool,
) -> bool {
    sudo_available && (account_can_run_shell || sudo_expected())
}

/// Run `chsh` as the account mise runs as, with the terminal, so it can ask
/// for the account password.
fn run_chsh(args: Vec<String>) -> Result<()> {
    info!("$ chsh {}", shell_words::join(&args));
    mise_util::cmd::CmdLineRunner::new("chsh")
        .args(args)
        .raw(true)
        .execute()
}

/// How `sudo chsh` ended, with what sudo and `chsh` wrote to stderr.
struct SudoAttempt {
    success: bool,
    stderr: String,
}

/// Change the shell with root's `chsh`, and with the user's own when sudo did
/// not run it: only the attempt tells whether sudo needs a password for it,
/// and the user's own `chsh` is what worked for that account before mise
/// used sudo here. A failure of `chsh` itself stays
/// an error, since the user's own `chsh` would only ask for a password and
/// then fail the same way.
///
/// When the user's own `chsh` fails as well, the error carries what the sudo
/// attempt wrote: if that was a failure of `chsh` taken for a refusal by
/// sudo, it is the message that explains both.
fn chsh_through_sudo(
    command: &str,
    user_name: &str,
    attempt: impl FnOnce() -> Result<SudoAttempt>,
    own_chsh: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let reason = match attempt() {
        Ok(attempt) if attempt.success || chsh_reported_failure(&attempt.stderr) => {
            // warnings of a chsh that worked, or the reason it failed
            eprint!("{}", attempt.stderr);
            if attempt.success {
                return Ok(());
            }
            jdx_err::bail!("`{command}` failed");
        }
        Ok(attempt) if attempt.stderr.trim().is_empty() => "no message".to_string(),
        Ok(attempt) => attempt.stderr.trim().replace('\n', "; "),
        Err(error) => format!("{error:#}"),
    };
    info!("login_shell: sudo did not run chsh ({reason}), running chsh as {user_name}");
    own_chsh().wrap_err_with(|| {
        format!(
            "login_shell: `{command}` did not run ({reason}), and chsh as {user_name} failed too"
        )
    })
}

/// What shadow's `chsh` writes without its name in front (`src/chsh.c`), on
/// paths that root reaches: a denial by SELinux policy, a failed `setuid(0)`,
/// and, in builds that read the shell lists with libeconf, a list that cannot
/// be read.
const UNPREFIXED_CHSH_FAILURES: &[&str] = &[
    "You may not change the shell for ",
    "Cannot change ID to root.",
    "Cannot parse shell files: ",
    "Cannot evaluate entries in shell files: ",
];

/// Whether `chsh` ran and failed, rather than sudo refusing to run it. `chsh`
/// starts its messages with its name on Linux (shadow, util-linux) and macOS,
/// apart from [`UNPREFIXED_CHSH_FAILURES`]; sudo starts its own with `sudo:`
/// or `Sorry,`. Anything else counts as sudo not running it, so that the
/// user's own `chsh` gets its turn.
fn chsh_reported_failure(stderr: &str) -> bool {
    stderr.lines().map(str::trim_start).any(|line| {
        line.starts_with("chsh:")
            || UNPREFIXED_CHSH_FAILURES
                .iter()
                .any(|message| line.starts_with(message))
    })
}

#[cfg(unix)]
fn target_user() -> Result<nix::unistd::User> {
    use jdx_err::err;
    use nix::unistd::geteuid;

    if geteuid().is_root()
        && let Ok(sudo_user) = mise_util::env::var("SUDO_USER")
        && !sudo_user.is_empty()
        && sudo_user != "root"
    {
        return mise_util::unix_accounts::user_by_name(&sudo_user)?
            .ok_or_else(|| err!("failed to find user from SUDO_USER={sudo_user}"));
    }
    let uid = geteuid();
    mise_util::unix_accounts::user_by_uid(uid)?
        .ok_or_else(|| err!("failed to find user for uid {uid}"))
}

#[cfg(not(unix))]
fn target_user() -> Result<TargetUser> {
    jdx_err::bail!("{}", unavailable_reason())
}

#[cfg(not(unix))]
struct TargetUser {
    name: String,
    shell: PathBuf,
}

fn display_shell(shell: PathBuf) -> String {
    shell.to_string_lossy().to_string()
}

/// Which account runs `chsh`, and whose shell it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChshRunner {
    /// mise is root in its own right, such as in a container:
    /// `chsh -s <shell>` changes root's shell.
    Root,
    /// mise is root under sudo: `chsh -s <shell> <user>` changes the shell of
    /// `SUDO_USER`.
    RootForSudoUser,
    /// mise is not root and may use sudo: `sudo -n chsh -s <shell> <user>`,
    /// which cannot ask for a password. Root's `chsh` asks for nothing. When
    /// sudo refuses, [`ChshRunner::User`] takes over.
    Sudo,
    /// The user's own `chsh -s <shell>`. It authenticates the account, which
    /// on Linux (PAM) and macOS means a password prompt, and fails where
    /// nobody can answer one.
    User,
}

/// `elevates` is asked only when mise is not root: [`tries_sudo`] for a real
/// run, and sudo's own answer for a dry run. When it says no, the user's own
/// `chsh` asks at most one question, and also works for an account that has
/// no sudo rights.
fn chsh_runner(
    is_root: bool,
    acts_for_sudo_user: bool,
    elevates: impl FnOnce() -> bool,
) -> ChshRunner {
    if is_root && acts_for_sudo_user {
        ChshRunner::RootForSudoUser
    } else if is_root {
        ChshRunner::Root
    } else if elevates() {
        ChshRunner::Sudo
    } else {
        ChshRunner::User
    }
}

/// Whether mise is root on behalf of `SUDO_USER`, the account [`target_user`]
/// then changes.
fn root_acts_for_sudo_user() -> bool {
    crate::sudo::is_root()
        && mise_util::env::var("SUDO_USER").is_ok_and(|user| !user.is_empty() && user != "root")
}

/// Root has to name the account; a user's own `chsh` changes the caller's.
fn chsh_args(shell: &str, user_name: &str, runner: ChshRunner) -> Vec<String> {
    let mut args = vec!["-s".to_string(), shell.to_string()];
    if matches!(runner, ChshRunner::RootForSudoUser | ChshRunner::Sudo) {
        args.push(user_name.to_string());
    }
    args
}

fn shells_file() -> PathBuf {
    mise_util::env::var("MISE_TEST_SHELLS_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/etc/shells"))
}

fn shell_is_listed(shell: &str) -> Result<bool> {
    Ok(shells_file_contents()?
        .lines()
        .filter_map(shells_line_entry)
        .any(|entry| entry == shell))
}

fn shells_file_contents() -> Result<String> {
    match std::fs::read_to_string(shells_file()) {
        Ok(contents) => Ok(contents),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(err.into()),
    }
}

fn shells_line_entry(line: &str) -> Option<&str> {
    let line = line.split_once('#').map_or(line, |(entry, _)| entry).trim();
    (!line.is_empty()).then_some(line)
}

fn ensure_shell_listed(shell: &str, dry_run: bool) -> Result<()> {
    if shell_is_listed(shell)? {
        return Ok(());
    }
    let path = shells_file();
    let args = vec![
        "-c".to_string(),
        r#"printf '%s\n' "$1" >> "$2""#.to_string(),
        "sh".to_string(),
        shell.to_string(),
        path.to_string_lossy().to_string(),
    ];
    if dry_run {
        if can_append_shell_directly(&path) {
            miseprintln!("sh {}", shell_words::join(&args));
        } else {
            miseprintln!("{}", shell_words::join(crate::sudo::argv("sh", &args)));
        }
        return Ok(());
    }
    match append_shell_directly(&path, shell) {
        Ok(()) => {
            info!("login_shell: added {shell} to {}", path.display());
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            crate::sudo::run("sh", &args, &[])
        }
        Err(err) => Err(err.into()),
    }
}

fn append_shell_directly(path: &PathBuf, shell: &str) -> std::io::Result<()> {
    let needs_leading_newline = std::fs::metadata(path).is_ok_and(|m| m.len() > 0)
        && !shells_file_contents()
            .unwrap_or_default()
            .ends_with(['\n', '\r']);
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    if needs_leading_newline {
        writeln!(file)?;
    }
    writeln!(file, "{shell}")
}

fn can_append_shell_directly(path: &PathBuf) -> bool {
    OpenOptions::new().append(true).open(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_display_shell() {
        assert_eq!(display_shell(PathBuf::from("/bin/zsh")), "/bin/zsh");
    }

    #[test]
    fn test_status_state_set_and_differs() {
        assert_eq!(
            login_shell_state("/bin/zsh", "/bin/zsh", true),
            LoginShellState::Set
        );
        assert_eq!(
            login_shell_state("/bin/zsh", "/bin/zsh", false),
            LoginShellState::MissingFromShells {
                current: "/bin/zsh".to_string()
            }
        );
        assert_eq!(
            login_shell_state("/bin/bash", "/bin/zsh", true),
            LoginShellState::Differs {
                current: "/bin/bash".to_string()
            }
        );
    }

    #[test]
    fn test_resolve_shell_name() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().to_path_buf();
        assert_eq!(resolve_shell_name("fish", std::slice::from_ref(&bin)), None);
        let fish = bin.join("fish");
        std::fs::write(&fish, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // not executable yet
            assert_eq!(resolve_shell_name("fish", std::slice::from_ref(&bin)), None);
            std::fs::set_permissions(&fish, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(
            resolve_shell_name("fish", std::slice::from_ref(&bin)),
            Some(fish)
        );
        let other = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_shell_name("fish", &[other.path().to_path_buf(), bin.clone()]),
            Some(bin.join("fish"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_search_dirs_skip_shims_and_keep_order() {
        let tmp = tempfile::tempdir().unwrap();
        let shims = tmp.path().join("shims");
        let link = tmp.path().join("shims-link");
        let other = tmp.path().join("bin");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&shims, &link).unwrap();
        let path = vec![link, other.clone(), shims.clone()];
        let canon = |d: &Path| d.canonicalize().unwrap_or_else(|_| d.to_path_buf());
        let shims_canon = canon(&shims);
        let dirs = search_dirs_from(
            &path,
            |d| canon(d) == shims_canon,
            Some(Path::new("/home/u")),
        );
        assert_eq!(dirs[0], other);
        assert_eq!(dirs[1], PathBuf::from("/home/u/.linuxbrew/bin"));
        assert_eq!(dirs[2], PathBuf::from(EXTRA_SEARCH_DIRS[0]));
        assert!(
            !dirs
                .iter()
                .any(|d| d.ends_with("shims") || d.ends_with("shims-link"))
        );
    }

    #[test]
    fn test_absolute_request_resolves_to_itself() {
        // an absolute path on every platform, so Windows drive paths count too
        let shell = std::env::temp_dir()
            .join("fish")
            .to_string_lossy()
            .to_string();
        let request = LoginShellRequest {
            shell: shell.clone(),
        };
        assert_eq!(request.resolve(), Some(shell));
    }

    #[test]
    fn test_shells_line_entry() {
        assert_eq!(shells_line_entry("/bin/zsh"), Some("/bin/zsh"));
        assert_eq!(shells_line_entry(" /bin/fish # comment"), Some("/bin/fish"));
        assert_eq!(shells_line_entry("# comment"), None);
        assert_eq!(shells_line_entry("   "), None);
    }

    #[test]
    fn test_chsh_args_for_root_sudo_user() {
        unsafe { std::env::set_var("SUDO_USER", "alice") };
        let runner = chsh_runner(crate::sudo::is_root(), root_acts_for_sudo_user(), || false);
        let args = chsh_args("/bin/zsh", "alice", runner);
        if crate::sudo::is_root() {
            assert_eq!(runner, ChshRunner::RootForSudoUser);
            assert_eq!(args, vec!["-s", "/bin/zsh", "alice"]);
        } else {
            assert_eq!(runner, ChshRunner::User);
            assert_eq!(args, vec!["-s", "/bin/zsh"]);
        }
        unsafe { std::env::remove_var("SUDO_USER") };
    }

    #[test]
    fn test_chsh_runner_uses_sudo_only_when_it_asks_for_nothing() {
        // not root: sudo when it gets to root without a prompt, else the user's own chsh
        assert_eq!(chsh_runner(false, false, || true), ChshRunner::Sudo);
        assert_eq!(chsh_runner(false, false, || false), ChshRunner::User);
        // SUDO_USER means nothing to a process that is not root
        assert_eq!(chsh_runner(false, true, || true), ChshRunner::Sudo);
        assert_eq!(chsh_runner(false, true, || false), ChshRunner::User);
    }

    #[test]
    fn test_chsh_runner_as_root_never_asks_about_sudo() {
        let unasked = || -> bool { panic!("root does not elevate") };
        assert_eq!(chsh_runner(true, false, unasked), ChshRunner::Root);
        assert_eq!(
            chsh_runner(true, true, unasked),
            ChshRunner::RootForSudoUser
        );
    }

    #[test]
    fn test_chsh_args_name_the_user_only_for_root() {
        let args = |runner| chsh_args("/usr/bin/zsh", "alice", runner);
        assert_eq!(args(ChshRunner::User), vec!["-s", "/usr/bin/zsh"]);
        assert_eq!(args(ChshRunner::Root), vec!["-s", "/usr/bin/zsh"]);
        assert_eq!(args(ChshRunner::Sudo), vec!["-s", "/usr/bin/zsh", "alice"]);
        assert_eq!(
            args(ChshRunner::RootForSudoUser),
            vec!["-s", "/usr/bin/zsh", "alice"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_account_can_execute_asks_about_this_account() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("shell");
        assert!(!account_can_execute(&shell), "a missing file");
        assert!(!account_can_execute(dir.path()), "a directory");
        std::fs::write(&shell, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(account_can_execute(&shell));
        // execute for others only: the owner, this account, may not run it
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o641)).unwrap();
        assert!(is_executable_file(&shell), "an execute bit is set");
        // root may run a file with any execute bit, so only another account
        // can show the difference
        if !crate::sudo::is_root() {
            assert!(!account_can_execute(&shell));
        }
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!account_can_execute(&shell), "no execute bit at all");
    }

    #[test]
    fn test_tries_sudo_without_asking_when_the_shell_is_there() {
        let unasked = || -> bool { panic!("sudo's answer must not gate a real run") };
        assert!(tries_sudo(true, true, unasked));
        // sudo is forbidden, missing, or not the elevator
        assert!(!tries_sudo(false, true, unasked));
        assert!(!tries_sudo(false, false, unasked));
    }

    #[test]
    fn test_tries_sudo_for_a_missing_shell_only_when_sudo_would_run_it() {
        // selected, so that apply can refuse the shell instead of root's chsh setting it
        assert!(tries_sudo(true, false, || true));
        // the user's own chsh refuses it
        assert!(!tries_sudo(true, false, || false));
    }

    /// Runs [`chsh_through_sudo`] with fakes, and says whether the user's own
    /// chsh was run.
    fn through_sudo(attempt: Result<SudoAttempt>, own_chsh: Result<()>) -> (Result<()>, bool) {
        let mut ran_own = false;
        let result = chsh_through_sudo(
            "sudo -n chsh -s /usr/bin/zsh alice",
            "alice",
            || attempt,
            || {
                ran_own = true;
                own_chsh
            },
        );
        (result, ran_own)
    }

    fn sudo_attempt(success: bool, stderr: &str) -> Result<SudoAttempt> {
        Ok(SudoAttempt {
            success,
            stderr: stderr.to_string(),
        })
    }

    #[test]
    fn test_chsh_through_sudo_stops_when_sudo_ran_it() {
        let (result, ran_own) = through_sudo(sudo_attempt(true, ""), Ok(()));
        assert!(result.is_ok());
        assert!(!ran_own);
        // a warning from root's chsh is not a failure
        let warning = "chsh: Warning: /usr/bin/zsh is an invalid shell\n";
        let (result, ran_own) = through_sudo(sudo_attempt(true, warning), Ok(()));
        assert!(result.is_ok());
        assert!(!ran_own);
    }

    #[test]
    fn test_chsh_through_sudo_falls_back_when_sudo_refuses() {
        for refusal in [
            // sudo: allowed to list, but running needs a password
            "sudo: a password is required\n",
            // sudo: the rule that passed the check does not cover the command
            "Sorry, user alice is not allowed to execute '/usr/bin/chsh -s /usr/bin/zsh alice' as root on box.\n",
            // sudo-rs
            "sudo: interactive authentication is required\n",
            "sudo: I'm sorry alice. I'm afraid I can't do that\n",
            "sudo: chsh: command not found\n",
            "",
        ] {
            let (result, ran_own) = through_sudo(sudo_attempt(false, refusal), Ok(()));
            assert!(result.is_ok(), "{refusal}");
            assert!(ran_own, "{refusal}");
        }
        // sudo could not be started at all
        let (result, ran_own) =
            through_sudo(Err(jdx_err::err!("No such file or directory")), Ok(()));
        assert!(result.is_ok());
        assert!(ran_own);
    }

    #[test]
    fn test_chsh_through_sudo_reports_the_users_own_chsh_failing() {
        let (result, ran_own) = through_sudo(
            sudo_attempt(false, "sudo: a password is required\n"),
            Err(jdx_err::err!(
                "chsh exited with non-zero status: exit code 1"
            )),
        );
        assert!(ran_own);
        // the error names both attempts, so the first is never lost
        let error = result.unwrap_err();
        let chain: Vec<String> = error.chain().map(|cause| cause.to_string()).collect();
        assert_eq!(
            chain,
            [
                "login_shell: `sudo -n chsh -s /usr/bin/zsh alice` did not run (sudo: a password is required), and chsh as alice failed too",
                "chsh exited with non-zero status: exit code 1",
            ]
        );
        // sudo said nothing
        let (result, _) = through_sudo(sudo_attempt(false, ""), Err(jdx_err::err!("no")));
        assert!(result.unwrap_err().to_string().contains("(no message)"));
    }

    #[test]
    fn test_chsh_through_sudo_keeps_a_failure_of_chsh_itself() {
        for failure in [
            "chsh: user 'alice' does not exist in /etc/passwd\n",
            "chsh: cannot lock /etc/passwd; try again later.\n",
            "chsh: /usr/bin/zhs: non-standard shell\n",
            // shadow writes these without its name; the first is an SELinux
            // denial, which root gets too
            "You may not change the shell for 'alice'.\n",
            "Cannot change ID to root.\n",
            "Cannot parse shell files: Parse error",
            "Cannot evaluate entries in shell files: Key not found",
        ] {
            let (result, ran_own) = through_sudo(sudo_attempt(false, failure), Ok(()));
            assert_eq!(
                result.unwrap_err().to_string(),
                "`sudo -n chsh -s /usr/bin/zsh alice` failed",
                "{failure}"
            );
            assert!(!ran_own, "{failure}");
        }
    }
}
